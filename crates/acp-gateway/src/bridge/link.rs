//! The connection to AgentRQ: when it is made, resumed, given up and retried.

use std::time::{Duration, Instant};

use tokio_tungstenite::tungstenite::Utf8Bytes;

use super::{Action, Answer, Bridge, Now};
use crate::control::{Control, TAKEOVER_SUBPROTOCOL};
use crate::endpoint::{Introduction, Verdict, backoff, preflight_url, shown, verdict};

/// Close codes after which connecting again cannot help: another version, a
/// login, and a policy.
const FATAL_CLOSES: [u16; 3] = [4002, 4003, 1008];
/// The errors AgentRQ sends before such a close.
const FATAL_ERRORS: [&str; 4] = [
    "version_mismatch",
    "auth_required",
    "unauthorized",
    "workspace_archived",
];
/// AgentRQ asks for a new agent process.
const RESTART: u16 = 4000;
/// AgentRQ does not know the connection that was to be resumed.
const UNKNOWN_CONNECTION: u16 = 4001;
/// What a connection that just ended is said to have been closed with.
const ABNORMAL: u16 = 1006;

/// An agent that asks for a sign-in again within this long of one is not
/// helped by another.
const SIGN_IN_AGAIN: Duration = Duration::from_secs(5 * 60);

const ASKED: &str = "AgentRQ asked for it";

/// So many frames are acknowledged at once, and fewer after a second.
const ACKNOWLEDGE_EVERY: u32 = 64;
const CHECK_EVERY: Duration = Duration::from_secs(1);
/// How long AgentRQ has to welcome a connection: a silent server would hold it for minutes.
const HANDSHAKE: Duration = Duration::from_secs(30);
/// AgentRQ pings every 25 s: with three of those unheard the connection is dead.
const SILENCE: Duration = Duration::from_secs(75);
/// A connection that was not pinged yet is given longer: a frame too large to
/// arrive in time is resumed once, and the replay comes ahead of any ping.
const SILENCE_BEFORE_PINGS: Duration = Duration::from_secs(5 * 60);
/// So many connections in a row fail before the preflight is asked before each.
const PREFLIGHT_AFTER: u32 = 5;
/// How long "no access to this workspace" has to be the answer before it is believed.
const NO_ACCESS: Duration = Duration::from_secs(10 * 60);
/// A longer gap between two such answers counts for nothing: it is longer than
/// the slowest try, so the machine slept.
const NO_ACCESS_GAP: Duration = Duration::from_secs(2 * 60);

/// The connection, and what is known of the ones before it.
#[derive(Debug, Default)]
pub(super) struct Link {
    socket: Option<Socket>,
    /// The connection that can be resumed.
    id: Option<String>,
    /// The last one there was, even when it cannot be resumed.
    pub(super) last_id: Option<String>,
    /// When to connect again, and whether as a new connection.
    retry: Option<(Instant, bool)>,
    /// What the preflight that is being asked is for.
    check: Option<Check>,
    attempts: u32,
    /// How many sockets in a row closed without a welcome.
    unwelcomed: u32,
    /// For how long "no access" has been the answer, and when it last was.
    no_access: Option<(Duration, Now)>,
    /// Whether the last preflight passed although sockets were failing.
    passed: bool,
    /// What was last said of why AgentRQ cannot be reached, so that it is said once.
    outage: Option<String>,
    /// Whether AgentRQ said that it will not have this gateway.
    refused: bool,
    /// Whether it said that the agent has to be signed in, and that can be done here.
    pub(super) sign_in: bool,
}

#[derive(Debug)]
struct Socket {
    /// The subprotocol AgentRQ picked, once it is open.
    protocol: Option<String>,
    /// Whether AgentRQ said welcome. Until then, what the agent says is only kept.
    welcomed: bool,
    /// When it is next looked at; until it is welcomed, when it is given up.
    check: Instant,
    pinged: bool,
    heard: Now,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Check {
    /// To start at all.
    Start,
    /// To connect, and whether as a new connection.
    Connect(bool),
    /// Nothing any more, but a refusal still counts.
    Nothing,
}

impl Link {
    pub(super) fn check_first(&mut self) {
        self.check = Some(Check::Start);
    }

    pub(super) fn opened(&mut self, protocol: String) {
        if let Some(socket) = &mut self.socket {
            socket.protocol = Some(protocol);
        }
    }

    pub(super) fn heard(&mut self, now: Now) {
        if let Some(socket) = &mut self.socket {
            socket.heard = now;
        }
    }

    pub(super) fn pinged(&mut self, now: Now) {
        if let Some(socket) = self.socket.as_mut().filter(|socket| socket.welcomed) {
            socket.pinged = true;
            socket.heard = now;
        }
    }

    pub(super) fn is_open(&self) -> bool {
        self.socket
            .as_ref()
            .is_some_and(|socket| socket.protocol.is_some())
    }

    /// Whether ACP messages can be sent.
    pub(super) fn is_ready(&self) -> bool {
        self.socket.as_ref().is_some_and(|socket| socket.welcomed)
    }

    /// Whether this AgentRQ can take a running turn over.
    pub(super) fn takes_over(&self) -> bool {
        self.socket
            .as_ref()
            .is_some_and(|socket| socket.protocol.as_deref() == Some(TAKEOVER_SUBPROTOCOL))
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        let check = self.socket.as_ref().map(|socket| socket.check);
        check.or_else(|| self.retry.map(|(at, _)| at))
    }
}

impl Bridge {
    pub(super) fn preflight_answered(&mut self, answer: Result<Answer, String>) {
        let Some(check) = self.link.check.take() else {
            return;
        };
        if !self.may_connect(answer) {
            return self.stop(1);
        }
        match check {
            Check::Start => {
                self.start_agent();
                self.connect(true);
            }
            Check::Connect(anew) => self.connect(anew),
            Check::Nothing => {}
        }
    }

    /// What a failed upgrade does not tell apart: whether the endpoint is there,
    /// and the token good. Only a refusal that will not pass says no: a server
    /// that is down or starting, or behind a proxy that fails, is tried again.
    fn may_connect(&mut self, answer: Result<Answer, String>) -> bool {
        let url = shown(&preflight_url(&self.settings.endpoint));
        let passed = std::mem::take(&mut self.link.passed);
        let before = self.link.no_access.take();
        let answer = match answer {
            Ok(answer) => answer,
            Err(why) => {
                self.say_outage(
                    &format!("unreachable {why}"),
                    &format!("AgentRQ cannot be reached at {url} ({why})"),
                );
                return true;
            }
        };
        let (why, advice) = match verdict(&url, answer.status, &answer.authenticate, &answer.body) {
            Verdict::Ok => {
                // Only the second pass says something: the first is also how an
                // outage that has just ended looks.
                if passed {
                    self.say_outage(
                        "not accepted",
                        &format!("AgentRQ answers at {url} but no WebSocket comes up: a proxy may not pass Upgrade for /api/acp/, or the workspace has too many agents connected"),
                    );
                }
                self.link.passed = self.link.unwelcomed >= PREFLIGHT_AFTER;
                return true;
            }
            Verdict::Later(why) => {
                self.say_outage(&format!("HTTP {}", answer.status), &why);
                return true;
            }
            Verdict::Unsure(why, advice) => {
                let lasted = before.map_or(Duration::ZERO, |(lasted, at)| {
                    let gap = self.now.since(at);
                    lasted
                        + if gap <= NO_ACCESS_GAP {
                            gap
                        } else {
                            Duration::ZERO
                        }
                });
                self.link.no_access = Some((lasted, self.now));
                if lasted < NO_ACCESS {
                    let minutes = NO_ACCESS.as_secs() / 60;
                    self.say_outage(
                        "no access",
                        &format!("{why}. A server that is starting can say so too, so this is given {minutes} minutes"),
                    );
                    return true;
                }
                (why, advice)
            }
            Verdict::Never(why, advice) => (why, advice),
        };
        self.say(format!(
            "[acp-gateway] {why}. Giving up: {advice}, then start acp-gateway again."
        ));
        false
    }

    fn say_outage(&mut self, key: &str, message: &str) {
        if self.link.outage.as_deref() != Some(key) {
            self.link.outage = Some(key.to_owned());
            self.say(format!(
                "[acp-gateway] {message}. Trying again until AgentRQ answers."
            ));
        }
    }

    fn connect(&mut self, anew: bool) {
        let resume = self
            .link
            .id
            .clone()
            .filter(|_| !anew && self.talk.ring.resumable())
            .map(|id| (id, self.talk.received));
        let introduction = Introduction {
            agent_instance: self.process.as_ref().map(|agent| agent.instance.clone()),
            resume,
            ..self.settings.introduction.clone()
        };
        self.link.refused = false;
        self.link.sign_in = false;
        self.link.socket = Some(Socket {
            protocol: None,
            welcomed: false,
            check: self.now.steady + HANDSHAKE,
            pinged: false,
            heard: self.now,
        });
        self.actions.push(Action::Connect(introduction.headers()));
    }

    /// Opens a new connection in place of the one there is, straight away.
    pub(super) fn connect_anew(&mut self) {
        self.hang_up();
        self.link.id = None;
        self.connect(true);
    }

    /// Closes the connection on purpose.
    pub(super) fn hang_up(&mut self) {
        if self.link.socket.take().is_some() {
            self.actions.push(Action::Close);
        }
    }

    fn connect_later(&mut self, anew: bool) {
        let delay = backoff(self.link.attempts, (self.random)());
        self.link.attempts += 1;
        self.debug(format!("[native] Reconnecting in {} ms", delay.as_millis()));
        self.link.retry = Some((self.now.steady + delay, anew));
    }

    pub(super) fn tick_link(&mut self) {
        if let Some((_, anew)) = self.link.retry.take_if(|(at, _)| *at <= self.now.steady) {
            if self.link.unwelcomed < PREFLIGHT_AFTER {
                return self.connect(anew);
            }
            self.link.check = Some(Check::Connect(anew));
            self.actions.push(Action::Preflight);
        }
        let now = self.now;
        let due = |socket: &&mut Socket| socket.check <= now.steady;
        let Some(socket) = self.link.socket.as_mut().filter(due) else {
            return;
        };
        if !socket.welcomed {
            let reason = format!("no welcome in {} s", HANDSHAKE.as_secs());
            return self.lost(ABNORMAL, &reason);
        }
        socket.check = now.steady + CHECK_EVERY;
        // One that died without a close, as the server or a proxy lost power or
        // hangs, would otherwise be waited on for ever.
        let limit = if socket.pinged {
            SILENCE
        } else {
            SILENCE_BEFORE_PINGS
        };
        if now.since(socket.heard) > limit {
            self.say(format!(
                "[acp-gateway] Nothing heard from AgentRQ for {} s; reconnecting.",
                limit.as_secs()
            ));
            return self.lost(ABNORMAL, "silent");
        }
        if self.talk.unacknowledged > 0 {
            self.acknowledge();
        }
    }

    /// An ACP message came.
    pub(super) fn count_received(&mut self) {
        self.talk.received += 1;
        self.talk.unacknowledged += 1;
        if self.talk.unacknowledged >= ACKNOWLEDGE_EVERY {
            self.acknowledge();
        }
    }

    fn acknowledge(&mut self) {
        if self.link.is_ready() {
            self.talk.unacknowledged = 0;
            self.control("ack", serde_json::json!({ "received": self.talk.received }));
        }
    }

    /// The connection is over: closed by the other side, or given up here.
    pub(super) fn lost(&mut self, code: u16, reason: &str) {
        let Some(socket) = &self.link.socket else {
            return;
        };
        if !socket.welcomed {
            self.link.unwelcomed += 1;
        }
        self.hang_up();
        let why = if reason.is_empty() {
            format!("({code})")
        } else {
            format!("({code}): {reason}")
        };
        if self.link.sign_in {
            return self.sign_in();
        }
        if self.link.refused || FATAL_CLOSES.contains(&code) {
            if !self.link.refused {
                self.say(format!("[acp-gateway] AgentRQ closed the connection {why}"));
            }
            return self.stop(1);
        }
        if code == RESTART {
            self.restart_agent(if reason.is_empty() { ASKED } else { reason });
        } else {
            self.debug(format!("[native] Connection closed {why}"));
        }
        // The new connection that follows an unknown one keeps the agent.
        let anew = matches!(code, RESTART | UNKNOWN_CONNECTION);
        if anew {
            self.link.id = None;
        }
        self.connect_later(anew);
    }

    /// Has the agent signed in here, as AgentRQ cannot.
    pub(super) fn sign_in(&mut self) {
        self.say("[acp-gateway] The agent needs a login AgentRQ cannot run; logging it in at this terminal.".into());
        self.stop_watching();
        self.stop_relaying();
        if self.process.take().is_some() {
            self.actions.push(Action::Kill);
        }
        self.actions.push(Action::SignIn);
    }

    pub(super) fn signed_in(&mut self, outcome: Result<(), String>) {
        if let Err(why) = outcome {
            self.say(format!("[acp-gateway] The login did not work: {why}"));
            return self.stop(1);
        }
        self.signed_in = Some(self.now);
        self.start_agent();
        self.connect_anew();
    }

    /// Whether signing in at the terminal may help.
    fn can_sign_in(&self) -> bool {
        let lately = |at| self.now.since(at) <= SIGN_IN_AGAIN;
        !self.signed_in.is_some_and(lately) && (self.settings.interactive)()
    }

    /// The agent is gone, and the connection with it until the next one runs.
    pub(super) fn disconnect(&mut self) {
        self.hang_up();
        self.link.retry = None;
        self.link.check = self.link.check.map(|_| Check::Nothing);
    }

    pub(super) fn controlled(&mut self, control: &Control) {
        match control.kind.as_str() {
            "welcome" => self.welcomed(control),
            "ack" => {
                let received = control.count("received").unwrap_or(0);
                self.talk.ring.acknowledge(received);
                self.replay_on();
            }
            "turn" => self.offer_answered(control.is("accepted")),
            "restart" => {
                self.restart_agent(control.text("reason").unwrap_or(ASKED));
                self.connect_anew();
            }
            "error" => {
                let code = control.text("code").or_else(|| control.text("error"));
                let message = control.text("message").or(code).unwrap_or("unknown error");
                if code == Some("auth_required") && self.can_sign_in() {
                    self.debug(format!("[native] {message}"));
                    self.link.sign_in = true;
                    return;
                }
                self.say(format!("[acp-gateway] {message}"));
                if code.is_some_and(|code| FATAL_ERRORS.contains(&code)) {
                    self.link.refused = true;
                }
            }
            // Others are ignored, so that the protocol can grow.
            _ => {}
        }
    }

    fn welcomed(&mut self, welcome: &Control) {
        self.link.unwelcomed = 0;
        self.link.attempts = 0;
        self.link.no_access = None;
        self.link.passed = false;
        if self.link.outage.take().is_some() {
            self.say("[acp-gateway] AgentRQ answers again.".into());
        }
        let resumed = welcome.is("resumed");
        let mut missed: Vec<Utf8Bytes> = Vec::new();
        if resumed {
            let received = welcome.count("received").unwrap_or(0);
            let Some(frames) = self.talk.ring.after(received) else {
                // AgentRQ kept the connection, but what it missed is gone here.
                // A new one keeps the agent.
                self.say("[acp-gateway] What AgentRQ missed while disconnected can no longer be replayed; reconnecting.".into());
                return self.connect_anew();
            };
            missed = frames;
            self.talk.ring.acknowledge(received);
        } else if self.talk.bound {
            self.keep_agent();
        } else {
            self.say("[acp-gateway] Connected to AgentRQ; waiting for tasks...".into());
            missed = self.talk.ring.after(0).unwrap_or_default();
        }
        // A resumed connection may not have heard the offer.
        if self.link.takes_over() && (self.talk.offering() || !resumed) {
            self.offer_turn();
        }
        self.link.id = welcome.text("connectionId").map(str::to_owned);
        self.link.last_id.clone_from(&self.link.id);
        self.talk.bound = true;
        if let Some(socket) = &mut self.link.socket {
            socket.welcomed = true;
            socket.check = self.now.steady + CHECK_EVERY;
        }
        self.debug(format!(
            "[native] Connected to AgentRQ ({} connection {})",
            if resumed { "resumed" } else { "new" },
            self.link.id.as_deref().unwrap_or("without a name")
        ));
        self.actions.extend(missed.into_iter().map(Action::Send));
        self.replay_on();
    }

    /// Keeps a message for AgentRQ, and sends it if there is a connection.
    pub(super) fn send_on(&mut self, line: Utf8Bytes) {
        if let Some(replay) = &mut self.talk.replay {
            if replay.wait(line) {
                return;
            }
            // AgentRQ does not keep up, or is away. A new connection is told the
            // turn anew, from the journal, if that still has all of it.
            self.say("[acp-gateway] Too much waits behind the turn AgentRQ is being told; starting a new connection.".into());
            self.talk.replay = None;
            self.talk.ring.lose();
            if self.link.is_ready() {
                self.connect_anew();
            }
            return;
        }
        self.keep_and_send(line);
    }

    /// Sends on what a replay still has waiting, as far as there is room: what
    /// is sent has to stay resumable.
    pub(super) fn replay_on(&mut self) {
        let Some(mut replay) = self.talk.replay.take() else {
            return;
        };
        while let Some(line) = replay.next(&self.talk.ring) {
            self.keep_and_send(line);
        }
        self.talk.replay = Some(replay).filter(|replay| !replay.is_over());
    }

    fn keep_and_send(&mut self, line: Utf8Bytes) {
        self.talk.ring.push(line.clone());
        if self.link.is_ready() {
            self.actions.push(Action::Send(line));
        }
    }
}
