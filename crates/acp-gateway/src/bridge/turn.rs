//! A running turn, and how it is handed from one AgentRQ connection to the next.

use std::collections::VecDeque;

use serde_json::json;
use tokio_tungstenite::tungstenite::Utf8Bytes;

use super::server::changed;
use super::{Bridge, Talk, without_nulls};
use crate::commands::Commands;
use crate::replay::{JOURNAL_MAX_BYTES, ReplayRing, TurnJournal};
use crate::rpc::{CAUGHT_UP, Id, NamedTurn, abandoned_answer};

/// The id of the prompt of a turn that was taken over, as both sides agree on it.
pub(super) const TAKEN: &str = "0";

/// How much may wait for AgentRQ to keep up with a replay.
const REPLAY_MAX_BYTES: usize = 2 * JOURNAL_MAX_BYTES;

/// The turn AgentRQ named in its last prompt. It outlives its answer, until the
/// next prompt: the connection may be lost before AgentRQ has filed that.
#[derive(Debug)]
pub(super) struct Turn {
    name: NamedTurn,
    /// The agent's own ids for the session and the prompt.
    pub(super) session: String,
    pub(super) prompt: Id,
    pub(super) journal: TurnJournal,
    /// The agent's answer to the prompt, as it sent it.
    pub(super) answer: Option<Utf8Bytes>,
    pub(super) commands: Commands,
    /// Set while AgentRQ has the turn on offer and has not said whether it
    /// takes it. Meanwhile what the turn says is only kept.
    pub(super) offer: Option<Offer>,
}

#[derive(Debug)]
pub(super) struct Offer {
    /// Changes of the session, which came too late for the offer to describe.
    pub(super) held: Vec<Utf8Bytes>,
    /// What the agent said once the turn was over.
    pub(super) after: TurnJournal,
    /// The connection the turn was on.
    from: Option<String>,
}

impl Turn {
    pub(super) fn new(name: NamedTurn, session: String, prompt: Id) -> Self {
        Self {
            name,
            session,
            prompt,
            journal: TurnJournal::new(JOURNAL_MAX_BYTES),
            answer: None,
            commands: Commands::default(),
            offer: None,
        }
    }

    /// Whether the agent made this request in this turn, or right after it.
    fn asked(&self, request: &Id) -> bool {
        self.journal.asked(request)
            || self
                .offer
                .as_ref()
                .is_some_and(|offer| offer.after.asked(request))
    }

    /// Whether AgentRQ has not been told of this request.
    pub(super) fn withholds(&self, request: &Id) -> bool {
        self.offer.is_some() && self.asked(request)
    }

    /// Whether what the agent said is part of the turn, by the session or the
    /// prompt it names. A request that names neither could never be found
    /// again, so it is not.
    pub(super) fn has(&self, session: Option<&str>, about: Option<&Id>, is_request: bool) -> bool {
        match (session, about) {
            (Some(session), _) => session == self.session,
            (None, Some(about)) => *about == self.prompt,
            (None, None) => !is_request,
        }
    }
}

/// What is left to tell of a turn that was taken over, and all that came since.
/// It is sent as AgentRQ acknowledges what went before, so that the connection
/// can still be resumed.
#[derive(Debug, Default)]
pub(super) struct Replay {
    lines: VecDeque<Utf8Bytes>,
    bytes: usize,
}

impl Replay {
    fn add(&mut self, line: Utf8Bytes) {
        self.bytes += line.len();
        self.lines.push_back(line);
    }

    /// Puts a line at the end; not when too much waits already.
    pub(super) fn wait(&mut self, line: Utf8Bytes) -> bool {
        self.add(line);
        self.bytes <= REPLAY_MAX_BYTES
    }

    /// The next line, if `ring` has room for it.
    pub(super) fn next(&mut self, ring: &ReplayRing) -> Option<Utf8Bytes> {
        self.lines.front().filter(|line| ring.has_room(line))?;
        let line = self.lines.pop_front()?;
        self.bytes -= line.len();
        Some(line)
    }

    pub(super) fn is_over(&self) -> bool {
        self.lines.is_empty()
    }
}

impl Talk {
    pub(super) fn offering(&self) -> bool {
        self.turn.as_ref().is_some_and(|turn| turn.offer.is_some())
    }

    /// Takes the turn if it is on offer.
    pub(super) fn take_offered(&mut self) -> Option<Turn> {
        self.turn.take_if(|turn| turn.offer.is_some())
    }
}

impl Bridge {
    /// Keeps the running agent across a new AgentRQ connection, rather than
    /// starting it again and losing every session it holds. A turn AgentRQ can
    /// take over is offered to it and left running; all else the old connection
    /// left open is closed.
    pub(super) fn keep_agent(&mut self) {
        self.say(
            "[acp-gateway] AgentRQ started a new connection; keeping the agent and its sessions."
                .into(),
        );
        let takes_over = self.link.takes_over();
        let from = self.link.last_id.clone();
        let talk = &mut self.talk;
        let mut told = None;
        if let Some(turn) = &mut talk.turn {
            let before = turn.offer.take();
            if takes_over && turn.journal.complete() {
                let after = before.map(|offer| offer.after);
                turn.offer = Some(Offer {
                    held: Vec::new(),
                    after: after.unwrap_or_else(|| TurnJournal::new(JOURNAL_MAX_BYTES)),
                    from,
                });
                told = talk.prompts.remove_entry(&turn.prompt);
            }
        }
        talk.replay = None;
        talk.ring.reset();
        talk.received = 0;
        talk.unacknowledged = 0;
        talk.epoch += 1;
        talk.ids.clear();
        talk.waiting_initialize = None;
        talk.closing.clear();
        talk.prompts.clear();
        talk.prompts.extend(told);
        self.stop_watching();
        self.let_go();
    }

    /// Closes what the old connection left open: the agent's requests are
    /// answered as abandoned, and the turns AgentRQ was running are cancelled.
    /// All but those of a turn on offer.
    fn let_go(&mut self) {
        let turn = self.talk.turn.take().filter(|turn| turn.offer.is_some());
        let kept = turn.as_ref().map(|turn| turn.session.clone());
        let kept = kept.as_deref();
        self.abandon(|id| !turn.as_ref().is_some_and(|turn| turn.asked(id)));
        for session in std::mem::take(&mut self.talk.used) {
            if Some(session.as_str()) == kept {
                self.talk.used.push(session);
            } else {
                self.cancel_session(&session);
            }
        }
        self.talk.names.keep_only(kept);
        self.talk.turn = turn;
    }

    /// Answers those of the agent's requests that nobody will answer now.
    fn abandon(&mut self, which: impl Fn(&Id) -> bool) {
        let (gone, kept) = std::mem::take(&mut self.talk.asked)
            .into_iter()
            .partition(|(id, _)| which(id));
        self.talk.asked = kept;
        let gone: Vec<(Id, String)> = gone;
        for (id, method) in gone {
            self.tell(abandoned_answer(&id, &method));
        }
    }

    fn cancel_session(&mut self, session: &str) {
        let cancel = json!({ "jsonrpc": "2.0", "method": "session/cancel", "params": { "sessionId": session } });
        self.tell(cancel.to_string());
    }

    /// Forgets what AgentRQ's earlier connection called a session.
    pub(super) fn forget_session(&mut self, session: &str) {
        self.talk.used.retain(|used| used != session);
        self.talk.names.forget(session);
    }

    /// Tells AgentRQ of the turn the agent is in the middle of, or that there is
    /// none. Either names the connection before, which AgentRQ may still hold
    /// and would wait for.
    pub(super) fn offer_turn(&mut self) {
        let talk = &self.talk;
        let offered = talk.turn.as_ref().and_then(|turn| {
            let offer = turn.offer.as_ref()?;
            let session = talk.sessions.open.get(&turn.session);
            Some(json!({
                "connectionId": offer.from,
                "taskId": turn.name.task,
                "sessionId": talk.names.servers(&turn.session),
                "turn": turn.name.turn,
                "session": session.map(super::SessionState::describe),
            }))
        });
        let frame = offered.unwrap_or_else(|| json!({ "connectionId": self.link.last_id }));
        self.control("turn", without_nulls(frame));
    }

    pub(super) fn offer_answered(&mut self, accepted: bool) {
        let Some(mut turn) = self.talk.take_offered() else {
            return; // It answers an offer that was repeated.
        };
        if accepted && let Some(offer) = turn.offer.take() {
            return self.hand_over(turn, offer);
        }
        self.say("[acp-gateway] AgentRQ did not take the running turn over; cancelling it.".into());
        self.drop_turn(&turn, true);
        self.forget_session(&turn.session);
    }

    /// AgentRQ took the turn over: it is told the turn from its start, as if it
    /// had been there, and then what comes next as it comes.
    fn hand_over(&mut self, turn: Turn, offer: Offer) {
        let Offer { held, after, .. } = offer;
        if !turn.journal.complete() || !after.complete() {
            // AgentRQ has the turn by now, and gives it up only for a new
            // connection, which then carries the task on.
            self.say("[acp-gateway] The running turn said more than is kept to hand over; starting it again.".into());
            self.let_go();
            return self.connect_anew();
        }
        self.say("[acp-gateway] AgentRQ took the running turn over; the agent carries on.".into());
        let taken = Id::Number(TAKEN.into());
        self.talk.ids.insert(turn.prompt.clone(), taken.clone());
        let asked = &self.talk.asked;
        let open = |id: &Id| asked.iter().any(|(asked, _)| asked == id);
        let latest = self.talk.sessions.latest.get(&turn.session);
        let latest = latest.into_iter().flatten().map(|(_, line)| line.clone());
        let told = latest.chain(held).chain(turn.journal.lines(open));
        let mut replay = Replay::default();
        told.for_each(|line| replay.add(self.for_server(&line)));
        replay.add(Utf8Bytes::from_static(CAUGHT_UP));
        if let Some(answer) = &turn.answer {
            replay.add(changed(answer, |message| message.with_id(&taken)));
            for line in after.lines(open) {
                replay.add(self.for_server(&line));
            }
            self.talk.ids.remove(&turn.prompt);
        }
        self.talk.replay = Some(replay);
        self.talk.turn = Some(turn);
        self.replay_on();
    }

    /// Ends a turn AgentRQ did not take. Only the turn's own requests are
    /// closed, as AgentRQ may have been sent others meanwhile.
    pub(super) fn drop_turn(&mut self, turn: &Turn, cancel: bool) {
        self.abandon(|id| turn.asked(id));
        if cancel {
            self.cancel_session(&turn.session);
        }
    }
}
