//! The bridge between one agent and AgentRQ: what to do about everything that
//! happens, without doing any of it.
//!
//! [`Bridge`] is told what happened and what time it is, and answers with
//! [`Action`]s. It never waits, reads or writes, so every order of events can
//! be tried in a test. [`crate::run`] is the part that does.
//!
//! AgentRQ speaks ACP itself. Each line of the agent's becomes one WebSocket
//! text frame, and each frame one line for the agent. Only the envelope of a
//! message is read: to give sessions this process's working directory, and to
//! keep the agent, with each task's session and the turn it is running, across
//! a new AgentRQ connection.

mod agent;
mod link;
mod server;
mod turn;
mod watch;

use std::collections::HashMap;
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Utf8Bytes;
use url::Url;

use crate::config::McpServer;
use crate::control;
use crate::endpoint::{Introduction, shown};
use crate::mcp_login::Renewed;
use crate::replay::ReplayRing;
use crate::rpc::Id;
use crate::servers::Handover;

use self::agent::Process;
use self::link::Link;
use self::turn::{Replay, Turn};
use self::watch::Watch;

/// What the bridge needs to know from the start.
#[derive(Clone, Debug)]
pub struct Settings {
    /// Where AgentRQ's ACP endpoint is.
    pub endpoint: String,
    /// What AgentRQ is told about this gateway. The bridge fills in the agent
    /// process and the connection to resume.
    pub introduction: Introduction,
    /// The directory the agent works in, which every session gets.
    pub cwd: String,
    /// The servers of `.mcp.json`, which every session gets.
    pub servers: Vec<McpServer>,
    /// This program, as an agent is told to start it for a server it cannot reach.
    pub program: String,
    /// Whether it is told to.
    pub bridging: bool,
    /// What to call an agent that does not say its name.
    pub agent: String,
    /// Tells whether someone is at the terminal now, who can sign the agent in.
    pub interactive: fn() -> bool,
}

/// The time, by two clocks. The steady one never goes back, but stands still
/// while the machine sleeps; the other goes on, but can be set.
#[derive(Clone, Copy, Debug)]
pub struct Now {
    /// The clock every wait is measured by.
    pub steady: Instant,
    /// The clock that tells that the machine slept.
    pub wall: SystemTime,
}

impl Now {
    /// The time it is.
    pub fn get() -> Self {
        Self {
            steady: Instant::now(),
            wall: SystemTime::now(),
        }
    }

    /// How long ago `earlier` was, by the clock that says longer.
    fn since(self, earlier: Self) -> Duration {
        let wall = self.wall.duration_since(earlier.wall).unwrap_or_default();
        self.steady
            .saturating_duration_since(earlier.steady)
            .max(wall)
    }
}

/// Something that happened.
#[derive(Debug)]
pub enum Event {
    /// AgentRQ answered the preflight, or why it did not.
    Preflight(Result<Answer, String>),
    /// The WebSocket is open and speaks this subprotocol.
    Open(String),
    /// A text frame came.
    Frame(Utf8Bytes),
    /// A binary frame came, which the bridge has no use for.
    Binary,
    /// AgentRQ pinged.
    Ping,
    /// The WebSocket is closed, or never opened.
    Closed(u16, String),
    /// The WebSocket cannot even be asked for.
    Unusable(String),
    /// The agent wrote a line.
    Line(String),
    /// The agent wrote a line that is too long to pass on.
    Oversize,
    /// The agent closed its stdout: it will write no more lines.
    Silent,
    /// The agent wrote to stderr.
    Stderr(Vec<u8>),
    /// The agent could not be started.
    NotStarted(String),
    /// The agent exited, with a code or by a signal.
    Exited(Option<i32>, Option<String>),
    /// The sign-in at the terminal is over, or why it did not work.
    SignedIn(Result<(), String>),
    /// A server of `.mcp.json` is to be sent this token from now on.
    Renewed(Renewed),
    /// The person answered [`Action::Relay`]'s question, or gave up.
    Relayed,
    /// The gateway is told to end, by this signal.
    Signal(&'static str),
    /// A time [`Bridge::deadline`] named has come.
    Tick,
}

/// An HTTP answer, as far as the preflight reads it.
#[derive(Clone, Debug, Default)]
pub struct Answer {
    /// Its status.
    pub status: u16,
    /// Its `WWW-Authenticate` header.
    pub authenticate: String,
    /// Its body.
    pub body: String,
}

/// Something to do, in the order given.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// Say a line on the terminal.
    Say(String),
    /// Say a line on the terminal under `--verbose`.
    Debug(String),
    /// Write this to the terminal as it is.
    Show(Vec<u8>),
    /// Ask AgentRQ whether it can be connected to.
    Preflight,
    /// Open a WebSocket with these headers, in place of any there is.
    Connect(Vec<(&'static str, String)>),
    /// Send a text frame.
    Send(Utf8Bytes),
    /// Close the WebSocket once everything is sent.
    Close,
    /// Start the agent.
    Start,
    /// Write a line to the agent.
    Tell(Utf8Bytes),
    /// End the agent, and report nothing more of it.
    Kill,
    /// Sign the agent in at the terminal, while none runs.
    SignIn,
    /// Ask at the terminal for the address the browser ended up on, and hand
    /// it to the agent, which waits for it here. Takes the place of an earlier
    /// such question.
    Relay(Url),
    /// Stop asking for that.
    StopRelaying,
    /// End the gateway with this code.
    Exit(u8),
}

/// What the bridge knows.
#[derive(Debug)]
pub struct Bridge {
    settings: Settings,
    /// Whether everything is shown, so that the agent's stderr is not shown twice.
    verbose: bool,
    random: fn() -> f64,
    now: Now,
    actions: Vec<Action>,
    link: Link,
    /// The agent process, from its start until it is ended or exits.
    process: Option<Process>,
    talk: Talk,
    /// When an agent exited lately, and when the next is started.
    exits: Vec<Instant>,
    respawn: Option<Instant>,
    /// When the agent was last signed in at the terminal.
    signed_in: Option<Now>,
    stopped: bool,
}

/// Everything about one agent process and what AgentRQ has said to it. All of
/// it starts over with the next process.
#[derive(Debug, Default)]
struct Talk {
    ring: ReplayRing,
    /// What is still to be told of a turn that was taken over.
    replay: Option<Replay>,
    /// How many ACP frames came on this logical connection, and how many of
    /// them AgentRQ has not been told of.
    received: u64,
    unacknowledged: u32,
    /// Whether a connection was ever bound to this agent: a new one need not
    /// keep an agent that none was.
    bound: bool,
    /// How many times the agent has been kept across a new connection. From
    /// the first time on, AgentRQ's ids are sent on as `"<epoch>:<id>"`, so an
    /// answer to a request of an earlier connection is never taken for one of
    /// this connection's.
    epoch: u64,
    /// The id the agent knows a request by → the id AgentRQ gave it, in this epoch.
    ids: HashMap<Id, Id>,
    /// The agent's answer to its one `initialize`.
    initialized: Option<Box<str>>,
    /// The `initialize` the agent has not answered, by the agent's id.
    initializing: Option<Id>,
    /// A later connection's `initialize`, which waits for that same answer.
    waiting_initialize: Option<Id>,
    /// What the agent can do with MCP servers, and its name.
    mcp: Value,
    name: Option<String>,
    /// The agent's requests that AgentRQ has not answered, oldest first.
    asked: Vec<(Id, String)>,
    /// The sessions AgentRQ has used on this connection, oldest first.
    used: Vec<String>,
    /// Each task's session. A later connection opens a new one for the task,
    /// whose prompts then go to this one, so the conversation carries on.
    tasks: HashMap<String, String>,
    names: Names,
    turn: Option<Turn>,
    sessions: Sessions,
    /// AgentRQ's prompts that are not answered: which task each is for.
    prompts: HashMap<Id, Option<String>>,
    /// AgentRQ's requests to close a session: which one.
    closing: HashMap<Id, String>,
    watch: Watch,
}

/// The sessions AgentRQ has another name for than the agent.
#[derive(Debug, Default)]
struct Names {
    /// AgentRQ's name → the agent's. Two can name one session.
    to_agent: HashMap<String, String>,
    /// The agent's name → the last one AgentRQ gave it.
    to_server: HashMap<String, String>,
}

impl Names {
    fn agents<'a>(&'a self, session: &'a str) -> &'a str {
        self.to_agent.get(session).map_or(session, String::as_str)
    }

    fn servers<'a>(&'a self, session: &'a str) -> &'a str {
        self.to_server.get(session).map_or(session, String::as_str)
    }

    fn add(&mut self, server: &str, agent: &str) {
        self.to_agent.insert(server.to_owned(), agent.to_owned());
        self.to_server.insert(agent.to_owned(), server.to_owned());
    }

    /// Drops every name AgentRQ has for a session of the agent's.
    fn forget(&mut self, agent: &str) {
        self.to_server.remove(agent);
        self.to_agent.retain(|_, session| session != agent);
    }

    /// Drops all names but those of `kept`.
    fn keep_only(&mut self, kept: Option<&str>) {
        self.to_server
            .retain(|agent, _| Some(agent.as_str()) == kept);
        self.to_agent
            .retain(|_, agent| Some(agent.as_str()) == kept);
    }
}

/// What the agent's sessions look like, by the agent's names.
#[derive(Debug, Default)]
struct Sessions {
    open: HashMap<String, SessionState>,
    /// The last update of each kind of which only the last one matters.
    latest: HashMap<String, Vec<(String, Utf8Bytes)>>,
    /// AgentRQ's requests whose answer changes a session.
    requests: HashMap<Id, SessionRequest>,
}

#[derive(Debug, Default)]
struct SessionState {
    modes: Option<Value>,
    options: Option<Value>,
}

impl SessionState {
    fn set_mode(&mut self, mode: Value) {
        // The agent may have said null, or nothing.
        let known = self.modes.take().filter(Value::is_object);
        let mut modes = known.unwrap_or_else(|| json!({}));
        modes["currentModeId"] = mode;
        self.modes = Some(modes);
    }

    fn describe(&self) -> Value {
        without_nulls(json!({ "modes": self.modes, "configOptions": self.options }))
    }
}

#[derive(Debug)]
struct SessionRequest {
    method: String,
    session: Option<String>,
    mode: Option<String>,
}

/// An object without the members that are null.
fn without_nulls(mut object: Value) -> Value {
    if let Value::Object(members) = &mut object {
        members.retain(|_, value| !value.is_null());
    }
    object
}

impl Bridge {
    /// A bridge that has done nothing yet. `random` is from 0 to 1.
    pub fn new(settings: Settings, verbose: bool, random: fn() -> f64, now: Now) -> Self {
        Self {
            settings,
            verbose,
            random,
            now,
            actions: Vec::new(),
            link: Link::default(),
            process: None,
            talk: Talk::default(),
            exits: Vec::new(),
            respawn: None,
            signed_in: None,
            stopped: false,
        }
    }

    /// The first thing to do: AgentRQ is asked whether it can be connected to
    /// before an agent is started for nothing.
    pub fn start(&mut self) -> Vec<Action> {
        self.link.check_first();
        vec![Action::Preflight]
    }

    /// What to do about something that happened.
    pub fn on(&mut self, event: Event, now: Now) -> Vec<Action> {
        self.now = now;
        if !self.stopped {
            self.handle(event);
        }
        std::mem::take(&mut self.actions)
    }

    fn handle(&mut self, event: Event) {
        match event {
            Event::Preflight(answer) => self.preflight_answered(answer),
            Event::Open(protocol) => self.link.opened(protocol),
            Event::Frame(frame) => self.frame(frame),
            Event::Binary => {
                self.link.heard(self.now);
                self.say("[acp-gateway] Dropped a binary frame from AgentRQ.".into());
            }
            Event::Ping => self.link.pinged(self.now),
            Event::Closed(code, reason) => self.lost(code, &reason),
            Event::Unusable(error) => {
                let endpoint = shown(&self.settings.endpoint);
                self.say(format!(
                    "[acp-gateway] Cannot connect to {endpoint}: {error}"
                ));
                self.stop(1);
            }
            Event::Line(line) => self.agent_line(&line.into()),
            Event::Oversize => self.drop_line("a line over 16 MiB", true),
            // What matters to the bridge is its exit.
            Event::Silent => {}
            Event::Stderr(bytes) => self.agent_stderr(&bytes),
            Event::NotStarted(error) => {
                self.say(format!("[acp-gateway] The agent could not run: {error}"));
                self.agent_exited(None, None);
            }
            Event::Exited(code, signal) => self.agent_exited(code, signal.as_deref()),
            Event::SignedIn(outcome) => self.signed_in(outcome),
            Event::Relayed => self.relayed(),
            Event::Renewed(Renewed { server, token }) => {
                if let Some(server) = self.settings.servers.get_mut(server) {
                    server.accept(token.as_deref());
                }
            }
            Event::Signal(signal) => {
                self.say(format!(
                    "\n[acp-gateway] Received {signal}, shutting down..."
                ));
                self.stop(0);
            }
            Event::Tick => self.tick(),
        }
    }

    /// When [`Event::Tick`] is next due.
    pub fn deadline(&self) -> Option<Instant> {
        let times = [
            self.link.deadline(),
            self.talk.watch.deadline(),
            self.respawn,
        ];
        times.into_iter().flatten().min()
    }

    fn tick(&mut self) {
        self.tick_link();
        self.warn_of_stalls();
        if self.respawn.is_some_and(|at| at <= self.now.steady) {
            self.respawn = None;
            self.start_agent();
            self.connect_anew();
        }
    }

    fn say(&mut self, line: String) {
        self.actions.push(Action::Say(line));
    }

    fn debug(&mut self, line: String) {
        self.actions.push(Action::Debug(line));
    }

    /// Writes a line to the agent, if there is one.
    fn tell(&mut self, line: impl Into<Utf8Bytes>) {
        if self.process.is_some() {
            self.actions.push(Action::Tell(line.into()));
        }
    }

    /// Sends a control frame, if there is an open connection to send it on.
    fn control(&mut self, kind: &str, rest: Value) {
        if self.link.is_open() {
            let frame = control::encode(kind, rest);
            self.actions.push(Action::Send(frame.into()));
        }
    }

    /// Tells both the person here and the one in AgentRQ.
    fn say_everywhere(&mut self, line: String) {
        self.control("stderr", json!({ "lines": [line] }));
        self.say(line);
    }

    /// Ends the gateway.
    fn stop(&mut self, code: u8) {
        self.stopped = true;
        if code == 0 {
            self.control("bye", Value::Null);
        }
        self.hang_up();
        if self.process.take().is_some() {
            self.actions.push(Action::Kill);
        }
        self.actions.push(Action::Exit(code));
    }

    /// How servers are handed to the agent that runs.
    fn handover(&self) -> Handover {
        Handover {
            program: self.settings.program.clone(),
            bridging: self.settings.bridging,
            capabilities: self.talk.mcp.clone(),
        }
    }
}

/// Adds `item` unless it is there.
fn add(list: &mut Vec<String>, item: &str) {
    if !list.iter().any(|old| old == item) {
        list.push(item.to_owned());
    }
}

#[cfg(test)]
mod tests;
