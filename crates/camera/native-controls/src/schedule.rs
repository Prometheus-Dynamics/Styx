//! One control's posts and the values it has put in force: the frame-accurate part.
//!
//! A value for frame `N` is posted during frame `N - delay`. Until then it waits here, as a
//! pending entry. The history keeps `(landing frame, code)` for each post that went to the sensor,
//! in landing order, so the value in force on any recent frame is known.

use std::collections::VecDeque;

/// Requests per control waiting for their post frame. A full queue drops its oldest request.
pub(crate) const PENDING: usize = 16;
/// Posts kept per control for [`Lane::value_at`]. Frames older than the first kept post report
/// the first kept value.
pub(crate) const HISTORY: usize = 64;
/// The landing of a value posted again after a rebind, until the post lands: no frame has it yet.
const UNLANDED: u64 = u64::MAX;

/// One control's schedule.
#[derive(Debug)]
pub(crate) struct Lane {
    /// Frames from a write to the first frame it shows on, from the mode.
    pub(crate) delay: u32,
    /// Requested `(frame, code)` not yet posted, by frame.
    pending: Vec<(u64, u32)>,
    /// Requested `(frame, code)` posted ahead to a sensor that holds a post for its frame and writes
    /// it in time itself (`post_values_for`), by frame. Each goes into the history in its post
    /// frame, as a post made then would ([`Lane::land_sent`]).
    sent: Vec<(u64, u32)>,
    /// Posted `(landing frame, code)`, in the order they were posted (landing order).
    history: VecDeque<(u64, u32)>,
    superseded: u64,
    dropped: u64,
}

impl Lane {
    /// A lane whose value `code` is in force from frame 0.
    pub(crate) fn new(delay: u32, code: u32) -> Self {
        let mut history = VecDeque::with_capacity(HISTORY + 1);
        history.push_back((0, code));
        Self {
            delay,
            pending: Vec::with_capacity(PENDING),
            sent: Vec::with_capacity(PENDING),
            history,
            superseded: 0,
            dropped: 0,
        }
    }

    /// Asks for `code` from frame `frame` on. A request for the same frame replaces the earlier one.
    pub(crate) fn insert(&mut self, frame: u64, code: u32) {
        match self.pending.binary_search_by_key(&frame, |&(f, _)| f) {
            Ok(i) => self.pending[i] = (frame, code),
            Err(_) => {
                if self.pending.len() == PENDING {
                    self.pending.remove(0);
                    self.dropped += 1;
                }
                let i = self.pending.partition_point(|&(f, _)| f < frame);
                self.pending.insert(i, (frame, code));
            }
        }
    }

    /// The post due in frame `at`: every request whose post frame (`frame - delay`) has come. The
    /// latest of them is the one posted; the earlier ones are superseded by it. `None` when nothing
    /// is due.
    pub(crate) fn take_due(&mut self, at: u64) -> Option<(u64, u32)> {
        let limit = at.saturating_add(u64::from(self.delay));
        let due = self.pending.partition_point(|&(frame, _)| frame <= limit);
        if due == 0 {
            return None;
        }
        self.superseded += due as u64 - 1;
        let (frame, code) = self.pending[due - 1];
        self.pending.drain(..due);
        Some((frame, code))
    }

    /// The pending request at `index` (by frame), if any.
    pub(crate) fn pending_at(&self, index: usize) -> Option<(u64, u32)> {
        self.pending.get(index).copied()
    }

    /// The pending request for `frame`, if any.
    pub(crate) fn pending_for(&self, frame: u64) -> Option<u32> {
        self.pending
            .binary_search_by_key(&frame, |&(f, _)| f)
            .ok()
            .map(|i| self.pending[i].1)
    }

    /// The pending request for `frame` was posted ahead: it moves to the sent list, replacing one
    /// sent for the same frame.
    pub(crate) fn sent_ahead(&mut self, frame: u64) {
        let Ok(i) = self.pending.binary_search_by_key(&frame, |&(f, _)| f) else {
            return;
        };
        let (frame, code) = self.pending.remove(i);
        match self.sent.binary_search_by_key(&frame, |&(f, _)| f) {
            Ok(j) => self.sent[j] = (frame, code),
            Err(j) => self.sent.insert(j, (frame, code)),
        }
    }

    /// Whether a value sent ahead lands after `frame` and on or before `by`: a post made now for
    /// `frame` that lands on `by` would show over it.
    pub(crate) fn sent_between(&self, frame: u64, by: u64) -> bool {
        self.sent.iter().any(|&(f, _)| f > frame && f <= by)
    }

    /// Moves into the history every value sent ahead whose post frame (`frame - delay`) has come:
    /// the sensor writes it in that frame and it lands on its frame. Returns the newest landing.
    pub(crate) fn land_sent(&mut self, at: u64) -> Option<u64> {
        let limit = at.saturating_add(u64::from(self.delay));
        let due = self.sent.partition_point(|&(frame, _)| frame <= limit);
        let mut newest = None;
        for k in 0..due {
            let (frame, code) = self.sent[k];
            self.record(frame, code);
            newest = Some(frame);
        }
        self.sent.drain(..due);
        newest
    }

    /// Requests superseded without a post (a later value lands over them first).
    pub(crate) fn supersede(&mut self) {
        self.superseded += 1;
    }

    /// Records a post that landed on `landing`.
    pub(crate) fn record(&mut self, landing: u64, code: u32) {
        self.history.push_back((landing, code));
        if self.history.len() > HISTORY {
            self.history.pop_front();
        }
    }

    /// True when every post the sensor took for this control has landed by `frame`: the value the
    /// driver holds is then the one in force on `frame`. Posts land in order, so the last one
    /// decides. A lane with no post is settled.
    pub(crate) fn settled_at(&self, frame: u64) -> bool {
        self.history
            .back()
            .is_none_or(|&(landing, _)| landing <= frame)
    }

    /// The code in force on `frame`, from what was posted.
    pub(crate) fn value_at(&self, frame: u64) -> u32 {
        self.history
            .iter()
            .rev()
            .find(|&&(landing, _)| landing <= frame)
            .or_else(|| self.history.front())
            .map_or(0, |&(_, code)| code)
    }

    /// Whether `code` is already the value this lane gives frame `frame` and every frame after it:
    /// the newest value asked for (pending, sent ahead, or posted and landed) is `code`, from a
    /// frame at or before `frame`. A request for it would post nothing new.
    pub(crate) fn holds(&self, frame: u64, code: u32) -> bool {
        let newest = [self.pending.last(), self.sent.last(), self.history.back()]
            .into_iter()
            .flatten()
            .max_by_key(|&&(f, _)| f);
        newest.is_some_and(|&(f, c)| c == code && f <= frame)
    }

    /// The code last asked for: the newest request still pending, else the newest value posted.
    pub(crate) fn last_requested(&self) -> u32 {
        let newest = match (self.pending.last(), self.sent.last()) {
            (Some(p), Some(s)) => Some(if s.0 > p.0 { s } else { p }),
            (p, s) => p.or(s),
        };
        newest
            .map(|&(_, code)| code)
            .or_else(|| self.history.back().map(|&(_, code)| code))
            .unwrap_or(0)
    }

    /// A rebind: the sensor's values are its own again and the frame sequence restarts at zero. The
    /// last code asked for is the one to post again, and nothing is settled until that post lands
    /// ([`Lane::landed_at_start`]). Pending requests of the old sequence are dropped.
    pub(crate) fn restart(&mut self) {
        let code = self.last_requested();
        self.pending.clear();
        self.sent.clear();
        self.history.clear();
        self.history.push_back((UNLANDED, code));
    }

    /// The post made for a rebind lands before the first frame of the new sequence, as the sensor
    /// takes the values before it starts.
    pub(crate) fn landed_at_start(&mut self) {
        if let Some(back) = self.history.back_mut()
            && back.0 == UNLANDED
        {
            back.0 = 0;
        }
    }

    /// Requests replaced by a later one for the same post frame, or superseded by a later due one.
    pub(crate) fn superseded(&self) -> u64 {
        self.superseded
    }

    /// Requests dropped because the queue was full.
    pub(crate) fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Requests waiting for their post frame.
    pub(crate) fn pending(&self) -> usize {
        self.pending.len()
    }
}
