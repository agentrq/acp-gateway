//! What AgentRQ sends the agent.

use tokio_tungstenite::tungstenite::Utf8Bytes;

use super::turn::{TAKEN, Turn};
use super::{Bridge, SessionRequest, Talk, add};
use crate::control::{Control, is_control};
use crate::json::Object;
use crate::log::describe_ask;
use crate::rpc::{Ask, Id, Message, opens_session, prepare_session, take_turn_meta};

/// `line` changed by `change`, when it is a message.
pub(super) fn changed(line: &Utf8Bytes, change: impl FnOnce(Message<'_>) -> String) -> Utf8Bytes {
    Message::read(line).map_or_else(|| line.clone(), |message| change(message).into())
}

impl Talk {
    /// The id the agent knows a request of this connection by.
    fn agents_id(&self, id: &Id) -> Id {
        match self.epoch {
            0 => id.clone(),
            epoch => Id::Text(format!("{epoch}:{id}")),
        }
    }

    /// Takes one of the agent's requests off those that wait for an answer.
    pub(super) fn take_asked(&mut self, id: &Id) -> Option<String> {
        let at = self.asked.iter().position(|(asked, _)| asked == id)?;
        Some(self.asked.remove(at).1)
    }
}

impl Bridge {
    pub(super) fn frame(&mut self, frame: Utf8Bytes) {
        self.link.heard(self.now);
        if is_control(&frame) {
            if let Some(control) = Control::read(&frame) {
                self.controlled(&control);
            }
            return;
        }
        // Counted even when it is dropped: a resumed connection would send it,
        // and all after it, again.
        self.count_received();
        if frame.contains('\n') {
            return self
                .say("[acp-gateway] Dropped a frame from AgentRQ that contains a newline.".into());
        }
        let Some(message) = Message::read(&frame) else {
            return self.tell(frame);
        };
        if message.method.as_deref().is_some_and(opens_session) {
            let handover = self.handover();
            let ours = handover.ours(&self.settings.servers);
            let prepared = prepare_session(&message, &self.settings.cwd, &ours, |server| {
                handover.theirs(server)
            });
            let prepared = prepared.map_or_else(|| frame.clone(), Utf8Bytes::from);
            if let Some(message) = Message::read(&prepared) {
                self.pass_on(&message, prepared.clone());
            }
            return;
        }
        self.pass_on(&message, frame.clone());
    }

    fn pass_on(&mut self, message: &Message<'_>, mut line: Utf8Bytes) {
        let Some(method) = message.method.as_deref() else {
            self.note_verdict(message);
            return self.tell(line);
        };
        let params = message.params().unwrap_or_default();
        let opens = opens_session(method);
        let prompts = method == "session/prompt";
        if message.id.is_some() && (opens || prompts) {
            self.give_way(opens);
        }

        let mut named = None;
        let mut closing = None;
        let mut session = params.text("sessionId");
        let ask = if prompts {
            Ask::read(&params)
        } else {
            Ask::default()
        };
        if let Some(given) = &mut session {
            if prompts {
                if let Some((bare, turn)) = take_turn_meta(message) {
                    line = bare.into();
                    named = turn;
                }
                if let Some(task) = &ask.task {
                    self.carry_on(task, given);
                }
            }
            let agents = self.talk.names.agents(given).to_owned();
            if agents != *given {
                line = changed(&line, |message| message.with_param("sessionId", &agents));
            }
            if matches!(method, "session/close" | "session/delete") {
                self.talk.tasks.retain(|_, session| *session != agents);
                self.talk.used.retain(|session| *session != agents);
                self.talk.sessions.open.remove(&agents);
                self.talk.sessions.latest.remove(&agents);
                closing = Some(agents.clone());
            } else {
                add(&mut self.talk.used, &agents);
            }
            *given = agents;
        }
        if method == "$/cancel_request"
            && let Some(request) = params.get("requestId").and_then(Id::read)
        {
            line = self.cancel(&request, line);
        }
        let Some(id) = &message.id else {
            return self.tell(line);
        };

        let agents = self.talk.agents_id(id);
        if method == "initialize" {
            // The agent was initialized once and still runs: a new connection
            // is given that answer, rather than it a second handshake.
            if let Some(result) = &self.talk.initialized {
                let mut answer = Object::default();
                answer.set("jsonrpc", &"2.0");
                answer.set("id", id);
                answer.set_text("result", result);
                let answer = answer.to_string();
                return self.send_on(answer.into());
            }
            if self.talk.initializing.is_some() {
                self.talk.waiting_initialize = Some(id.clone());
                return;
            }
            self.talk.initializing = Some(agents.clone());
        }
        if method == "authenticate" {
            self.watch_sign_in(&agents, params.text("methodId"));
        }
        if opens {
            self.watch_opening(&agents, method);
        }
        if prompts {
            self.talk.turn = session
                .clone()
                .zip(named)
                .map(|(session, named)| Turn::new(named, session, agents.clone()));
            self.talk.prompts.insert(agents.clone(), ask.task.clone());
            self.say(format!(
                "\n{}",
                describe_ask(&ask.text, ask.task.as_deref())
            ));
        }
        if opens || matches!(method, "session/set_mode" | "session/set_config_option") {
            let request = SessionRequest {
                method: method.to_owned(),
                session,
                mode: params.text("modeId"),
            };
            self.talk.sessions.requests.insert(agents.clone(), request);
        }
        if let Some(session) = closing {
            self.talk.closing.insert(agents.clone(), session);
        }
        if self.talk.epoch > 0 {
            line = changed(&line, |message| message.with_id(&agents));
            self.talk.ids.insert(agents, id.clone());
        }
        self.tell(line);
    }

    /// Says what the person decided about a permission.
    fn note_verdict(&mut self, answer: &Message<'_>) {
        let asked = answer.id.as_ref().and_then(|id| self.talk.take_asked(id));
        if asked.as_deref() != Some("session/request_permission") {
            return;
        }
        let result = answer.result().and_then(Object::parse);
        let Some(outcome) = result.as_ref().and_then(|result| result.object("outcome")) else {
            return;
        };
        let given = |name: &str| outcome.text(name).filter(|text| !text.is_empty());
        let kind = given("outcome");
        let option = given("optionId").filter(|_| kind.as_deref() == Some("selected"));
        if let Some(verdict) = option.or(kind) {
            self.say(format!("✅ Permission verdict received: {verdict}"));
        }
    }

    /// AgentRQ goes on without the turn on offer, or it was stopped there: its
    /// answer to the offer was lost with a connection, and is of no more use.
    fn give_way(&mut self, opens: bool) {
        if let Some(turn) = self.talk.take_offered() {
            self.drop_turn(&turn, turn.answer.is_none());
            if opens {
                self.forget_session(&turn.session);
            }
        }
    }

    /// Has a prompt for a task go to the session the task already has.
    fn carry_on(&mut self, task: &str, session: &str) {
        let renamed = self.talk.epoch > 0 && !self.talk.names.to_agent.contains_key(session);
        let kept = self.talk.tasks.get(task).cloned();
        if let Some(kept) = kept.filter(|kept| renamed && kept != session) {
            self.talk.names.add(session, &kept);
            self.debug(format!(
                "[native] Task {task} carries on in its session {kept} (AgentRQ calls it {session})"
            ));
        }
        let agents = self.talk.names.agents(session).to_owned();
        self.talk.tasks.insert(task.to_owned(), agents);
    }

    /// AgentRQ takes a request back.
    fn cancel(&mut self, request: &Id, line: Utf8Bytes) -> Utf8Bytes {
        let taken = Id::Number(TAKEN.into());
        let prompt = self.talk.turn.as_ref().map(|turn| &turn.prompt);
        let prompt =
            prompt.filter(|prompt| *request == taken && self.talk.ids.get(prompt) == Some(&taken));
        let agents = prompt
            .cloned()
            .unwrap_or_else(|| self.talk.agents_id(request));
        self.talk.prompts.remove(&agents);
        self.watched_cancelled(&agents);
        if self.talk.epoch == 0 {
            return line;
        }
        changed(&line, |message| message.with_param("requestId", &agents))
    }
}
