//! The bridge, told event by event what AgentRQ, the agent and the clock do.
#![allow(
    clippy::format_collect,
    clippy::format_push_string,
    clippy::needless_pass_by_value,
    reason = "a test is written to be read"
)]

mod random;
mod takeover;
mod watching;

use super::*;
use crate::config::Transport;
use crate::control::TAKEOVER_SUBPROTOCOL as NEW;

const OLD: &str = "agentrq.bridge.1";

/// A bridge, and everything it did.
struct Bench {
    bridge: Bridge,
    now: Now,
    /// What AgentRQ got on the last connection, and the headers that came with.
    sent: Vec<Value>,
    headers: HashMap<&'static str, String>,
    /// What the agent got.
    told: Vec<Value>,
    said: String,
    /// Everything else, by name.
    did: Vec<String>,
}

fn settings() -> Settings {
    Settings {
        endpoint: "wss://h/api/acp/v1".into(),
        introduction: Introduction {
            token: "t".into(),
            ..Introduction::default()
        },
        cwd: "/work".into(),
        servers: Vec::new(),
        program: "/gateway".into(),
        bridging: true,
        agent: "agent".into(),
        interactive: || false,
    }
}

impl Bench {
    fn with(settings: Settings, verbose: bool) -> Self {
        let now = Now::get();
        let mut bench = Self {
            bridge: Bridge::new(settings, verbose, || 0.5, now),
            now,
            sent: Vec::new(),
            headers: HashMap::new(),
            told: Vec::new(),
            said: String::new(),
            did: Vec::new(),
        };
        let first = bench.bridge.start();
        bench.note(first);
        bench
    }

    /// One at a terminal where someone can sign the agent in.
    fn at_terminal() -> Self {
        let settings = Settings {
            interactive: || true,
            ..settings()
        };
        let mut bench = Self::with(settings, false);
        bench.answers_http(426, "");
        bench
    }

    /// One that has asked AgentRQ, started the agent and is connecting.
    fn new() -> Self {
        let mut bench = Self::with(settings(), false);
        bench.answers_http(426, "");
        bench
    }

    fn note(&mut self, actions: Vec<Action>) {
        for action in actions {
            match action {
                Action::Say(line) | Action::Debug(line) => self.said += &format!("{line}\n"),
                Action::Show(bytes) => self.said += &String::from_utf8(bytes).unwrap(),
                Action::Send(frame) => self.sent.push(serde_json::from_str(&frame).unwrap()),
                Action::Tell(line) => self.told.push(serde_json::from_str(&line).unwrap()),
                Action::Connect(headers) => {
                    self.did.push("connect".into());
                    self.headers = headers.into_iter().collect();
                    self.sent.clear();
                }
                Action::Preflight => self.did.push("ask".into()),
                Action::Close => self.did.push("close".into()),
                Action::Start => self.did.push("start".into()),
                Action::Kill => self.did.push("kill".into()),
                Action::SignIn => self.did.push("sign in".into()),
                Action::Relay(redirect) => self.did.push(format!("relay {redirect}")),
                Action::StopRelaying => self.did.push("stop relaying".into()),
                Action::Exit(code) => self.did.push(format!("exit {code}")),
            }
        }
    }

    fn on(&mut self, event: Event) {
        let actions = self.bridge.on(event, self.now);
        self.note(actions);
    }

    /// Lets time pass, and everything happen that is due meanwhile.
    fn wait(&mut self, seconds: f64) {
        let wait = Duration::from_secs_f64(seconds);
        let end = self.now.steady + wait;
        let wall = self.now.wall + wait;
        while let Some(due) = self.bridge.deadline().filter(|due| *due <= end) {
            self.now.wall += due.saturating_duration_since(self.now.steady);
            self.now.steady = self.now.steady.max(due);
            self.on(Event::Tick);
        }
        self.now = Now { steady: end, wall };
    }

    fn answers_http(&mut self, status: u16, body: &str) {
        self.on(Event::Preflight(Ok(Answer {
            status,
            authenticate: String::new(),
            body: body.into(),
        })));
    }

    /// AgentRQ sends this.
    fn says(&mut self, message: &Value) {
        self.on(Event::Frame(message.to_string().into()));
    }

    fn welcomes_with(&mut self, id: &str, protocol: &str, more: Value) {
        self.on(Event::Open(protocol.into()));
        let mut welcome = json!({ "agentrqBridge": "welcome", "connectionId": id, "resumed": false, "received": 0 });
        if let Value::Object(more) = more {
            welcome.as_object_mut().unwrap().extend(more);
        }
        self.says(&welcome);
    }

    fn welcomes(&mut self, id: &str) {
        self.welcomes_with(id, NEW, json!({}));
    }

    /// The connection is lost and, a second later, resumed.
    fn resumes(&mut self, id: &str, received: u64) {
        self.closes(1006, "");
        self.wait(1.0);
        let more = json!({ "resumed": true, "received": received });
        self.welcomes_with(id, NEW, more);
    }

    fn closes(&mut self, code: u16, reason: &str) {
        self.on(Event::Closed(code, reason.into()));
    }

    /// The agent writes these lines.
    fn agent(&mut self, lines: impl IntoIterator<Item = Value>) {
        for line in lines {
            self.on(Event::Line(line.to_string()));
        }
    }

    fn stderr(&mut self, text: &str) {
        self.on(Event::Stderr(text.into()));
    }

    fn take_did(&mut self) -> String {
        std::mem::take(&mut self.did).join(", ")
    }

    fn take_said(&mut self) -> String {
        std::mem::take(&mut self.said)
    }

    fn take_told(&mut self) -> Vec<Value> {
        std::mem::take(&mut self.told)
    }

    /// The bridge's own frames of one kind, on the last connection.
    fn controls(&self, kind: &str) -> Vec<Value> {
        let of_kind = |frame: &&Value| frame["agentrqBridge"] == kind;
        self.sent.iter().filter(of_kind).cloned().collect()
    }

    /// The ACP messages on the last connection.
    fn acp(&self) -> Vec<Value> {
        let own = |frame: &&Value| frame.get("agentrqBridge").is_none();
        self.sent.iter().filter(own).cloned().collect()
    }
}

fn request(id: impl Into<Value>, method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id.into(), "method": method, "params": params })
}

fn notification(method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "method": method, "params": params })
}

fn answer(id: impl Into<Value>, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id.into(), "result": result })
}

fn failure(id: impl Into<Value>, error: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id.into(), "error": error })
}

fn update(session: &str, kind: &str, more: Value) -> Value {
    let mut update = json!({ "sessionUpdate": kind });
    if let Value::Object(more) = more {
        update.as_object_mut().unwrap().extend(more);
    }
    notification(
        "session/update",
        json!({ "sessionId": session, "update": update }),
    )
}

/// The agent says something in a session.
fn text_in(session: &str, text: &str) -> Value {
    let content = json!({ "content": { "type": "text", "text": text } });
    update(session, "agent_message_chunk", content)
}

fn text(text: &str) -> Value {
    text_in("S1", text)
}

/// The agent asks for permission.
fn asks_in(session: &str, id: u32) -> Value {
    let call = json!({ "sessionId": session, "toolCall": { "toolCallId": format!("c{id}") } });
    request(id, "session/request_permission", call)
}

fn asks(id: u32) -> Value {
    asks_in("S1", id)
}

fn prompt_in(session: &str, id: u32, turn: Option<&str>) -> Value {
    let mut params =
        json!({ "sessionId": session, "prompt": [{ "type": "text", "text": "[Task T1] go" }] });
    if let Some(turn) = turn {
        params["_meta"] = json!({ "agentrq.com/turn": { "taskId": "T1", "turn": turn } });
    }
    request(id, "session/prompt", params)
}

fn prompt(id: u32, turn: &str) -> Value {
    prompt_in("S1", id, Some(turn))
}

fn bound() -> Bench {
    let mut bench = Bench::new();
    bench.welcomes("A");
    bench.sent.clear();
    bench
}

#[test]
fn it_asks_then_starts_the_agent_then_connects() {
    let mut bench = Bench::with(settings(), false);
    assert_eq!(bench.take_did(), "ask");
    bench.answers_http(426, "");
    assert_eq!(bench.take_did(), "start, connect");
    assert_eq!(bench.headers["Authorization"], "Bearer t");
    let instance = bench.headers["X-AgentRQ-Agent-Instance"].clone();
    assert_eq!((instance.len(), &instance[14..15]), (36, "4"));
    assert!(!bench.headers.contains_key("X-AgentRQ-Resume"));
    bench.welcomes("A");
    assert!(
        bench
            .said
            .contains("Connected to AgentRQ; waiting for tasks...")
    );
    bench.says(&json!({ "agentrqBridge": "restart" }));
    assert_ne!(bench.headers["X-AgentRQ-Agent-Instance"], instance);
}

#[test]
fn a_new_session_gets_the_newest_token() {
    let servers = ["a", "b"].map(|name| McpServer {
        name: name.into(),
        url: Some("https://x".into()),
        headers: vec![("authorization".into(), "old".into())],
        ..McpServer::default()
    });
    let settings = Settings {
        servers: servers.into(),
        ..settings()
    };
    let mut bridge = Bridge::new(settings, false, || 0.5, Now::get());
    for server in [1, 5] {
        let token = Some("new".into());
        bridge.on(Event::Renewed(Renewed { server, token }), Now::get());
    }
    let sent = bridge
        .settings
        .servers
        .iter()
        .map(|server| &*server.headers[0].1);
    assert_eq!(sent.collect::<Vec<_>>(), ["old", "Bearer new"]);
    // Someone signed out.
    let (server, token) = (0, None);
    bridge.on(Event::Renewed(Renewed { server, token }), Now::get());
    assert_eq!(bridge.settings.servers[0].headers, []);
}

#[test]
fn messages_go_both_ways_and_early_ones_wait_for_the_welcome() {
    let mut bench = Bench::new();
    bench.agent([json!({ "early": 1 })]);
    assert_eq!(bench.sent, [] as [serde_json::Value; 0]);
    bench.welcomes("A");
    bench.agent([json!({ "late": 1 }), json!([1])]);
    let acp = [json!({ "early": 1 }), json!({ "late": 1 }), json!([1])];
    assert_eq!(bench.acp(), acp);
    bench.says(&json!({ "x": 1 }));
    bench.says(&json!([2]));
    assert_eq!(bench.told, [json!({ "x": 1 }), json!([2])]);
}

#[test]
fn what_cannot_be_passed_on_is_dropped_aloud() {
    let mut bench = bound();
    bench.agent([
        json!({ "agentrqBridge": "bye" }),
        notification("agentrq/caughtUp", json!({})),
    ]);
    assert_eq!(bench.sent, [] as [serde_json::Value; 0]);
    bench.on(Event::Oversize);
    let told = "acp-gateway dropped a line over 16 MiB from the agent";
    assert_eq!(bench.controls("stderr")[0]["lines"], json!([told]));
    bench.on(Event::Frame("{\"a\":\n1}".into()));
    bench.on(Event::Binary);
    bench.says(&json!({ "agentrqBridge": "new kind" }));
    bench.on(Event::Frame("{\"agentrqBridge\":".into()));
    assert_eq!(bench.told, [] as [serde_json::Value; 0]);
    for said in [
        "Dropped a line that looks like a bridge control frame",
        "claims to be the gateway's own (agentrq/caughtUp)",
        "Dropped a line over 16 MiB",
        "Dropped a frame from AgentRQ that contains a newline",
        "Dropped a binary frame",
    ] {
        assert!(bench.said.contains(said), "{said}");
    }
    // Dropped or not, AgentRQ need not send it again.
    bench.closes(1006, "");
    bench.wait(1.0);
    assert_eq!(bench.headers["X-AgentRQ-Resume"], "A:1");
}

#[test]
fn what_came_is_acknowledged_by_number_and_by_time() {
    let mut bench = bound();
    for _ in 0..63 {
        bench.says(&json!({}));
    }
    assert_eq!(bench.sent, [] as [serde_json::Value; 0]);
    bench.says(&json!({}));
    let ack = |received: u32| json!({ "agentrqBridge": "ack", "received": received });
    assert_eq!(bench.sent, [ack(64)]);
    bench.wait(3.0);
    assert_eq!(bench.sent.len(), 1, "nothing came since");
    bench.says(&json!({}));
    bench.wait(1.0);
    assert_eq!(bench.sent[1..], [ack(65)]);
}

#[test]
fn a_lost_connection_is_resumed_with_all_that_was_missed() {
    let mut bench = bound();
    bench.says(&json!({}));
    bench.agent([json!(1), json!(2)]);
    bench.closes(1006, "");
    bench.agent([json!(3)]);
    bench.wait(1.0);
    assert_eq!(bench.headers["X-AgentRQ-Resume"], "A:1");
    bench.welcomes_with("A", NEW, json!({ "resumed": true, "received": 1 }));
    assert_eq!(bench.sent, [json!(2), json!(3)]);
    assert_eq!(bench.take_did(), "ask, start, connect, close, connect");
    // What is acknowledged is kept no longer.
    bench.says(&json!({ "agentrqBridge": "ack", "received": 3 }));
    bench.closes(1006, "");
    bench.wait(1.0);
    bench.welcomes_with("A", NEW, json!({ "resumed": true, "received": 2 }));
    assert!(
        bench
            .said
            .contains("can no longer be replayed; reconnecting.")
    );
    assert!(!bench.headers.contains_key("X-AgentRQ-Resume"));
    bench.welcomes("B");
    assert!(bench.said.contains("keeping the agent and its sessions"));
    assert!(!bench.did.contains(&"kill".to_owned()));
}

#[test]
fn what_outgrows_the_ring_is_not_resumed() {
    let mut bench = bound();
    bench.agent((0..1025).map(|n| json!(n)));
    bench.closes(1006, "");
    bench.wait(1.0);
    assert!(!bench.headers.contains_key("X-AgentRQ-Resume"));
}

#[test]
fn a_connection_agentrq_does_not_know_is_replaced_and_the_agent_kept() {
    let mut bench = bound();
    bench.closes(4001, "unknown");
    bench.wait(1.0);
    assert!(!bench.headers.contains_key("X-AgentRQ-Resume"));
    bench.welcomes("B");
    assert_eq!(bench.take_did(), "ask, start, connect, close, connect");
}

#[test]
fn waits_grow_and_start_over_after_a_welcome() {
    let mut bench = bound();
    for seconds in [1.0, 2.0, 4.0, 8.0] {
        bench.take_did();
        bench.closes(1006, "");
        bench.wait(seconds - 0.1);
        assert_eq!(bench.take_did(), "close", "{seconds}");
        bench.wait(0.1);
        assert_eq!(bench.take_did(), "connect", "{seconds}");
    }
    bench.welcomes("B");
    bench.closes(1006, "");
    bench.wait(1.0);
    assert_eq!(bench.take_did(), "close, connect");
}

#[test]
fn agentrq_can_have_the_agent_started_again() {
    let mut bench = bound();
    bench.take_did();
    bench.says(&json!({ "agentrqBridge": "restart", "reason": "a new model" }));
    assert_eq!(bench.take_did(), "kill, start, close, connect");
    assert!(bench.said.contains("Restarting the agent: a new model"));
    bench.welcomes("B");
    for (reason, said) in [("", "AgentRQ asked for it"), ("mode", "mode")] {
        bench.take_did();
        bench.closes(4000, reason);
        assert!(
            bench
                .take_said()
                .contains(&format!("Restarting the agent: {said}"))
        );
        assert_eq!(bench.take_did(), "close, kill, start");
        bench.wait(1.0);
        assert_eq!(bench.take_did(), "connect");
        bench.welcomes("C");
    }
}

#[test]
fn a_refusal_ends_the_gateway() {
    let error = |code: &str| json!({ "agentrqBridge": "error", "code": code, "message": "No." });
    for (frame, code, reason, said) in [
        (
            Some(error("version_mismatch")),
            4002,
            "",
            "[acp-gateway] No.\n",
        ),
        (
            Some(error("auth_required")),
            4003,
            "x",
            "[acp-gateway] No.\n",
        ),
        (
            Some(error("workspace_archived")),
            1011,
            "",
            "[acp-gateway] No.\n",
        ),
        (
            None,
            1008,
            "policy",
            "[acp-gateway] AgentRQ closed the connection (1008): policy\n",
        ),
        (
            None,
            4003,
            "",
            "[acp-gateway] AgentRQ closed the connection (4003)\n",
        ),
    ] {
        let mut bench = Bench::new();
        bench.take_did();
        if let Some(frame) = &frame {
            bench.says(frame);
        }
        bench.closes(code, reason);
        assert_eq!(bench.said, said);
        assert_eq!(bench.take_did(), "close, kill, exit 1");
        bench.closes(1006, "");
        assert_eq!(bench.take_did(), "", "nothing happens after the end");
    }
}

#[test]
fn an_agent_is_signed_in_at_the_terminal() {
    let needed = json!({ "agentrqBridge": "error", "code": "auth_required", "message": "No." });
    let mut bench = Bench::at_terminal();
    bench.welcomes("A");
    bench.take_did();
    bench.take_said();
    bench.says(&needed);
    bench.closes(4003, "");
    assert_eq!(bench.take_did(), "close, kill, sign in");
    let said = "[native] No.\n[acp-gateway] The agent needs a login AgentRQ cannot run; logging it in at this terminal.\n";
    assert_eq!(bench.take_said(), said);
    bench.wait(1000.0);
    assert_eq!(bench.take_did(), "", "nothing runs meanwhile");

    bench.on(Event::SignedIn(Ok(())));
    assert_eq!(bench.take_did(), "start, connect");
    assert!(!bench.headers.contains_key("X-AgentRQ-Resume"));
    bench.welcomes("B");
    // It was of no use, or so long ago that it may be by now.
    bench.now.steady += Duration::from_secs(301);
    bench.take_did();
    bench.says(&needed);
    bench.closes(4003, "");
    assert_eq!(bench.take_did(), "close, kill, sign in");
    bench.on(Event::SignedIn(Ok(())));
    bench.take_said();
    bench.says(&needed);
    bench.closes(4003, "");
    assert_eq!(bench.take_said(), "[acp-gateway] No.\n");
    assert_eq!(bench.take_did(), "start, connect, close, kill, exit 1");
}

#[test]
fn an_agent_that_is_gone_already_is_signed_in_too() {
    let mut bench = Bench::at_terminal();
    bench.says(&json!({ "agentrqBridge": "error", "code": "auth_required" }));
    bench.take_did();
    bench.on(Event::Exited(Some(1), None));
    assert_eq!(bench.take_did(), "close, sign in");
    bench.wait(100.0);
    assert_eq!(bench.take_did(), "", "it is not started again meanwhile");
}

#[test]
fn a_sign_in_that_does_not_work_ends_the_gateway() {
    for (event, said, did) in [
        (
            Event::SignedIn(Err("no".into())),
            "[acp-gateway] The login did not work: no\n",
            "exit 1",
        ),
        (
            Event::Signal("SIGINT"),
            "\n[acp-gateway] Received SIGINT, shutting down...\n",
            "exit 0",
        ),
    ] {
        let mut bench = Bench::at_terminal();
        bench.says(&json!({ "agentrqBridge": "error", "code": "auth_required" }));
        bench.closes(4003, "");
        bench.take_did();
        bench.take_said();
        bench.on(event);
        assert_eq!(bench.take_said(), said);
        assert_eq!(bench.take_did(), did);
    }
}

#[test]
fn another_error_is_said_and_the_connection_made_again() {
    let mut bench = Bench::new();
    bench.says(&json!({ "agentrqBridge": "error", "error": "busy" }));
    bench.says(&json!({ "agentrqBridge": "error" }));
    bench.closes(1013, "");
    bench.wait(1.0);
    assert!(
        bench
            .said
            .contains("[acp-gateway] busy\n[acp-gateway] unknown error\n")
    );
    assert!(bench.take_did().ends_with("close, connect"));
}

#[test]
fn a_connection_that_cannot_be_asked_for_ends_the_gateway() {
    let mut bench = Bench::new();
    bench.on(Event::Unusable("bad header".into()));
    assert!(
        bench
            .said
            .contains("Cannot connect to wss://h/api/acp/v1: bad header")
    );
    assert!(bench.take_did().ends_with("close, kill, exit 1"));
}

#[test]
fn what_of_the_address_signs_in_is_not_shown() {
    let settings = Settings {
        endpoint: "wss://h/acp?key=secret".into(),
        ..settings()
    };
    let mut bench = Bench::with(settings, false);
    bench.on(Event::Preflight(Err("refused".into())));
    for status in [404, 502] {
        fails_until_it_asks(&mut bench);
        bench.answers_http(status, "");
    }
    bench.on(Event::Unusable("bad header".into()));
    for shown in [
        "cannot be reached at https://h/acp (refused)",
        "https://h/acp answers HTTP 404",
        "https://h/acp answers HTTP 502",
        "Cannot connect to wss://h/acp: bad header",
    ] {
        assert!(bench.said.contains(shown), "{shown}: {}", bench.said);
    }
    assert!(!bench.said.contains("secret"), "{}", bench.said);
}

#[test]
fn a_signal_says_goodbye() {
    let mut bench = bound();
    bench.take_did();
    bench.on(Event::Signal("SIGTERM"));
    assert_eq!(bench.controls("bye").len(), 1);
    assert_eq!(
        bench.said.lines().last().unwrap(),
        "[acp-gateway] Received SIGTERM, shutting down..."
    );
    assert_eq!(bench.take_did(), "close, kill, exit 0");

    let mut bench = Bench::with(settings(), false);
    bench.on(Event::Signal("SIGINT"));
    assert_eq!(bench.take_did(), "ask, exit 0");
    bench.answers_http(426, "");
    assert_eq!(bench.take_did(), "");

    // While it connects, nobody is there to say it to.
    let mut bench = Bench::new();
    bench.take_did();
    bench.on(Event::Signal("SIGHUP"));
    assert_eq!(bench.take_did(), "close, kill, exit 0");
    assert_eq!(bench.sent, [] as [serde_json::Value; 0]);
}

#[test]
fn an_agent_that_exits_is_reported_and_started_again() {
    let mut bench = bound();
    bench.take_did();
    bench.take_said();
    bench.stderr("one\ntw");
    bench.stderr("o\r\nlast");
    bench.on(Event::Exited(Some(3), None));
    assert_eq!(
        bench.controls("stderr")[0]["lines"],
        json!(["one", "two", "last"])
    );
    let exit = json!({ "agentrqBridge": "exit", "code": 3, "signal": null });
    assert_eq!(bench.controls("exit"), [exit]);
    assert_eq!(
        bench.take_said(),
        "[acp-gateway] The agent exited (code=3, signal=null).\n[acp-gateway] Starting it again in 2 s.\n"
    );
    assert_eq!(bench.take_did(), "close");
    bench.on(Event::Exited(Some(3), None));
    bench.wait(2.0);
    assert_eq!(bench.take_did(), "start, connect");
    assert!(!bench.headers.contains_key("X-AgentRQ-Resume"));
    // While the connection is lost, only the next agent makes one.
    bench.closes(1006, "");
    bench.on(Event::Exited(None, Some("SIGKILL".into())));
    assert!(bench.said.contains("(code=null, signal=SIGKILL)"));
    bench.wait(3.9);
    assert_eq!(bench.take_did(), "close");
    bench.wait(0.1);
    assert_eq!(bench.take_did(), "start, connect");
}

#[test]
fn an_agent_that_keeps_exiting_is_given_up() {
    for (stderr, said) in [
        ("  why\n", "giving up. Its last output:\nwhy\n"),
        ("", "giving up.\n"),
    ] {
        let mut bench = Bench::new();
        for _ in 0..4 {
            bench.on(Event::NotStarted("no such file".into()));
            bench.wait(60.0);
        }
        bench.stderr(stderr);
        bench.on(Event::Exited(Some(1), None));
        assert!(bench.said.contains("The agent could not run: no such file"));
        assert!(bench.said.ends_with(said), "{}", bench.said);
        assert_eq!(bench.did.last().unwrap(), "exit 1");
    }
    let mut bench = Bench::new();
    for _ in 0..12 {
        bench.on(Event::Exited(Some(1), None));
        bench.wait(100.0);
    }
    assert!(!bench.take_did().contains("exit"), "not so often");
}

#[test]
fn only_the_end_of_stderr_is_reported() {
    let mut bench = bound();
    bench.stderr(&(0..60).map(|n| format!("{n}\n")).collect::<String>());
    bench.stderr(&"x".repeat(100_000));
    bench.stderr(&"x".repeat(100_000));
    bench.stderr("\n");
    bench.on(Event::Exited(None, None));
    let lines = bench.controls("stderr")[0]["lines"].clone();
    assert!(lines.as_array().unwrap().len() < 40);

    let mut bench = bound();
    bench.stderr(&(0..60).map(|n| format!("{n}\n")).collect::<String>());
    bench.on(Event::Exited(None, None));
    let lines = bench.controls("stderr")[0]["lines"].clone();
    assert_eq!(
        (lines[0].clone(), lines[39].clone()),
        (json!("20"), json!("59"))
    );
}

#[test]
fn every_session_gets_this_folder_and_the_servers_the_agent_can_take() {
    let server = |name: &str, transport| McpServer {
        name: name.into(),
        transport,
        url: Some("http://s".into()),
        ..McpServer::default()
    };
    let servers = vec![
        server("web", Transport::Http),
        server("old", Transport::Sse),
    ];
    let mut bench = Bench::with(
        Settings {
            servers,
            ..settings()
        },
        false,
    );
    bench.answers_http(426, "");
    bench.welcomes("A");
    bench.says(&request(1, "initialize", json!({})));
    let can = json!({ "agentCapabilities": { "mcpCapabilities": { "http": true } } });
    bench.agent([answer(1, can)]);
    let theirs = json!([{ "type": "sse", "name": "theirs", "url": "http://t" }]);
    bench.says(&request(
        2,
        "session/new",
        json!({ "cwd": "/elsewhere", "mcpServers": theirs }),
    ));
    let params = &bench.told.last().unwrap()["params"];
    assert_eq!(params["cwd"], "/work");
    assert_eq!(params["mcpServers"][0]["url"], "http://s");
    assert_eq!(params["mcpServers"][1]["command"], "/gateway");
    assert_eq!(params["mcpServers"][2]["name"], "theirs");
    assert_eq!(params["mcpServers"][2]["args"], json!(["--mcp-bridge"]));
    bench.says(&json!({ "id": 3, "method": "session/new" }));
    assert_eq!(
        bench.told.last().unwrap(),
        &json!({ "id": 3, "method": "session/new" })
    );
}

/// Loses the connection, which AgentRQ cannot resume.
fn moves_to_older(bench: &mut Bench, id: &str) {
    bench.closes(1012, "");
    bench.wait(1.0);
    bench.welcomes_with(id, OLD, json!({}));
}

#[test]
fn the_agent_is_initialized_once() {
    let mut bench = bound();
    let hello = |id: u32| request(id, "initialize", json!({}));
    bench.says(&hello(1));
    bench.agent([failure(1, json!({ "code": 1, "message": "not yet" }))]);
    bench.says(&hello(2));
    moves_to_older(&mut bench, "B");
    bench.says(&hello(1));
    assert_eq!(
        bench.told,
        [hello(1), hello(2)],
        "one is still to be answered"
    );
    bench.agent([answer(
        2,
        json!({ "big": 1, "agentInfo": { "title": "Agent", "version": "2" } }),
    )]);
    let result = json!({ "big": 1, "agentInfo": { "title": "Agent", "version": "2" } });
    assert_eq!(bench.acp(), [answer(1, result.clone())]);
    assert!(bench.said.contains("[acp-gateway] Agent ready: Agent v2\n"));
    moves_to_older(&mut bench, "C");
    bench.says(&hello(7));
    assert_eq!(bench.acp(), [answer(7, result)]);
    assert_eq!(bench.told.len(), 2);
}

#[test]
fn an_agent_is_called_what_it_says_or_what_was_typed() {
    for (info, ready) in [
        (
            json!({ "agentInfo": { "name": "name", "title": "" } }),
            "Agent ready: name\n",
        ),
        (json!({}), "Agent ready: agent\n"),
        (json!(null), "Agent ready: agent\n"),
    ] {
        let mut bench = bound();
        bench.says(&request("a", "initialize", json!({})));
        bench.agent([answer("a", info)]);
        assert!(bench.said.ends_with(ready), "{}", bench.said);
    }
}

#[test]
fn a_kept_agent_never_answers_an_earlier_connection() {
    let mut bench = bound();
    bench.says(&request(5, "session/list", json!({})));
    moves_to_older(&mut bench, "B");
    bench.says(&request(5, "session/list", json!({ "n": 2 })));
    assert_eq!(bench.told.last().unwrap()["id"], "1:5");
    bench.agent([answer(5, json!("old")), answer("1:5", json!("new"))]);
    assert_eq!(bench.acp(), [answer(5, json!("new"))]);
    assert!(bench.said.contains("an earlier connection's request 5"));
    // A request is known by both its names.
    bench.says(&request("x", "session/list", json!({})));
    bench.says(&notification(
        "$/cancel_request",
        json!({ "requestId": "x" }),
    ));
    assert_eq!(bench.told.last().unwrap()["params"]["requestId"], "1:x");
    bench.agent([request(
        1,
        "elicitation/create",
        json!({ "requestId": "1:x" }),
    )]);
    assert_eq!(bench.acp().last().unwrap()["params"]["requestId"], "x");
    bench.agent([notification(
        "$/cancel_request",
        json!({ "requestId": "1:x" }),
    )]);
    assert_eq!(bench.acp().last().unwrap()["params"]["requestId"], "1:x");
    bench.agent([notification("$/cancel_request", json!({}))]);
    assert_eq!(bench.acp().last().unwrap()["params"], json!({}));
    bench.says(&notification("$/cancel_request", json!({})));
    assert_eq!(bench.told.last().unwrap()["params"], json!({}));
}

#[test]
fn what_an_earlier_connection_left_open_is_closed() {
    let mut bench = bound();
    bench.says(&notification(
        "session/cancel",
        json!({ "sessionId": "S1" }),
    ));
    bench.says(&notification(
        "session/cancel",
        json!({ "sessionId": "S1" }),
    ));
    bench.agent([
        asks(1),
        asks(2),
        asks(3),
        request(4, "fs/read_text_file", json!({})),
        notification("$/cancel_request", json!({ "requestId": 3 })),
    ]);
    bench.says(&answer(1, json!({ "outcome": { "outcome": "cancelled" } })));
    bench.take_told();
    moves_to_older(&mut bench, "B");
    let told = bench.take_told();
    assert_eq!(
        told[0],
        answer(2, json!({ "outcome": { "outcome": "cancelled" } }))
    );
    assert_eq!(
        (&told[1]["id"], &told[1]["error"]["code"]),
        (&json!(4), &json!(-32603))
    );
    assert_eq!(
        told[2..],
        [notification("session/cancel", json!({ "sessionId": "S1" }))]
    );
}

#[test]
fn a_tasks_conversation_carries_on_in_its_session() {
    let mut bench = bound();
    bench.says(&prompt_in("S1", 1, None));
    bench.agent([answer(1, json!({ "stopReason": "end_turn" }))]);
    moves_to_older(&mut bench, "B");
    for name in ["S2", "S3", "S2"] {
        bench.says(&prompt_in(name, 2, None));
        assert_eq!(bench.told.last().unwrap()["params"]["sessionId"], "S1");
        bench.agent([text("hi")]);
        let last = if name == "S2" && bench.acp().len() > 2 {
            "S3"
        } else {
            name
        };
        assert_eq!(bench.acp().last().unwrap()["params"]["sessionId"], last);
    }
    // Closed by AgentRQ, it is gone under every name.
    bench.says(&request(3, "session/close", json!({ "sessionId": "S3" })));
    assert_eq!(bench.told.last().unwrap()["params"]["sessionId"], "S1");
    bench.agent([answer("1:3", json!({}))]);
    bench.agent([text("bye")]);
    assert_eq!(bench.acp().last().unwrap(), &text("bye"));
    bench.says(&prompt_in("S2", 4, None));
    assert_eq!(bench.told.last().unwrap()["params"]["sessionId"], "S2");
}

const NO_ACCESS: &str = "no access to this workspace";

#[test]
fn a_refused_token_is_given_up_on_before_an_agent_starts() {
    let mut bench = Bench::with(settings(), false);
    bench.answers_http(401, "not a workspace access token");
    assert_eq!(bench.take_did(), "ask, exit 1");
    assert!(bench.said.contains(
        "Giving up: put the workspace's current token in .mcp.json, then start acp-gateway again."
    ));
    bench.on(Event::Preflight(Err("late".into())));
    assert_eq!(bench.take_did(), "");
}

/// Fails to connect until the preflight is asked before the next try.
fn fails_until_it_asks(bench: &mut Bench) {
    bench.take_did();
    for _ in 0..10 {
        bench.closes(1006, "");
        bench.wait(30.0);
        if bench.take_did().ends_with("ask") {
            return;
        }
    }
    panic!("it never asked");
}

#[test]
fn why_agentrq_is_away_is_said_once_for_each_reason() {
    let mut bench = Bench::with(settings(), false);
    bench.on(Event::Preflight(Err("refused".into())));
    assert_eq!(bench.take_did(), "ask, start, connect");
    let refused = "[acp-gateway] AgentRQ cannot be reached at https://h/api/acp/v1 (refused). Trying again until AgentRQ answers.\n";
    assert_eq!(bench.take_said(), refused);
    fails_until_it_asks(&mut bench);
    bench.take_said();
    bench.on(Event::Preflight(Err("refused".into())));
    assert_eq!(bench.take_said(), "");
    for (status, said) in [
        (502, "answers HTTP 502 "),
        (502, ""),
        (503, "answers HTTP 503 "),
    ] {
        fails_until_it_asks(&mut bench);
        bench.take_said();
        bench.answers_http(status, "");
        let now = bench.take_said();
        assert!(
            now.contains(said) && now.is_empty() == said.is_empty(),
            "{now}"
        );
    }
    bench.welcomes("A");
    assert!(bench.said.contains("[acp-gateway] AgentRQ answers again."));
}

#[test]
fn a_proxy_that_passes_no_websocket_is_named() {
    let mut bench = Bench::new();
    fails_until_it_asks(&mut bench);
    bench.take_said();
    bench.answers_http(426, "");
    assert_eq!(
        bench.take_said(),
        "",
        "an outage that just ended looks so too"
    );
    fails_until_it_asks(&mut bench);
    bench.answers_http(426, "");
    assert!(bench.said.contains("but no WebSocket comes up"));
}

#[test]
fn no_access_is_believed_once_it_lasted() {
    // Also by a clock that someone sets back.
    for back in [0, 3600] {
        let mut bench = Bench::with(settings(), false);
        bench.answers_http(403, NO_ACCESS);
        assert!(bench.said.contains("so this is given 10 minutes"));
        let started = bench.now.steady;
        while !bench.take_did().ends_with("exit 1") {
            let waited = bench.now.steady - started;
            assert!(waited < Duration::from_secs(13 * 60), "{waited:?}");
            fails_until_it_asks(&mut bench);
            bench.now.wall -= Duration::from_secs(back);
            bench.answers_http(403, NO_ACCESS);
        }
        assert!(bench.now.steady - started >= Duration::from_secs(10 * 60));
        assert!(bench.said.contains("check that the workspace exists"));
    }
}

/// Has "no access" be the answer for nine minutes.
fn nearly_loses_access(bench: &mut Bench) {
    let started = bench.now.steady;
    while bench.now.steady - started < Duration::from_secs(9 * 60) {
        fails_until_it_asks(bench);
        bench.answers_http(403, NO_ACCESS);
        assert_eq!(bench.take_did(), "connect");
    }
}

#[test]
fn no_access_is_counted_anew_after_anything_else() {
    type Between = fn(&mut Bench);
    let between: [Between; 3] = [
        |bench| {
            fails_until_it_asks(bench);
            bench.answers_http(503, "");
        },
        |bench| {
            fails_until_it_asks(bench);
            bench.on(Event::Preflight(Err("refused".into())));
        },
        |bench| bench.welcomes("A"),
    ];
    for something_else in between {
        let mut bench = Bench::new();
        nearly_loses_access(&mut bench);
        something_else(&mut bench);
        nearly_loses_access(&mut bench);
    }
}

#[test]
fn no_access_does_not_last_while_the_machine_sleeps() {
    let mut bench = Bench::with(settings(), false);
    bench.answers_http(403, NO_ACCESS);
    for _ in 0..30 {
        fails_until_it_asks(&mut bench);
        bench.now.wall += Duration::from_secs(600);
        bench.answers_http(403, NO_ACCESS);
        assert_eq!(bench.take_did(), "connect");
    }
}

#[test]
fn an_exit_while_agentrq_is_asked_leaves_the_connecting_to_the_next_agent() {
    let mut bench = Bench::new();
    fails_until_it_asks(&mut bench);
    bench.on(Event::Exited(Some(1), None));
    bench.answers_http(426, "");
    assert_eq!(bench.take_did(), "");
    bench.wait(2.0);
    assert_eq!(bench.take_did(), "start, connect");

    fails_until_it_asks(&mut bench);
    bench.on(Event::Exited(Some(1), None));
    bench.answers_http(403, "workspace is archived");
    assert_eq!(bench.take_did(), "exit 1", "a refusal still counts");
}

#[test]
fn a_connection_that_is_not_welcomed_is_given_up() {
    let mut bench = Bench::new();
    bench.take_did();
    bench.on(Event::Open(NEW.into()));
    bench.on(Event::Ping);
    bench.wait(29.9);
    assert_eq!(bench.take_did(), "");
    bench.wait(0.1);
    assert_eq!(bench.take_did(), "close");
    assert!(bench.said.contains("no welcome in 30 s"));
}

#[test]
fn a_silent_connection_is_given_up() {
    let mut bench = bound();
    bench.take_did();
    bench.wait(300.0);
    assert_eq!(bench.take_did(), "", "a large frame may be under way");
    bench.wait(1.0);
    assert_eq!(bench.take_did(), "close");
    assert!(bench.said.contains("Nothing heard from AgentRQ for 300 s"));
    bench.wait(1.0);
    bench.welcomes_with("A", NEW, json!({ "resumed": true }));
    bench.take_did();
    for _ in 0..10 {
        bench.on(Event::Ping);
        bench.wait(25.0);
    }
    assert_eq!(bench.take_did(), "");
    bench.wait(51.0);
    assert_eq!(bench.take_did(), "close");
    // A machine that slept knows at once.
    bench.wait(1.0);
    bench.welcomes_with("A", NEW, json!({ "resumed": true }));
    bench.take_did();
    bench.on(Event::Ping);
    bench.now.wall += Duration::from_secs(3600);
    bench.wait(1.0);
    assert_eq!(bench.take_did(), "close");
}

#[test]
fn whatever_comes_is_a_sign_of_life() {
    let mut bench = bound();
    bench.take_did();
    bench.on(Event::Ping);
    bench.wait(50.0);
    bench.says(&json!({}));
    bench.wait(74.0);
    assert_eq!(bench.take_did(), "");
    bench.wait(2.0);
    assert_eq!(bench.take_did(), "close");
    // The next connection was not pinged yet, whatever this one was.
    bench.wait(1.0);
    bench.welcomes_with("A", NEW, json!({ "resumed": true }));
    bench.take_did();
    bench.wait(300.0);
    assert_eq!(bench.take_did(), "");
}

#[test]
fn what_comes_without_a_connection_or_an_agent_changes_nothing() {
    let mut bench = Bench::with(settings(), false);
    bench.take_did();
    bench.closes(1006, "");
    bench.on(Event::Open(NEW.into()));
    bench.on(Event::Ping);
    bench.on(Event::Binary);
    bench.stderr("x");
    bench.on(Event::Exited(None, None));
    bench.says(&json!({}));
    assert_eq!((bench.take_did().as_str(), bench.told.len()), ("", 0));
    bench.answers_http(426, "");
    bench.take_did();
    bench.answers_http(426, "");
    assert_eq!(bench.take_did(), "", "nothing was asked");
}

#[test]
fn only_an_object_loses_its_nulls() {
    assert_eq!(
        without_nulls(json!({ "a": null, "b": 1 })),
        json!({ "b": 1 })
    );
    assert_eq!(without_nulls(json!([null])), json!([null]));
}

#[test]
fn a_session_without_known_modes_still_has_its_mode() {
    for modes in [None, Some(json!(null)), Some(json!("odd"))] {
        let mut state = SessionState {
            modes,
            options: None,
        };
        state.set_mode(json!("plan"));
        assert_eq!(
            state.describe(),
            json!({ "modes": { "currentModeId": "plan" } })
        );
    }
}
