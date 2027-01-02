//! What is kept of what was sent, so that a dropped connection can resume, or
//! a new one take a running turn over, without losing or repeating anything.

use std::collections::{HashSet, VecDeque};

use tokio_tungstenite::tungstenite::Utf8Bytes;

use crate::rpc::Id;

const MAX_FRAMES: usize = 1024;
const MAX_BYTES: usize = 8 * 1024 * 1024;

/// What a turn's journal may hold.
pub const JOURNAL_MAX_BYTES: usize = 16 * 1024 * 1024;

/// The frames sent to AgentRQ that it has not acknowledged, oldest first.
///
/// The same rules as the server's ring: an acknowledgement takes frames off
/// the front, a resume replays what is past the server's count, and once it
/// overflowed the connection cannot be resumed.
#[derive(Debug, Default)]
pub struct ReplayRing {
    frames: VecDeque<Utf8Bytes>,
    bytes: usize,
    sent: u64,
    lost: bool,
}

impl ReplayRing {
    /// How many frames were sent since the last reset.
    pub fn sent(&self) -> u64 {
        self.sent
    }

    /// Whether everything that is not acknowledged is still here.
    pub fn resumable(&self) -> bool {
        !self.lost
    }

    /// Keeps a frame that is sent. It shares its bytes with the sender.
    pub fn push(&mut self, frame: Utf8Bytes) {
        self.sent += 1;
        if self.lost {
            return;
        }
        self.bytes += frame.len();
        self.frames.push_back(frame);
        if self.frames.len() > MAX_FRAMES || self.bytes > MAX_BYTES {
            self.lose();
        }
    }

    /// Gives the frames up: the connection cannot be resumed any more.
    pub fn lose(&mut self) {
        let sent = self.sent;
        *self = Self {
            sent,
            lost: true,
            ..Self::default()
        };
    }

    /// Whether half the ring stays free with this frame in it, for a sender that can wait.
    pub fn has_room(&self, frame: &str) -> bool {
        self.frames.is_empty()
            || (self.frames.len() < MAX_FRAMES / 2 && self.bytes + frame.len() <= MAX_BYTES / 2)
    }

    /// AgentRQ has received this many frames.
    pub fn acknowledge(&mut self, received: u64) {
        if let Some(waiting) = self.waiting(received) {
            while self.frames.len() > waiting {
                self.bytes -= self.frames.pop_front().map_or(0, |frame| frame.len());
            }
        }
    }

    /// What was sent after the first `received` frames, unless some of it is gone.
    pub fn after(&self, received: u64) -> Option<Vec<Utf8Bytes>> {
        let waiting = self.waiting(received).filter(|_| !self.lost)?;
        let start = self.frames.len().checked_sub(waiting)?;
        Some(self.frames.range(start..).cloned().collect())
    }

    /// Starts over, for a new connection.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// How many frames are past that count, unless so many were never sent.
    fn waiting(&self, received: u64) -> Option<usize> {
        self.sent
            .checked_sub(received)
            .and_then(|waiting| waiting.try_into().ok())
    }
}

/// What the agent has said in the turn it is running, oldest first, so that a
/// new connection can be told all of it. Past its limit it is dropped whole: a
/// turn with a gap is not one to hand over.
#[derive(Debug)]
pub struct TurnJournal {
    max: usize,
    bytes: usize,
    complete: bool,
    entries: Vec<(Utf8Bytes, Option<Id>)>,
    /// Kept past the limit, so that a turn too long to hand over still has its requests closed.
    requests: HashSet<Id>,
}

impl TurnJournal {
    /// An empty journal that holds `max` bytes.
    pub fn new(max: usize) -> Self {
        Self {
            max,
            bytes: 0,
            complete: true,
            entries: Vec::new(),
            requests: HashSet::new(),
        }
    }

    /// Whether it still has all of the turn.
    pub fn complete(&self) -> bool {
        self.complete
    }

    /// Notes a line; `request` is its id when it is a request of the agent's.
    pub fn push(&mut self, line: Utf8Bytes, request: Option<Id>) {
        self.requests.extend(request.clone());
        if !self.complete {
            return;
        }
        self.bytes += line.len();
        self.entries.push((line, request));
        if self.bytes > self.max {
            self.complete = false;
            self.entries = Vec::new();
        }
    }

    /// Whether the agent made this request in this turn.
    pub fn asked(&self, request: &Id) -> bool {
        self.requests.contains(request)
    }

    /// The turn so far, with only the requests that are still `open`.
    pub fn lines(&self, open: impl Fn(&Id) -> bool) -> Vec<Utf8Bytes> {
        let told = |(_, request): &&(_, Option<Id>)| request.as_ref().is_none_or(&open);
        self.entries
            .iter()
            .filter(told)
            .map(|(line, _)| line.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn filled(frames: u64) -> ReplayRing {
        let mut ring = ReplayRing::default();
        for n in 1..=frames {
            ring.push(format!("f{n}").into());
        }
        ring
    }

    fn after(ring: &ReplayRing, received: u64) -> Option<String> {
        ring.after(received).map(|frames| {
            frames
                .iter()
                .map(Utf8Bytes::as_str)
                .collect::<Vec<_>>()
                .join(",")
        })
    }

    #[test]
    fn what_agentrq_has_not_received_is_replayed() {
        let ring = filled(3);
        assert_eq!(ring.sent(), 3);
        assert_eq!(after(&ring, 0).unwrap(), "f1,f2,f3");
        assert_eq!(after(&ring, 2).unwrap(), "f3");
        assert_eq!(after(&ring, 3).unwrap(), "");
        assert_eq!(after(&ring, 4), None, "it was never sent so many");
    }

    #[test]
    fn what_is_acknowledged_is_gone() {
        let mut ring = filled(3);
        ring.acknowledge(2);
        assert_eq!(
            (after(&ring, 1), after(&ring, 2).unwrap()),
            (None, "f3".into())
        );
        ring.acknowledge(1);
        ring.acknowledge(99);
        assert_eq!(after(&ring, 2).unwrap(), "f3");
        ring.push("f4".into());
        assert_eq!(after(&ring, 2).unwrap(), "f3,f4");
    }

    #[test]
    fn an_overflow_ends_the_hope_of_resuming() {
        let mut ring = filled(1024);
        assert!(ring.resumable());
        ring.push("one more".into());
        ring.push("and another".into());
        assert!(!ring.resumable());
        assert_eq!(
            (ring.sent(), after(&ring, 1025), after(&ring, 0)),
            (1026, None, None)
        );
        ring.reset();
        assert!(ring.resumable());
        assert_eq!((ring.sent(), after(&ring, 0).unwrap()), (0, String::new()));
    }

    #[test]
    fn bytes_count_as_well_as_frames() {
        let big = Utf8Bytes::from("é".repeat(2 * 1024 * 1024));
        let mut ring = ReplayRing::default();
        ring.push(big.clone());
        ring.push(big.clone());
        assert!(ring.resumable(), "8 MiB is the most it holds");
        ring.acknowledge(1);
        ring.push(big);
        assert!(ring.resumable(), "an acknowledged frame makes room");
        ring.push("x".into());
        assert!(!ring.resumable());
    }

    #[test]
    fn a_sender_that_can_wait_leaves_half_of_it_free() {
        let half = "x".repeat(4 * 1024 * 1024);
        let mut ring = ReplayRing::default();
        assert!(
            ring.has_room(&half.repeat(3)),
            "an empty one takes anything"
        );
        ring.push("x".into());
        assert!(ring.has_room("y") && !ring.has_room(&half));
        assert!(filled(511).has_room("y") && !filled(512).has_room("y"));
    }

    #[test]
    fn a_journal_tells_the_turn_without_what_was_answered() {
        let (a, b) = (Id::Number("1".into()), Id::Number("2".into()));
        let mut journal = TurnJournal::new(10);
        journal.push("said".into(), None);
        journal.push("a?".into(), Some(a.clone()));
        journal.push("b?".into(), Some(b.clone()));
        assert!(journal.complete());
        assert_eq!(
            journal.lines(|id| *id == b),
            ["said", "b?"].map(Utf8Bytes::from)
        );
        assert!(journal.asked(&a));

        journal.push("too much".into(), Some(Id::Text("c".into())));
        journal.push("d?".into(), Some(Id::Text("d".into())));
        assert!(!journal.complete() && journal.lines(|_| true).is_empty());
        assert!(
            journal.asked(&a)
                && journal.asked(&Id::Text("c".into()))
                && journal.asked(&Id::Text("d".into()))
        );
        assert!(!journal.asked(&Id::Text("e".into())));
    }
}
