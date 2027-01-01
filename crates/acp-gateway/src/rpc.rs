//! The little the bridge reads of ACP messages, and the few it changes.

use std::fmt;
use std::hash::{Hash, Hasher};

use serde::{Serialize, Serializer};
use serde_json::value::{RawValue, to_raw_value};
use serde_json::{Value, json};

use crate::json::{self, Object};

/// Names the turn a prompt starts, in the prompt's `_meta`. The agent never sees it.
pub const TURN_META: &str = "agentrq.com/turn";
/// Tells AgentRQ that what follows is live, no longer the replay of a turn it took over.
pub const CAUGHT_UP: &str = r#"{"jsonrpc":"2.0","method":"agentrq/caughtUp"}"#;

/// The requests that open a session and carry the directory it runs in.
const SESSION_OPENERS: [&str; 4] = [
    "session/new",
    "session/load",
    "session/resume",
    "session/fork",
];

/// Whether `method` opens a session.
pub fn opens_session(method: &str) -> bool {
    SESSION_OPENERS.contains(&method)
}

/// The id of a request. Numbers are the same however they are written: an agent
/// may answer `1` with `1.0`.
#[derive(Clone, Debug)]
pub enum Id {
    /// A number, as it was written.
    Number(String),
    /// A string.
    Text(String),
}

impl Id {
    /// An id from its JSON; nothing when it is neither a number nor a string.
    pub fn read(text: &str) -> Option<Self> {
        match text.as_bytes().first()? {
            b'"' => json::read(text).map(Self::Text),
            b'-' | b'0'..=b'9' => Some(Self::Number(text.to_owned())),
            _ => None,
        }
    }
}

/// What two ids have in common that are the same.
#[derive(PartialEq, Eq, Hash)]
enum Key<'a> {
    Whole(i128),
    Number(&'a str),
    Text(&'a str),
}

impl Id {
    fn key(&self) -> Key<'_> {
        let number = match self {
            Self::Text(text) => return Key::Text(text),
            Self::Number(number) => number,
        };
        let whole = number.parse().ok().or_else(|| {
            let value: f64 = number.parse().ok()?;
            (value.fract() == 0.0).then(|| format!("{value:.0}").parse().ok())?
        });
        whole.map_or(Key::Number(number), Key::Whole)
    }
}

impl PartialEq for Id {
    fn eq(&self, other: &Self) -> bool {
        self.key() == other.key()
    }
}

impl Eq for Id {}

impl Hash for Id {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.key().hash(state);
    }
}

impl fmt::Display for Id {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (Self::Number(id) | Self::Text(id)) = self;
        f.write_str(id)
    }
}

impl Serialize for Id {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Text(text) => serializer.serialize_str(text),
            Self::Number(number) => {
                let number: &RawValue =
                    serde_json::from_str(number).map_err(serde::ser::Error::custom)?;
                number.serialize(serializer)
            }
        }
    }
}

/// A JSON-RPC message, of which only the envelope has been read.
#[derive(Clone, Debug)]
pub struct Message<'a> {
    envelope: Object<'a>,
    /// Its id, when it has one.
    pub id: Option<Id>,
    /// What it asks for or tells of; a response has none.
    pub method: Option<String>,
}

impl<'a> Message<'a> {
    /// Reads a message, or nothing when `frame` is no JSON object.
    pub fn read(frame: &'a str) -> Option<Self> {
        let envelope = Object::parse(frame)?;
        let id = envelope.get("id").and_then(Id::read);
        let method = envelope.text("method");
        Some(Self {
            envelope,
            id,
            method,
        })
    }

    /// Whether it answers a request.
    pub fn is_response(&self) -> bool {
        self.method.is_none() && self.id.is_some()
    }

    /// Its params, when they are an object.
    pub fn params(&self) -> Option<Object<'_>> {
        self.envelope.object("params")
    }

    /// Its result, as it was written.
    pub fn result(&self) -> Option<&str> {
        self.envelope.get("result")
    }

    /// Its error, when that is an object.
    pub fn error(&self) -> Option<Object<'_>> {
        self.envelope.object("error")
    }

    /// The message with another id.
    pub fn with_id(mut self, id: &Id) -> String {
        self.envelope.set("id", id);
        self.envelope.to_string()
    }

    /// The message with one of its params changed.
    pub fn with_param(self, name: &str, value: &impl Serialize) -> String {
        let mut params = self.params().unwrap_or_default();
        params.set(name, value);
        self.with_params(&params)
    }

    fn with_params(&self, params: &Object<'_>) -> String {
        let mut envelope = self.envelope.clone();
        envelope.set("params", params);
        envelope.to_string()
    }
}

/// Fills in a request that opens a session with what only this process knows;
/// nothing when the message is not one.
///
/// The working directory is this process's own, as the agent runs here. The MCP
/// servers are the ones of `.mcp.json`, ahead of AgentRQ's. One of AgentRQ's
/// with the name of one of them is left out, so that the agent is not handed a
/// workspace twice; the others go through `adapt`, which may leave one out.
/// What it does not change stays as it was written.
pub fn prepare_session(
    message: &Message<'_>,
    cwd: &str,
    servers: &[Value],
    adapt: impl Fn(Value) -> Option<Value>,
) -> Option<String> {
    message
        .method
        .as_deref()
        .filter(|method| opens_session(method))?;
    let mut params = message.params()?;
    params.set("cwd", &cwd);
    let given = params.get("mcpServers").unwrap_or("[]").to_owned();
    let given: Vec<&RawValue> = serde_json::from_str(&given).unwrap_or_default();
    let mut theirs = Vec::new();
    let mut changed = !servers.is_empty();
    for written in given {
        // One that cannot be read is for the agent to judge.
        let Some(server) = json::read::<Value>(written.get()) else {
            theirs.push(written.to_owned());
            continue;
        };
        let name = server.get("name");
        let adapted = if servers.iter().any(|own| own.get("name") == name) {
            None
        } else {
            adapt(server.clone())
        };
        if adapted.as_ref() == Some(&server) {
            theirs.push(written.to_owned());
            continue;
        }
        changed = true;
        theirs.extend(adapted.and_then(|server| to_raw_value(&server).ok()));
    }
    if changed {
        let ours = servers.iter().filter_map(|own| to_raw_value(own).ok());
        params.set("mcpServers", &ours.chain(theirs).collect::<Vec<_>>());
    }
    Some(message.with_params(&params))
}

/// What answers an agent's request that AgentRQ will now never answer.
pub fn abandoned_answer(id: &Id, method: &str) -> String {
    let (member, value) = match method {
        "session/request_permission" => {
            ("result", json!({ "outcome": { "outcome": "cancelled" } }))
        }
        "elicitation/create" => ("result", json!({ "action": "cancel" })),
        _ => (
            "error",
            json!({ "code": -32603, "message": "AgentRQ reconnected before answering" }),
        ),
    };
    let mut answer = Object::default();
    answer.set("jsonrpc", &"2.0");
    answer.set("id", id);
    answer.set(member, &value);
    answer.to_string()
}

/// A turn AgentRQ has a name for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NamedTurn {
    /// The task it works on.
    pub task: String,
    /// The turn's own name.
    pub turn: String,
}

/// The prompt without AgentRQ's note of the turn it starts, and the turn when
/// the note names one. Nothing when there is no note.
pub fn take_turn_meta(message: &Message<'_>) -> Option<(String, Option<NamedTurn>)> {
    let mut params = message.params()?;
    let meta_text = params.get("_meta")?.to_owned();
    let mut meta = Object::parse(&meta_text)?;
    meta.get(TURN_META)?;
    let named = meta.object(TURN_META).and_then(|note| {
        Some(NamedTurn {
            task: note.text("taskId")?,
            turn: note.text("turn")?,
        })
    });
    meta.remove(TURN_META);
    if meta.is_empty() {
        params.remove("_meta");
    } else {
        params.set("_meta", &meta);
    }
    Some((message.with_params(&params), named))
}

/// A `session/prompt`'s text, as far as the terminal is told of it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ask {
    /// The AgentRQ task the prompt is for, which its first line names.
    pub task: Option<String>,
    /// What it asks for, without that header.
    pub text: String,
}

impl Ask {
    /// Reads the prompt among a `session/prompt`'s params.
    pub fn read(params: &Object<'_>) -> Self {
        let prompt = params.get("prompt").unwrap_or("[]");
        let prompt: Vec<&RawValue> = serde_json::from_str(prompt).unwrap_or_default();
        let text = |block: &&RawValue| Object::parse(block.get())?.text("text");
        // Only a header at the very start names a task, so a text that merely
        // mentions one is never taken for its message.
        let first = prompt.first().and_then(text).unwrap_or_default();
        let task = task_header(&first).map(|(task, _)| task.to_owned());
        let all = prompt
            .iter()
            .filter_map(text)
            .collect::<Vec<_>>()
            .join("\n");
        let all = all.trim();
        let rest = task_header(all).map_or("", |(_, rest)| rest.trim());
        Self {
            task,
            text: if rest.is_empty() { all } else { rest }.to_owned(),
        }
    }
}

/// The header AgentRQ starts every task message with, as the task it names and
/// what follows: `[Task <id>]`, `[Reply to task <id>]`, `[Response to task
/// <id>]` or `[Task reassigned to agent] <id>`.
fn task_header(text: &str) -> Option<(&str, &str)> {
    let text = text.trim_start();
    let id = |text: &'_ str| {
        text.find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
            .unwrap_or(text.len())
    };
    if let Some(rest) = after(text, "[Task reassigned to agent]").and_then(after_spaces) {
        let (task, rest) = rest.split_at(id(rest));
        return (!task.is_empty()).then_some((task, rest));
    }
    ["[Task", "[Reply to task", "[Response to task"]
        .iter()
        .find_map(|opening| {
            let rest = after(text, opening).and_then(after_spaces)?;
            let (task, rest) = rest.split_at(id(rest));
            let rest = rest.strip_prefix(']')?;
            (!task.is_empty()).then_some((task, rest))
        })
}

/// What follows `prefix`, whatever the case of its letters.
fn after<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let (start, rest) = text.split_at_checked(prefix.len())?;
    start.eq_ignore_ascii_case(prefix).then_some(rest)
}

/// What follows at least one space.
fn after_spaces(text: &str) -> Option<&str> {
    let rest = text.trim_start();
    (rest.len() < text.len()).then_some(rest)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Value {
        serde_json::from_str(text).unwrap()
    }

    fn message(text: &str) -> Message<'_> {
        Message::read(text).unwrap()
    }

    #[test]
    fn a_number_is_the_same_id_however_it_is_written() {
        let number = |text: &str| Id::read(text).unwrap();
        for same in ["1.0", "1e0", "10e-1"] {
            assert_eq!(number("1"), number(same));
            assert!(std::collections::HashSet::from([number("1")]).contains(&number(same)));
        }
        for other in ["2", "1.5", "\"1\"", "1e400"] {
            assert_ne!(number("1"), number(other));
        }
        assert_ne!(number("9007199254740993"), number("9007199254740992"));
        assert_eq!(number("1.5"), number("1.5"));
    }

    #[test]
    fn odd_numbers_lose_no_server_and_stay_as_written() {
        let odd = r#"{"name":"a","n":1e400}"#;
        let long = r#"{"name":"b", "n":12345678901234567890123}"#;
        let frame =
            format!(r#"{{"method":"session/new","params":{{"mcpServers":[{odd},{long}]}}}}"#);
        let ours = [json!({ "name": "ours" })];
        let prepared = prepare_session(&message(&frame), "/mine", &ours, Some).unwrap();
        let expected = format!(r#""mcpServers":[{{"name":"ours"}},{odd},{long}]"#);
        assert!(prepared.contains(&expected), "{prepared}");
        let params = Object::parse(r#"{"prompt":[{"text":"[Task t] hi","n":1e400}]}"#).unwrap();
        assert_eq!(Ask::read(&params).task.as_deref(), Some("t"));
    }

    #[test]
    fn a_server_too_deep_to_read_goes_on_as_it_came() {
        let deep = format!("{}{}", "[".repeat(500), "]".repeat(500));
        let frame = format!(r#"{{"method":"session/new","params":{{"mcpServers":[{deep}]}}}}"#);
        let prepared = prepare_session(&message(&frame), "/mine", &[], Some).unwrap();
        assert!(prepared.contains(&deep));
    }

    #[test]
    fn half_an_emoji_loses_no_server_and_no_prompt() {
        let opens = message(
            r#"{"method":"session/new","params":{"mcpServers":[{"name":"a\ud83d"},{"name":"b"}]}}"#,
        );
        let ours = [json!({ "name": "ours" })];
        let prepared = prepare_session(&opens, "/mine", &ours, Some).unwrap();
        let expected = r#""mcpServers":[{"name":"ours"},{"name":"a\ud83d"},{"name":"b"}]"#;
        assert!(prepared.contains(expected), "{prepared}");
        let params = Object::parse(r#"{"prompt":[{"text":"[Task t] hi \ud83d"}]}"#).unwrap();
        assert_eq!(Ask::read(&params).task.as_deref(), Some("t"));
    }

    #[test]
    fn the_envelope_tells_requests_from_answers() {
        let request =
            message(r#"{"jsonrpc":"2.0","id":1,"method":"session/new","params":{"cwd":"/"}}"#);
        assert_eq!(
            (request.id.clone(), request.method.as_deref()),
            (Some(Id::Number("1".into())), Some("session/new"))
        );
        assert_eq!(request.params().unwrap().text("cwd").as_deref(), Some("/"));
        assert!(!request.is_response());

        let told = message(r#"{"method":"session/update","params":[1]}"#);
        assert!(told.params().is_none() && !told.is_response());

        let answer = message(r#"{"id":"a","result":{"x":1}}"#);
        assert_eq!(
            (answer.id.clone(), answer.result()),
            (Some(Id::Text("a".into())), Some(r#"{"x":1}"#))
        );
        assert!(answer.is_response() && answer.error().is_none());

        let failed = message(r#"{"id":"b","error":{"code":-32000,"message":"boom"}}"#);
        assert_eq!(
            failed.error().unwrap().text("message").as_deref(),
            Some("boom")
        );
        assert!(message(r#"{"id":"c","error":[1]}"#).error().is_none());
        for no_id in [r#"{"id":{},"error":{}}"#, r#"{"id":null,"result":1}"#] {
            assert!(!message(no_id).is_response());
        }
        for other in ["not json", "[1]", "null"] {
            assert!(Message::read(other).is_none());
        }
    }

    #[test]
    fn an_id_is_written_as_it_was_read() {
        for id in ["1", "-5", "12345678901234567890123", r#""a\"b""#] {
            let read = Id::read(id).unwrap();
            assert_eq!(
                message(r#"{"id":0,"x":1}"#).with_id(&read),
                format!(r#"{{"id":{id},"x":1}}"#)
            );
        }
        assert_eq!(Id::read("7").unwrap().to_string(), "7");
        assert_eq!(Id::read(r#""7""#).unwrap().to_string(), "7");
        assert_ne!(Id::read("7"), Id::read(r#""7""#));
        assert_eq!(Id::read(""), None);
        assert!(serde_json::to_string(&Id::Number("no number".into())).is_err());
    }

    #[test]
    fn one_param_changes_and_nothing_else() {
        let frame = r#"{"id":1,"params":{"sessionId":"a","big":1e400},"z":1.0}"#;
        assert_eq!(
            message(frame).with_param("sessionId", &"b"),
            frame.replace(r#""a""#, r#""b""#)
        );
        assert_eq!(
            message("{}").with_param("requestId", &Id::Number("3".into())),
            r#"{"params":{"requestId":3}}"#
        );
    }

    fn prepared(frame: &str, servers: &[Value]) -> Option<Value> {
        prepare_session(&message(frame), "/mine", servers, Some)
            .map(|text| parse(&text)["params"].clone())
    }

    #[test]
    fn a_session_opens_in_this_directory() {
        for method in SESSION_OPENERS {
            let frame =
                json!({ "id": 1, "method": method, "params": { "cwd": "/srv", "mcpServers": [] } })
                    .to_string();
            assert_eq!(
                prepared(&frame, &[]),
                Some(json!({ "cwd": "/mine", "mcpServers": [] }))
            );
        }
        let frame = r#"{"method":"session/new","params":{"mcpServers":"odd"}}"#;
        assert_eq!(
            prepared(frame, &[]),
            Some(json!({ "mcpServers": "odd", "cwd": "/mine" }))
        );
        for other in [
            r#"{"method":"session/prompt","params":{"cwd":"/srv"}}"#,
            r#"{"method":"session/new"}"#,
            r#"{"id":1,"result":{"cwd":"/srv"}}"#,
        ] {
            assert_eq!(prepared(other, &[json!({ "name": "a" })]), None);
        }
    }

    #[test]
    fn a_session_gets_our_servers_ahead_of_theirs() {
        let ours = [
            json!({ "name": "workspace", "url": "ours" }),
            json!({ "name": "files" }),
        ];
        let frame = r#"{"method":"session/new","params":{"mcpServers":[{"name":"workspace","url":"theirs"},{"name":"extra"}]}}"#;
        let servers = prepared(frame, &ours).unwrap()["mcpServers"].clone();
        assert_eq!(servers, json!([ours[0], ours[1], { "name": "extra" }]));
        let bare = r#"{"method":"session/new","params":{}}"#;
        assert_eq!(
            prepared(bare, &ours[1..]),
            Some(json!({ "cwd": "/mine", "mcpServers": [{ "name": "files" }] }))
        );

        let adapted = prepare_session(&message(frame), "/", &[], |server| {
            (server["name"] != "extra").then(|| json!({ "was": server["name"] }))
        })
        .unwrap();
        assert_eq!(
            parse(&adapted)["params"]["mcpServers"],
            json!([{ "was": "workspace" }])
        );
    }

    #[test]
    fn an_abandoned_request_is_cancelled_or_fails() {
        let answer = |method| parse(&abandoned_answer(&Id::Number("4".into()), method));
        let cancelled = json!({ "jsonrpc": "2.0", "id": 4, "result": { "outcome": { "outcome": "cancelled" } } });
        assert_eq!(answer("session/request_permission"), cancelled);
        assert_eq!(
            answer("elicitation/create")["result"],
            json!({ "action": "cancel" })
        );
        assert_eq!(answer("fs/read_text_file")["error"]["code"], -32603);
    }

    #[test]
    fn the_note_of_a_turn_is_taken_out_and_read() {
        let taken = |params: Value| {
            take_turn_meta(&message(&json!({ "params": params }).to_string()))
                .map(|(text, turn)| (parse(&text)["params"].clone(), turn))
        };
        for none in [
            json!({ "prompt": TURN_META }),
            json!({ "_meta": { "a": 1 } }),
            json!({ "_meta": 1 }),
            json!([]),
        ] {
            assert_eq!(taken(none), None);
        }
        assert_eq!(
            taken(json!({ "_meta": { TURN_META: "x" } })),
            Some((json!({}), None))
        );
        assert_eq!(
            taken(json!({ "_meta": { TURN_META: { "taskId": "T" } } })),
            Some((json!({}), None))
        );
        let turn = NamedTurn {
            task: "T".into(),
            turn: "1.0".into(),
        };
        assert_eq!(
            taken(json!({ "_meta": { "a": 1, TURN_META: { "taskId": "T", "turn": "1.0" } } })),
            Some((json!({ "_meta": { "a": 1 } }), Some(turn)))
        );
    }

    fn ask(prompt: &Value) -> (Option<String>, String) {
        let params = json!({ "prompt": prompt }).to_string();
        let Ask { task, text } = Ask::read(&Object::parse(&params).unwrap());
        (task, text)
    }

    #[test]
    fn a_prompt_names_its_task_at_the_very_start() {
        for (text, task, rest) in [
            (
                "[Task 0kU6mhKzQ6j]\nRemove legacy",
                Some("0kU6mhKzQ6j"),
                "Remove legacy",
            ),
            ("  [reply to TASK abc] hi", Some("abc"), "hi"),
            (
                "[Response to task x-1] action=text",
                Some("x-1"),
                "action=text",
            ),
            ("[Task reassigned to agent] 0kAbc go", Some("0kAbc"), "go"),
            (
                "[Task reassigned to agent] 0kAbc",
                Some("0kAbc"),
                "[Task reassigned to agent] 0kAbc",
            ),
            ("[Task abc]", Some("abc"), "[Task abc]"),
            ("see [Task abc]", None, "see [Task abc]"),
            ("[Task a b]", None, "[Task a b]"),
            ("[Task ]", None, "[Task ]"),
            ("[Taskabc]", None, "[Taskabc]"),
            (
                "[Task reassigned to agent] !",
                None,
                "[Task reassigned to agent] !",
            ),
            ("é", None, "é"),
        ] {
            assert_eq!(
                ask(&json!([{ "type": "text", "text": text }])),
                (task.map(str::to_owned), rest.to_owned()),
                "{text}"
            );
        }
    }

    #[test]
    fn a_prompt_is_all_of_its_text() {
        let blocks = json!([{ "type": "text", "text": "Hello" }, { "type": "image" }, { "type": "text", "text": "World" }, null]);
        assert_eq!(ask(&blocks), (None, "Hello\nWorld".into()));
        for none in [
            json!("no list"),
            json!([]),
            json!([null]),
            json!([{ "type": "image" }]),
        ] {
            assert_eq!(ask(&none), (None, String::new()));
        }
        assert_eq!(Ask::read(&Object::default()), Ask::default());
    }
}
