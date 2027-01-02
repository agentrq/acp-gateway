//! An agent the gateway talks to itself, for the commands that ask it
//! something and exit. No task runs here, so there is nothing to approve and no
//! file to read: all the agent can ask for is a sign-in.

use std::collections::HashMap;
use std::io::Write as _;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use agent_client_protocol as sdk;
use sdk::{Builder, Client, ConnectionTo, Lines, Responder, UntypedMessage};
use serde_json::{Value, json};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::bridge::Event;
use crate::launch::Launch;
use crate::process::{PARTING, Process};
use crate::{auth, json, log, prompt};

/// How much of an agent's stderr is kept to explain a failure, in bytes.
const TAIL: usize = 8 * 1024;
/// What an agent asks for a sign-in with. Agents use it for other refusals too.
const AUTH_REQUIRED: i64 = -32000;
/// How long an agent that will write no more may take to exit, which says more.
const SILENCE: Duration = Duration::from_secs(1);

/// Why an agent did not do what it was asked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failure {
    /// It said no.
    Refused {
        /// The error's code.
        code: i64,
        /// The error's message.
        message: String,
        /// What agents put their explanation in.
        data: Value,
    },
    /// It is gone.
    Closed,
}

impl Failure {
    /// Whether the agent wants a sign-in first. The code alone does not say so.
    pub fn wants_sign_in(&self) -> bool {
        matches!(self, Self::Refused { code: AUTH_REQUIRED, message, .. }
            if message.to_lowercase().contains("auth"))
    }
}

impl From<sdk::Error> for Failure {
    fn from(error: sdk::Error) -> Self {
        if sdk::is_connection_terminated(&error) || sdk::is_incoming_transport_closed(&error) {
            return Self::Closed;
        }
        Self::Refused {
            code: i32::from(error.code).into(),
            message: error.message,
            data: error.data.unwrap_or_default(),
        }
    }
}

/// Everything the failure says: its message, and the explanation beside it.
impl std::fmt::Display for Failure {
    fn fmt(&self, to: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self::Refused { message, data, .. } = self else {
            return to.write_str("ACP connection closed");
        };
        let detail = match (data, data.get("details")) {
            (Value::Null, _) => "",
            (Value::String(text), _) | (_, Some(Value::String(text))) => text,
            _ => &data.to_string(),
        };
        match (&**message, detail) {
            (message, detail) if message.contains(detail) => to.write_str(message),
            ("", detail) => to.write_str(detail),
            (message, detail) => write!(to, "{message}: {detail}"),
        }
    }
}

impl From<Failure> for String {
    fn from(failure: Failure) -> Self {
        failure.to_string()
    }
}

/// What a terminal is there for.
#[derive(Clone, Copy, Debug)]
pub struct Terminal {
    /// Whether someone is at it.
    pub interactive: bool,
    /// Whether the agent may offer a sign-in that runs in one.
    pub offered: bool,
}

/// A connected agent. It goes when this is dropped.
pub struct Agent {
    /// What it said of itself when it was greeted.
    pub said: Value,
    connection: ConnectionTo<sdk::Agent>,
    ears: Arc<Ears>,
    talking: JoinHandle<()>,
    running: JoinHandle<()>,
    /// Ends the process once it is dropped.
    stay: oneshot::Sender<()>,
}

impl Agent {
    /// Starts an agent and greets it. `label` is what log lines call it.
    pub async fn start(
        launch: &Launch,
        label: &'static str,
        terminal: Terminal,
    ) -> Result<Self, String> {
        log::debug(|| {
            let command = launch.command.join(" ");
            format!("[acp] Spawning agent for {label}: {command}")
        });
        let process = Process::start(launch)
            .map_err(|error| format!("Agent process for {label} could not be started: {error}"))?;
        let ears = Arc::new(Ears::default());
        let (to_agent, outgoing) = unbounded_channel();
        let (to_us, mut incoming) = unbounded_channel();
        let (stay, leave) = oneshot::channel();
        let heard = Arc::clone(&ears);
        let running = tokio::spawn(run(process, label, outgoing, to_us, heard, leave));
        let sink = futures_util::sink::unfold(to_agent, |to_agent, line: String| async move {
            // An agent that is gone is told of by its exit.
            let _gone = to_agent.send(line);
            Ok::<_, std::io::Error>(to_agent)
        });
        let stream = futures_util::stream::poll_fn(move |context| incoming.poll_recv(context));
        let (ready, connected) = oneshot::channel();
        let talking = tokio::spawn(talk(
            Lines::new(sink, stream),
            Arc::new(SignIns::new(terminal.interactive)),
            ready,
        ));
        let connection = connected.await.map_err(|_| Failure::Closed)?;
        let mut agent = Self {
            said: Value::Null,
            connection,
            ears,
            talking,
            running,
            stay,
        };
        let greeting = json!({
            "protocolVersion": 1,
            "clientInfo": { "name": crate::name(), "version": crate::version() },
            "clientCapabilities": {
                "elicitation": { "url": {} },
                "auth": { "terminal": terminal.offered },
            },
        });
        match agent.ask("initialize", greeting).await {
            Ok(said) => agent.said = said,
            Err(failure) => {
                agent.ears.explain();
                agent.end().await;
                return Err(failure.into());
            }
        }
        log::debug(|| {
            let version = &agent.said["protocolVersion"];
            format!("[acp] Connected to agent for {label} (protocol v{version})")
        });
        let methods = auth::methods(&agent.said);
        if !methods.is_empty() {
            let listed = auth::describe(&methods);
            log::debug(|| format!("[auth] Agent offers these login methods:\n{listed}"));
        }
        Ok(agent)
    }

    /// Asks the agent something and waits for its answer.
    pub async fn ask(&self, method: &str, params: Value) -> Result<Value, Failure> {
        let request = UntypedMessage {
            method: method.to_owned(),
            params,
        };
        let sent = self.connection.send_request(request);
        let answer = sent.block_task().await.map_err(Failure::from);
        if answer == Err(Failure::Closed) {
            // Even one that exits as if all were well may have said why.
            self.ears.explain();
        }
        answer
    }

    /// Asks the agent for a session in `folder`.
    pub async fn session(&self, folder: &std::path::Path) -> Result<Value, Failure> {
        let params = json!({ "cwd": folder.to_string_lossy(), "mcpServers": [] });
        self.ask("session/new", params).await
    }

    /// Shows what the agent says on stderr until the result is dropped: a
    /// sign-in may be told of there and nowhere else. It is handed over too.
    pub fn listen(&self) -> Listening<'_> {
        let (say, said) = unbounded_channel();
        self.ears.lock().listener = Some(say);
        Listening {
            ears: &self.ears,
            said,
        }
    }

    /// Ends the agent, and waits a moment until it is gone.
    pub async fn end(self) {
        self.talking.abort();
        // A question still on the terminal has to be off it before the next one.
        let _aborted = self.talking.await;
        drop(self.stay);
        let _gone = tokio::time::timeout(PARTING, self.running).await;
    }
}

/// An agent's stderr while someone follows it.
pub struct Listening<'a> {
    ears: &'a Ears,
    /// What the agent says.
    pub said: UnboundedReceiver<Vec<u8>>,
}

impl Drop for Listening<'_> {
    fn drop(&mut self) {
        self.ears.lock().listener = None;
    }
}

/// Where an agent's stderr goes: to the terminal under `--verbose` or while
/// someone listens. Otherwise only its end is kept, to explain a failure.
#[derive(Default)]
struct Ears(Mutex<Heard>);

#[derive(Default)]
struct Heard {
    tail: Vec<u8>,
    listener: Option<UnboundedSender<Vec<u8>>>,
}

impl Ears {
    fn lock(&self) -> MutexGuard<'_, Heard> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn hear(&self, bytes: Vec<u8>) {
        let mut heard = self.lock();
        if heard.listener.is_some() || log::is_verbose() {
            let _gone = std::io::stderr().write_all(&bytes);
            if let Some(listener) = &heard.listener {
                let _gone = listener.send(bytes);
            }
            return;
        }
        heard.tail.extend(bytes);
        let over = heard.tail.len().saturating_sub(TAIL);
        heard.tail.drain(..over);
    }

    /// Shows what was kept, and forgets it, so that it is never shown twice.
    fn explain(&self) {
        let tail = std::mem::take(&mut self.lock().tail);
        let tail = String::from_utf8_lossy(&tail);
        if !tail.trim().is_empty() {
            log::say(&format!(
                "[acp] The agent's last output:\n{}",
                tail.trim_end()
            ));
        }
    }
}

/// Carries lines between the process and the connection until it ends, or
/// until it is no longer wanted.
async fn run(
    mut process: Process,
    label: &'static str,
    mut outgoing: UnboundedReceiver<String>,
    incoming: UnboundedSender<std::io::Result<String>>,
    ears: Arc<Ears>,
    mut leave: oneshot::Receiver<()>,
) {
    let mut silent = None;
    let end = loop {
        let over = silent.unwrap_or_else(Instant::now);
        tokio::select! {
            _dropped = &mut leave => break process.end(),
            () = tokio::time::sleep_until(over), if silent.is_some() => {
                log::say(&format!("[acp] Agent process for {label} closed its output."));
                ears.explain();
                break process.end();
            }
            Some(line) = outgoing.recv() => process.tell(line.into()),
            event = process.next(false) => match event {
                Event::Line(line) => match message(line) {
                    Ok(line) => {
                        let _gone = incoming.send(Ok(line));
                    }
                    Err(line) => log::debug(|| format!("[acp] Not a message: {line}")),
                },
                Event::Silent => silent = Some(Instant::now() + SILENCE),
                Event::Stderr(bytes) => ears.hear(bytes),
                Event::Exited(code, signal) => {
                    let ended = exit(label, code, signal.as_deref());
                    match ended {
                        Ok(routine) => log::debug(|| routine),
                        Err(failure) => {
                            log::say(&failure);
                            ears.explain();
                        }
                    }
                    return;
                }
                // It may have been the answer, which would be waited for in vain.
                _ => {
                    log::say("[acp] The agent wrote a message of over 16 MiB.");
                    break process.end();
                }
            }
        }
    };
    // Whoever waits for an answer need not wait for the process.
    drop(incoming);
    let _gone = end.await;
}

/// A line as the library can read it, which is stricter than JavaScript: or the
/// line as it was, when it is no message at all.
fn message(line: String) -> Result<String, String> {
    if !line.trim_start().starts_with('{') {
        return Err(line);
    }
    let Some(Value::Object(mut message)) = json::read(&line) else {
        return Err(line);
    };
    if !message.contains_key("method") {
        mend_answer(&mut message);
    }
    message.insert("jsonrpc".into(), "2.0".into());
    Ok(Value::Object(message).to_string())
}

/// Makes an answer one the library takes. It passes over any other in silence,
/// and whoever asked would wait for ever.
fn mend_answer(answer: &mut serde_json::Map<String, Value>) {
    let error = answer.remove("error").unwrap_or_default();
    if error.is_null() {
        answer.entry("result").or_insert(Value::Null);
        return;
    }
    answer.remove("result");
    let code = error["code"]
        .as_i64()
        .and_then(|code| i32::try_from(code).ok());
    let message = error["message"].as_str().map(str::to_owned);
    let mut mended = json!({
        "code": code.unwrap_or(-32603),
        "message": message.unwrap_or_else(|| text(&error)),
    });
    if let Some(data) = error.get("data") {
        mended["data"] = data.clone();
    }
    answer.insert("error".into(), mended);
}

/// How an agent ended: an error when that was not a clean exit, or one of the
/// signals that processes are ended with.
fn exit(label: &str, code: Option<i32>, signal: Option<&str>) -> Result<String, String> {
    let shown = code.map_or_else(|| "null".into(), |code| code.to_string());
    let line = format!(
        "[acp] Agent process for {label} exited (code={shown}, signal={})",
        signal.unwrap_or("null")
    );
    match (code, signal) {
        (Some(0), _) | (None, Some("SIGTERM" | "SIGKILL" | "SIGINT")) => Ok(line),
        _ => Err(line),
    }
}

/// Speaks ACP over `lines` until this is aborted, and hands the connection to
/// `ready`. The connection checks no version: an agent is shown as it is.
async fn talk(
    lines: impl sdk::ConnectTo<Client> + 'static,
    sign_ins: Arc<SignIns>,
    ready: oneshot::Sender<ConnectionTo<sdk::Agent>>,
) {
    let asked = Arc::clone(&sign_ins);
    let _ended = Builder::new(Client)
        .on_receive_request(
            async move |request: UntypedMessage, responder: Responder<Value>, connection| {
                answer(request, responder, &connection, &asked)
            },
            sdk::on_receive_request!(),
        )
        .on_receive_notification(
            async move |notice: UntypedMessage, _| {
                if notice.method == "elicitation/complete" {
                    sign_ins.complete(&notice.params);
                } else {
                    log::debug(|| {
                        let what = &notice.params["update"]["sessionUpdate"];
                        what.as_str().map_or_else(
                            || format!("[acp] {}", notice.method),
                            |what| format!("[acp] Session update: {what}"),
                        )
                    });
                }
                Ok(())
            },
            sdk::on_receive_notification!(),
        )
        .connect_with(lines, async move |connection| {
            let _gone = ready.send(connection);
            std::future::pending::<Result<(), sdk::Error>>().await
        })
        .await;
}

fn answer(
    request: UntypedMessage,
    responder: Responder<Value>,
    connection: &ConnectionTo<sdk::Agent>,
    sign_ins: &Arc<SignIns>,
) -> Result<(), sdk::Error> {
    match &*request.method {
        "session/request_permission" => {
            log::debug(|| {
                let title = text(&request.params["toolCall"]["title"]);
                format!("[acp] Refusing permission request outside a task: {title}")
            });
            responder.respond(json!({ "outcome": { "outcome": "cancelled" } }))
        }
        "elicitation/create" => {
            let sign_ins = Arc::clone(sign_ins);
            // Messages go on arriving meanwhile, one of them that it is over.
            connection.spawn(async move {
                let action = sign_ins.elicit(&request.params).await;
                responder.respond(json!({ "action": action }))
            })
        }
        _ => responder.respond_with_error(sdk::Error::method_not_found()),
    }
}

/// The sign-ins an agent sends someone to a web page for.
struct SignIns {
    interactive: bool,
    /// Those still waited for, and who to tell when the agent says they are done.
    open: Mutex<HashMap<String, oneshot::Sender<()>>>,
}

impl SignIns {
    fn new(interactive: bool) -> Self {
        Self {
            interactive,
            open: Mutex::default(),
        }
    }

    fn open(&self) -> MutexGuard<'_, HashMap<String, oneshot::Sender<()>>> {
        self.open.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Shows a request to open a page, and waits until that is done. The page is
    /// shown even with nobody to ask: it is the one thing a person needs. A
    /// form has nobody to fill it in.
    async fn elicit(&self, params: &Value) -> &'static str {
        let message = text(&params["message"]);
        if params["mode"] != "url" {
            log::say(&format!(
                "[acp] Cannot answer a \"{}\" elicitation here, cancelling: {message}",
                text(&params["mode"])
            ));
            return "cancel";
        }
        log::say(&format!(
            "\n[auth] {message}\n[auth] Open this URL to continue:\n\n    {}\n",
            text(&params["url"])
        ));
        if !self.interactive {
            return "cancel";
        }
        let (done, completed) = oneshot::channel();
        let id = text(&params["elicitationId"]);
        self.open().insert(id.clone(), done);
        let action = tokio::select! {
            Ok(()) = completed => "accept",
            answer = prompt::ask("[auth] Press Enter once you have finished signing in: ") => {
                if answer.is_some() { "accept" } else { "cancel" }
            }
        };
        self.open().remove(&id);
        action
    }

    /// The agent saw the sign-in finish, so nobody has to say so.
    fn complete(&self, params: &Value) {
        let id = text(&params["elicitationId"]);
        if let Some(done) = self.open().remove(&id).filter(|_| !id.is_empty()) {
            log::say("[auth] The agent reports this login as finished.");
            let _gone = done.send(());
        }
    }
}

/// A value as JavaScript writes it into text, and nothing for a missing one.
pub fn text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(message: &str, data: Value) -> Failure {
        let message = message.to_owned();
        Failure::Refused {
            code: AUTH_REQUIRED,
            message,
            data,
        }
    }

    #[test]
    fn a_failure_says_all_there_is() {
        for (message, data, said) in [
            ("No", Value::Null, "No"),
            ("No", json!("why"), "No: why"),
            ("No", json!({ "details": "why", "x": 1 }), "No: why"),
            ("No", json!({ "x": 1 }), r#"No: {"x":1}"#),
            ("No, why", json!("why"), "No, why"),
            ("", json!("why"), "why"),
        ] {
            assert_eq!(refused(message, data).to_string(), said);
        }
        assert_eq!(Failure::Closed.to_string(), "ACP connection closed");
    }

    #[test]
    fn only_a_refusal_that_says_so_wants_a_sign_in() {
        assert!(refused("AUTH_REQUIRED", Value::Null).wants_sign_in());
        assert!(!refused("Permission denied", Value::Null).wants_sign_in());
        let other = sdk::Error::new(-32603, "Authentication required");
        assert!(!Failure::from(other).wants_sign_in());
        assert!(!Failure::Closed.wants_sign_in());
    }

    #[test]
    fn an_answer_is_mended_rather_than_waited_for() {
        for (said, read) in [
            (
                r#"{"id":1,"result":2,"error":null}"#,
                json!({ "id": 1, "result": 2 }),
            ),
            (r#"{"id":1}"#, json!({ "id": 1, "result": null })),
            (
                r#"{"id":1,"result":null,"error":{"code":-32000,"message":"m","data":[1]}}"#,
                json!({ "id": 1, "error": { "code": -32000, "message": "m", "data": [1] } }),
            ),
            (
                r#"{"id":1,"error":"no"}"#,
                json!({ "id": 1, "error": { "code": -32603, "message": "no" } }),
            ),
            (
                r#"{"method":"m","error":0}"#,
                json!({ "method": "m", "error": 0 }),
            ),
        ] {
            let mut read = read;
            read["jsonrpc"] = "2.0".into();
            let message = message(said.into()).unwrap();
            assert_eq!(serde_json::from_str::<Value>(&message).unwrap(), read);
        }
        for said in ["word", "{", "[]"] {
            assert_eq!(message(said.into()), Err(said.into()));
        }
    }

    #[test]
    fn a_routine_end_is_not_a_failure() {
        for (code, signal, routine) in [
            (Some(0), None, true),
            (None, Some("SIGTERM"), true),
            (None, Some("SIGKILL"), true),
            (None, Some("SIGINT"), true),
            (Some(1), None, false),
            (None, Some("SIGSEGV"), false),
        ] {
            assert_eq!(exit("x", code, signal).is_ok(), routine);
        }
        let line = "[acp] Agent process for x exited (code=null, signal=SIGABRT)";
        assert_eq!(exit("x", None, Some("SIGABRT")), Err(line.into()));
    }

    #[test]
    fn only_the_end_of_what_it_said_is_kept() {
        let ears = Ears::default();
        ears.hear(vec![b'a'; TAIL]);
        ears.hear(b"end".to_vec());
        let tail = ears.lock().tail.clone();
        assert!(tail.len() == TAIL && tail.ends_with(b"aend"));
        ears.explain();
        assert_eq!(ears.lock().tail, b"");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn what_is_not_a_message_is_passed_over() {
        // A word, and then an answer that JavaScript can read.
        let greet = r#"read line; id=${line#*\"id\":\"}; id=${id%%\"*}
            echo "Welcome!"
            echo "{\"jsonrpc\":\"2.0\",\"id\":\"$id\",\"result\":{\"protocolVersion\":1,\"cut\":\"\ud83d\"}}"
            "#;
        let launch = |then: &str| Launch {
            command: ["sh", "-c", &format!("{greet}{then}")]
                .map(str::to_owned)
                .into(),
            folder: std::env::temp_dir(),
            ..Launch::default()
        };
        let terminal = Terminal {
            interactive: false,
            offered: false,
        };
        // None of these goes on waiting for an answer that cannot come.
        for then in [
            "read line; echo why >&2; exit 1",
            "read line; exec >&-; exec sleep 20",
            "read line; head -c 17000000 /dev/zero | tr '\\0' x; echo; exec sleep 20",
        ] {
            let agent = Agent::start(&launch(then), "test", terminal).await.unwrap();
            assert_eq!(agent.said["cut"], "\u{fffd}");
            assert_eq!(
                agent.ask("x", json!({})).await,
                Err(Failure::Closed),
                "{then}"
            );
            agent.end().await;
        }
        assert!(
            Agent::start(&Launch::default(), "test", terminal)
                .await
                .is_err()
        );
    }
}
