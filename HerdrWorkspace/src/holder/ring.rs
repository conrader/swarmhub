//! Bounded PTY byte ring buffer and bounded sequenced structured event spool.
//! Both structures guarantee fixed memory ceilings and report explicit gaps
//! whenever a consumer's cursor falls behind the retention window.

use super::protocol::{EventCursorInfo, EventKind, PtyCursorInfo, SpooledEvent};
use std::collections::VecDeque;

/// Result of reading bytes from `PtyRing` starting at a requested cursor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PtySlice {
    pub data: Vec<u8>,
    pub start_offset: u64,
    pub next_cursor: u64,
    pub end_offset: u64,
    pub gap_bytes: u64,
    pub truncated: bool,
}

/// Fixed-capacity FIFO byte ring indexed by monotonic stream byte offsets.
#[derive(Debug)]
pub(crate) struct PtyRing {
    buf: VecDeque<u8>,
    capacity: usize,
    total_bytes: u64,
}

impl PtyRing {
    pub(crate) fn new(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        Self {
            buf: VecDeque::new(),
            capacity,
            total_bytes: 0,
        }
    }

    pub(crate) fn capacity(&self) -> usize {
        self.capacity
    }

    /// Monotonic byte offset of the oldest byte still retained.
    pub(crate) fn start_offset(&self) -> u64 {
        self.total_bytes.saturating_sub(self.buf.len() as u64)
    }

    /// Monotonic byte offset immediately past the newest byte written.
    pub(crate) fn end_offset(&self) -> u64 {
        self.total_bytes
    }

    /// Append bytes, evicting oldest bytes if needed to stay within `capacity`.
    /// Returns the new `end_offset`.
    pub(crate) fn push(&mut self, data: &[u8]) -> u64 {
        if data.is_empty() {
            return self.total_bytes;
        }
        self.total_bytes = self.total_bytes.saturating_add(data.len() as u64);
        if data.len() >= self.capacity {
            self.buf.clear();
            let tail = &data[data.len() - self.capacity..];
            self.buf.extend(tail.iter().copied());
        } else {
            let overflow = (self.buf.len() + data.len()).saturating_sub(self.capacity);
            if overflow > 0 {
                self.buf.drain(..overflow);
            }
            self.buf.extend(data.iter().copied());
        }
        self.total_bytes
    }

    /// Read up to `max_bytes` starting at `cursor`. If `cursor` has been evicted,
    /// `truncated` is `true`, `gap_bytes` holds the exact number of missed bytes,
    /// and reading resumes at `start_offset()`.
    pub(crate) fn read_from(&self, cursor: u64, max_bytes: usize) -> PtySlice {
        let start = self.start_offset();
        let end = self.end_offset();
        if cursor >= end {
            return PtySlice {
                data: Vec::new(),
                start_offset: end,
                next_cursor: end,
                end_offset: end,
                gap_bytes: 0,
                truncated: false,
            };
        }
        let (effective_start, gap_bytes, truncated) = if cursor < start {
            (start, start - cursor, true)
        } else {
            (cursor, 0, false)
        };
        let rel_start = (effective_start - start) as usize;
        let available = self.buf.len().saturating_sub(rel_start);
        let take = available.min(max_bytes);
        let mut out = Vec::with_capacity(take);
        let (front, back) = self.buf.as_slices();
        if rel_start < front.len() {
            let first_take = (front.len() - rel_start).min(take);
            out.extend_from_slice(&front[rel_start..rel_start + first_take]);
            let rem = take - first_take;
            if rem > 0 {
                out.extend_from_slice(&back[..rem]);
            }
        } else {
            let back_start = rel_start - front.len();
            out.extend_from_slice(&back[back_start..back_start + take]);
        }
        let next_cursor = effective_start + out.len() as u64;
        PtySlice {
            data: out,
            start_offset: effective_start,
            next_cursor,
            end_offset: end,
            gap_bytes,
            truncated,
        }
    }

    pub(crate) fn cursor_info(&self) -> PtyCursorInfo {
        let start = self.start_offset();
        PtyCursorInfo {
            start_offset: start,
            end_offset: self.end_offset(),
            dropped_bytes: start,
            capacity_bytes: self.capacity,
        }
    }
}

/// Result of replaying structured events after a sequence cursor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SpoolReplay {
    pub events: Vec<SpooledEvent>,
    pub next_seq: u64,
    pub earliest_seq: u64,
    pub latest_seq: u64,
    pub gap_events: u64,
    pub truncated: bool,
}

/// Bounded sequenced event spool enforcing both an event-count ceiling and a byte budget.
#[derive(Debug)]
pub(crate) struct EventSpool {
    entries: VecDeque<(SpooledEvent, usize)>,
    max_events: usize,
    max_bytes: usize,
    used_bytes: usize,
    next_seq: u64,
    dropped_events: u64,
}

impl EventSpool {
    pub(crate) fn new(max_events: usize, max_bytes: usize) -> Self {
        Self {
            entries: VecDeque::new(),
            max_events: max_events.max(1),
            max_bytes: max_bytes.max(1),
            used_bytes: 0,
            next_seq: 1,
            dropped_events: 0,
        }
    }

    pub(crate) fn latest_seq(&self) -> u64 {
        self.next_seq.saturating_sub(1)
    }

    pub(crate) fn earliest_seq(&self) -> u64 {
        self.entries
            .front()
            .map_or(self.next_seq, |(ev, _)| ev.seq)
    }

    pub(crate) fn push(&mut self, kind: EventKind, timestamp_ms: u64) -> SpooledEvent {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        let event = SpooledEvent {
            seq,
            timestamp_ms,
            kind,
        };
        let approx_bytes = serde_json::to_vec(&event).map_or(128, |v| v.len().max(1));
        self.used_bytes = self.used_bytes.saturating_add(approx_bytes);
        self.entries.push_back((event.clone(), approx_bytes));

        while self.entries.len() > self.max_events
            || (self.entries.len() > 1 && self.used_bytes > self.max_bytes)
        {
            if let Some((_, bytes)) = self.entries.pop_front() {
                self.used_bytes = self.used_bytes.saturating_sub(bytes);
                self.dropped_events = self.dropped_events.saturating_add(1);
            }
        }
        event
    }

    /// Replay up to `limit` events with `seq > after_seq`.
    /// Reports an explicit gap whenever `after_seq + 1` precedes the oldest retained sequence.
    pub(crate) fn replay_from(&self, after_seq: u64, limit: usize) -> SpoolReplay {
        self.replay_from_budgeted(after_seq, limit, usize::MAX)
    }

    /// Replay up to `limit` events with `seq > after_seq`, stopping once adding another
    /// serialized event would exceed `max_bytes` (always returning at least 1 event if available).
    /// Sets `truncated = true` whenever a gap occurred or the batch stopped due to `max_bytes`.
    pub(crate) fn replay_from_budgeted(
        &self,
        after_seq: u64,
        limit: usize,
        max_bytes: usize,
    ) -> SpoolReplay {
        let latest = self.latest_seq();
        let earliest = self.earliest_seq();
        if self.entries.is_empty() {
            let gap = latest.saturating_sub(after_seq);
            return SpoolReplay {
                events: Vec::new(),
                next_seq: latest,
                earliest_seq: earliest,
                latest_seq: latest,
                gap_events: gap,
                truncated: gap > 0,
            };
        }
        if after_seq >= latest {
            return SpoolReplay {
                events: Vec::new(),
                next_seq: latest,
                earliest_seq: earliest,
                latest_seq: latest,
                gap_events: 0,
                truncated: false,
            };
        }
        let wanted = after_seq.saturating_add(1);
        let (gap_events, mut truncated) = if wanted < earliest {
            (earliest - wanted, true)
        } else {
            (0, false)
        };
        let mut events = Vec::new();
        let mut used_bytes = 0usize;
        for (ev, ev_bytes) in self.entries.iter().filter(|(ev, _)| ev.seq > after_seq) {
            if events.len() >= limit {
                break;
            }
            // Account for the comma separator in the JSON array (`+ 1` per entry).
            let entry_cost = ev_bytes.saturating_add(1);
            if !events.is_empty() && used_bytes.saturating_add(entry_cost) > max_bytes {
                truncated = true;
                break;
            }
            used_bytes = used_bytes.saturating_add(entry_cost);
            events.push(ev.clone());
        }
        let next_seq = events
            .last()
            .map_or(after_seq.max(earliest.saturating_sub(1)), |ev| ev.seq);
        SpoolReplay {
            events,
            next_seq,
            earliest_seq: earliest,
            latest_seq: latest,
            gap_events,
            truncated,
        }
    }

    pub(crate) fn cursor_info(&self) -> EventCursorInfo {
        EventCursorInfo {
            earliest_seq: self.earliest_seq(),
            latest_seq: self.latest_seq(),
            dropped_events: self.dropped_events,
            capacity_events: self.max_events,
            capacity_bytes: self.max_bytes,
        }
    }
}
