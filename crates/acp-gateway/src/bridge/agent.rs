//! The agent process, and what it sends AgentRQ.

use std::collections::VecDeque;
use std::time::Duration;

use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Utf8Bytes;

use super::server::changed;
use super::watch::error_text;
use super::{Action, Bridge, SessionState, Talk};
use crate::control::{is_control, stderr_tail};
use crate::endpoint::respawn_delay;
use crate::json::{self, Object};
use crate::log::describe_finish;
use crate::rpc::{Id, Message, opens_session};

/// An agent that exits this often within this long is not started again.
const EXITS: usize = 5;
const EXITS_WITHIN: Duration = Duration::from_secs(5 * 60);
/// How much of the agent's stderr is kept to explain an exit.
const STDERR_LINES: usize = 40;
const STDERR_LINE_BYTES: usize = 8 * 1024;

/// Session updates of which a new connection needs only the last.
const LATEST_UPDATES: [&str; 2] = ["available_commands_update", "usage_update"];
/// Session updates whose outcome an offer of a turn describes.
const SESSION_UPDATES: [&str; 2] = ["current_mode_update", "config_option_update"];
/// How codex-acp names itself. It closes every command that ends with the turn,
/// and leaves open only one it lost sight of, which then runs on. Other agents
/// may leave any call open when they are stopped, so that says nothing there.
const CODEX_ACP: &str = "@agentclientprotocol/codex-acp";

const CANCEL_REQUEST: &str = "$/cancel_request";

/// An agent process.
#[derive(Debug)]
pub(super) struct Process {
    /// Tells AgentRQ this process from the one after it.
    pub(super) instance: String,
    /// The last lines of its stderr, and the start of the next.
    stderr: VecDeque<String>,
    partial: Vec<u8>,
}

impl Process {
    fn new() -> Self {
        Self {
            instance: unique_name(),
            stderr: VecDeque::new(),
            partial: Vec::new(),
        }
    }

    fn note_stderr(&mut self, bytes: &[u8]) {
        for piece in bytes.split_inclusive(|&byte| byte == b'\n') {
            self.partial.extend_from_slice(piece);
            if piece.ends_with(b"\n") {
                self.end_line();
            } else {
                self.partial.truncate(STDERR_LINE_BYTES);
            }
        }
    }

    fn end_line(&mut self) {
        let line = std::mem::take(&mut self.partial);
        let line = String::from_utf8_lossy(&line);
        let line = line.trim_end_matches(['\r', '\n']);
        self.stderr.push_back(line.to_owned());
        if self.stderr.len() > STDERR_LINES {
            self.stderr.pop_front();
        }
    }
}

/// A random UUID.
fn unique_name() -> String {
    let mut bytes = [0; 16];
    // It only has to differ from the last one. Without randomness none can be
    // made, and then there is no TLS either.
    let _ = aws_lc_rs::rand::fill(&mut bytes);
    let random = u128::from_be_bytes(bytes);
    let version_4 = random & !(0xF << 76) & !(0x3 << 62) | (0x4 << 76) | (0x2 << 62);
    let hex = format!("{version_4:032x}");
    [
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..],
    ]
    .join("-")
}

/// A `session/update`, when a message is one.
struct Update<'a> {
    kind: String,
    members: Object<'a>,
}

impl Bridge {
    pub(super) fn start_agent(&mut self) {
        self.stop_relaying();
        self.talk = Talk::default();
        self.process = Some(Process::new());
        self.actions.push(Action::Start);
    }

    pub(super) fn restart_agent(&mut self, reason: &str) {
        self.say(format!("[acp-gateway] Restarting the agent: {reason}"));
        self.actions.push(Action::Kill);
        self.start_agent();
    }

    pub(super) fn agent_stderr(&mut self, bytes: &[u8]) {
        self.watch_stderr(bytes);
        if let Some(process) = &mut self.process {
            process.note_stderr(bytes);
        }
    }

    pub(super) fn agent_exited(&mut self, code: Option<i32>, signal: Option<&str>) {
        let Some(mut process) = self.process.take() else {
            return;
        };
        if !process.partial.is_empty() {
            process.end_line();
        }
        self.stop_watching();
        self.stop_relaying();
        self.say(format!(
            "[acp-gateway] The agent exited (code={}, signal={}).",
            code.map_or_else(|| "null".into(), |code| code.to_string()),
            signal.unwrap_or("null")
        ));
        let tail = stderr_tail(process.stderr.iter().map(String::as_str));
        self.control("stderr", json!({ "lines": tail }));
        self.control("exit", json!({ "code": code, "signal": signal }));
        self.disconnect();
        if self.link.sign_in {
            // It did not wait for AgentRQ to hang up.
            return self.sign_in();
        }

        let now = self.now.steady;
        self.exits
            .retain(|&at| now.saturating_duration_since(at) < EXITS_WITHIN);
        self.exits.push(now);
        if self.exits.len() >= EXITS {
            let said = Vec::from(process.stderr).join("\n");
            let said = match said.trim() {
                "" => String::new(),
                said => format!(" Its last output:\n{said}"),
            };
            self.say(format!(
                "[acp-gateway] The agent exited {EXITS} times within 5 minutes; giving up.{said}"
            ));
            return self.stop(1);
        }
        let delay = respawn_delay(self.exits.len());
        self.say(format!(
            "[acp-gateway] Starting it again in {} s.",
            delay.as_secs()
        ));
        self.respawn = Some(now + delay);
    }

    pub(super) fn drop_line(&mut self, what: &str, report: bool) {
        self.say(format!("[acp-gateway] Dropped {what} from the agent."));
        if report {
            let line = format!("acp-gateway dropped {what} from the agent");
            self.control("stderr", json!({ "lines": [line] }));
        }
    }

    pub(super) fn agent_line(&mut self, raw: &Utf8Bytes) {
        if is_control(raw) {
            return self.drop_line("a line that looks like a bridge control frame", false);
        }
        let Some(message) = Message::read(raw) else {
            return self.send_on(raw.clone());
        };
        let method = message.method.as_deref();
        if let Some(method) = method.filter(|method| method.starts_with("agentrq/")) {
            let what = format!("a line that claims to be the gateway's own ({method})");
            return self.drop_line(&what, false);
        }
        let Some(method) = method else {
            if let Some(line) = self.answered(&message, raw) {
                self.send_on(line);
            }
            return;
        };

        let params = message.params().unwrap_or_default();
        let session = params.text("sessionId");
        let about = params.get("requestId").and_then(Id::read);
        let line = self.named_for_server(raw, method, session.as_deref(), about.as_ref());
        let members = params
            .object("update")
            .filter(|_| method == "session/update");
        let update = members.map(|members| Update {
            kind: members.text("sessionUpdate").unwrap_or_default(),
            members,
        });
        if let Some(update) = &update {
            self.note_update(update, session.as_deref().unwrap_or_default(), raw);
        }
        if method == CANCEL_REQUEST {
            if let Some(withdrawn) = &about {
                self.talk.take_asked(withdrawn);
                // AgentRQ was not told of the request, and now will not be.
                let turn = self.talk.turn.as_ref();
                if turn.is_some_and(|turn| turn.withholds(withdrawn)) {
                    return;
                }
            }
            return self.send_on(line);
        }
        if let Some(id) = &message.id {
            self.talk.asked.push((id.clone(), method.to_owned()));
            self.note_request(method, &params);
            if method == "session/request_permission" {
                self.note_asked_command(&params, session.as_deref());
            }
        }
        let turn = self
            .talk
            .turn
            .as_mut()
            .filter(|turn| turn.has(session.as_deref(), about.as_ref(), message.id.is_some()));
        if let Some(turn) = turn {
            let kind = update.as_ref().map_or("", |update| update.kind.as_str());
            if SESSION_UPDATES.contains(&kind) {
                if let Some(offer) = &mut turn.offer {
                    offer.held.push(raw.clone());
                }
            } else if !LATEST_UPDATES.contains(&kind) {
                let journal = match &mut turn.offer {
                    _ if turn.answer.is_none() => Some(&mut turn.journal),
                    offer => offer.as_mut().map(|offer| &mut offer.after),
                };
                if let Some(journal) = journal {
                    journal.push(raw.clone(), message.id.clone());
                }
            }
            if turn.offer.is_some() {
                return;
            }
        }
        self.send_on(line);
    }

    /// Codex may show a command as a search, and name the command itself only
    /// as it asks for permission to run it.
    fn note_asked_command(&mut self, params: &Object<'_>, session: Option<&str>) {
        let Some(mut call) = params.object("toolCall") else {
            return;
        };
        if let Some(turn) = self
            .talk
            .turn
            .as_mut()
            .filter(|turn| turn.answer.is_none() && session == Some(turn.session.as_str()))
        {
            call.set("sessionUpdate", &"tool_call");
            call.set("status", &"in_progress");
            turn.commands.note(&call);
        }
    }

    /// Keeps what an update says of its session, its tool calls and its commands.
    fn note_update(&mut self, update: &Update<'_>, session: &str, raw: &Utf8Bytes) {
        let Update { kind, members } = update;
        let value = |name: &str| members.get(name).and_then(json::read::<Value>);
        let state = self.talk.sessions.open.get_mut(session);
        match (kind.as_str(), state) {
            (kind, _) if LATEST_UPDATES.contains(&kind) => {
                let latest = &mut self.talk.sessions.latest;
                let latest = latest.entry(session.to_owned()).or_default();
                match latest.iter_mut().find(|(known, _)| known == kind) {
                    Some((_, line)) => *line = raw.clone(),
                    None => latest.push((kind.to_owned(), raw.clone())),
                }
            }
            ("current_mode_update", Some(state)) => {
                state.set_mode(value("currentModeId").unwrap_or_default());
            }
            ("config_option_update", Some(state)) => state.options = value("configOptions"),
            ("tool_call" | "tool_call_update", _) => self.talk.watch.note_title(members),
            _ => {}
        }
        let turn = self.talk.turn.as_mut();
        if let Some(turn) = turn.filter(|turn| turn.answer.is_none() && turn.session == session) {
            turn.commands.note(members);
        }
    }

    /// The agent answered a request: what AgentRQ is told, if anything.
    fn answered(&mut self, answer: &Message<'_>, raw: &Utf8Bytes) -> Option<Utf8Bytes> {
        let Some(id) = &answer.id else {
            return Some(raw.clone());
        };
        let error = answer.error();
        self.note_session_answer(id, answer.result(), error.is_some());
        self.watched_answered(id, error.as_ref());
        if let Some(task) = self.talk.prompts.remove(id) {
            let result = answer.result().and_then(Object::parse);
            let reason = result.and_then(|result| result.text("stopReason"));
            let failed = || Some(format!("error ({})", error_text(error.as_ref()?)));
            if let Some(reason) = reason.or_else(failed) {
                self.say(describe_finish(task.as_deref(), &reason));
            }
        }
        if let Some(session) = self.talk.closing.remove(id) {
            self.talk.names.forget(&session);
        }
        if self.talk.initializing.as_ref() == Some(id) {
            self.talk.initializing = None;
            if let Some(result) = answer.result() {
                self.note_agent(result);
            }
            if let Some(waiting) = self.talk.waiting_initialize.take() {
                return Some(changed(raw, |message| message.with_id(&waiting)));
            }
        }
        if let Some(turn) = self.talk.turn.as_mut().filter(|turn| turn.prompt == *id) {
            let session = turn.session.clone();
            let commands = std::mem::take(&mut turn.commands);
            if self.talk.name.as_deref() == Some(CODEX_ACP) {
                // Ahead of the answer, which ends the turn: what comes after
                // that is in no reply.
                if let Some(left) = commands.left_note(answer.result()) {
                    let update = json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": left } });
                    let note = json!({ "jsonrpc": "2.0", "method": "session/update", "params": { "sessionId": session, "update": update } });
                    self.agent_line(&note.to_string().into());
                }
            }
            let turn = self.talk.turn.as_mut()?;
            turn.answer = Some(raw.clone());
            if turn.offer.is_some() {
                return None;
            }
        }
        if self.talk.epoch == 0 {
            return Some(raw.clone());
        }
        let Some(original) = self.talk.ids.remove(id) else {
            self.debug(format!(
                "[native] Dropped the agent's answer to an earlier connection's request {id}"
            ));
            return None;
        };
        Some(changed(raw, |message| message.with_id(&original)))
    }

    /// Keeps what the agent says of itself as it is initialized.
    fn note_agent(&mut self, result: &str) {
        self.talk.initialized = Some(result.into());
        let described = Object::parse(result).unwrap_or_default();
        let can = described.object("agentCapabilities").unwrap_or_default();
        let mcp = can.get("mcpCapabilities").and_then(json::read::<Value>);
        self.talk.mcp = mcp.unwrap_or_default();
        let info = described.object("agentInfo").unwrap_or_default();
        let text = |name: &str| info.text(name).filter(|text| !text.is_empty());
        self.talk.name = text("name");
        let label = text("title").or_else(|| text("name"));
        let label = label.unwrap_or_else(|| self.settings.agent.clone());
        let version = text("version").map_or_else(String::new, |version| format!(" v{version}"));
        self.say(format!("[acp-gateway] Agent ready: {label}{version}"));
    }

    /// Keeps what the answer to a request says of a session.
    fn note_session_answer(&mut self, id: &Id, result: Option<&str>, failed: bool) {
        let sessions = &mut self.talk.sessions;
        let Some(request) = sessions.requests.remove(id).filter(|_| !failed) else {
            return;
        };
        let result = result.and_then(Object::parse).unwrap_or_default();
        let value = |name: &str| result.get(name).and_then(json::read::<Value>);
        if opens_session(&request.method) {
            if let Some(session) = result.text("sessionId").or(request.session) {
                let state = SessionState {
                    modes: value("modes"),
                    options: value("configOptions"),
                };
                sessions.open.insert(session, state);
            }
            return;
        }
        let session = request.session.unwrap_or_default();
        let Some(state) = sessions.open.get_mut(&session) else {
            return;
        };
        if request.method == "session/set_mode" {
            state.set_mode(json!(request.mode));
        } else if let Some(options) = value("configOptions") {
            state.options = Some(options);
        }
    }

    /// A line of the agent's as AgentRQ knows its session and the request it is about.
    pub(super) fn for_server(&self, line: &Utf8Bytes) -> Utf8Bytes {
        let Some(message) = Message::read(line) else {
            return line.clone();
        };
        let params = message.params().unwrap_or_default();
        let about = params.get("requestId").and_then(Id::read);
        let method = message.method.as_deref().unwrap_or_default();
        self.named_for_server(
            line,
            method,
            params.text("sessionId").as_deref(),
            about.as_ref(),
        )
    }

    fn named_for_server(
        &self,
        line: &Utf8Bytes,
        method: &str,
        session: Option<&str>,
        about: Option<&Id>,
    ) -> Utf8Bytes {
        let mut line = line.clone();
        if let Some(name) = session.and_then(|session| self.talk.names.to_server.get(session)) {
            line = changed(&line, |message| message.with_param("sessionId", name));
        }
        // What the agent cancels is a request of its own, never one of AgentRQ's.
        let about = about.filter(|_| self.talk.epoch > 0 && method != CANCEL_REQUEST);
        if let Some(original) = about.and_then(|about| self.talk.ids.get(about)) {
            line = changed(&line, |message| message.with_param("requestId", original));
        }
        line
    }
}
