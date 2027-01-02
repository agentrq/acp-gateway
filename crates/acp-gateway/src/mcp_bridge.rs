//! `acp-gateway --mcp-bridge`: an MCP server that is reached by HTTP, as one
//! that an agent starts itself.
//!
//! Each line of the agent goes to the server and each answer comes back, as it
//! was written. What the bridge needs to know is in its environment and not
//! among its arguments, where every user of the machine could read a token.
//!
//! A server that restarts no longer knows the session. The bridge then starts
//! another with what the agent said at its start, and the agent never notices.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue};
use reqwest::{Client, RequestBuilder, Response, StatusCode};
use serde_json::value::RawValue;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::Instant;
use url::Url;

use crate::config::Transport;
use crate::http::{because, patient_client};
use crate::json::Object;
use crate::lines::{Line, LineSplitter};
use crate::log::{say, shorten};
use crate::logins::{Place, now};
use crate::mcp_login::headers;
use crate::servers;
use crate::signals::Exit;

const SESSION: &str = "Mcp-Session-Id";
const VERSION: &str = "MCP-Protocol-Version";
const LAST_EVENT: &str = "Last-Event-ID";
const BOTH: HeaderValue = HeaderValue::from_static("application/json, text/event-stream");
const EVENTS: HeaderValue = HeaderValue::from_static("text/event-stream");

/// How long answers may take once the agent says no more: it may be gone.
const LAST_ANSWERS: Duration = Duration::from_secs(300);
/// How long an answer that broke off is asked for while nothing new comes: a tool
/// may take long.
const ANSWER: Duration = Duration::from_secs(3600);
/// How long the server's own stream may be away before nobody waits for an
/// answer on it.
const NOTHING_NEW: Duration = Duration::from_secs(600);
/// How long the server may take to hear that the session is over.
const GOODBYE: Duration = Duration::from_secs(5);
/// How long the server may take to hear that the agent is ready, before it gets
/// the rest.
const READY: Duration = Duration::from_secs(5);
/// The waits before a stream is asked for again.
const LEAST: Duration = Duration::from_millis(100);
const SOON: Duration = Duration::from_secs(1);
const LATE: Duration = Duration::from_secs(60);
/// How often in a row an answer is asked for that broke off and brought nothing.
const TRIES: u32 = 5;

/// The server, as the environment names it.
#[derive(Clone, Debug)]
struct Remote {
    url: String,
    transport: Transport,
    headers: HeaderMap,
    /// Where the login for it is kept. It is read for every request, as the
    /// gateway puts new tokens there.
    login: Option<Place>,
}

impl Remote {
    fn of(variable: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let variable = |name| variable(name).filter(|value| !value.is_empty());
        let url = variable(servers::BRIDGE_URL_ENV).ok_or_else(|| {
            format!(
                "{} is not set: the MCP bridge is started by acp-gateway, not by hand.",
                servers::BRIDGE_URL_ENV
            )
        })?;
        let wrong = |why: String| {
            let name = servers::BRIDGE_HEADERS_ENV;
            format!("{name} is not a JSON object of headers ({why}).")
        };
        let given = variable(servers::BRIDGE_HEADERS_ENV).unwrap_or_else(|| "{}".into());
        let given: serde_json::Map<String, Value> =
            serde_json::from_str(&given).map_err(|error| wrong(error.to_string()))?;
        let text = |value: Value| match value {
            Value::String(text) => text,
            other => other.to_string(),
        };
        let given: Vec<_> = given
            .into_iter()
            .map(|(name, value)| (name, text(value)))
            .collect();
        let file = variable(servers::BRIDGE_TOKENS_ENV);
        let key = variable(servers::BRIDGE_TOKEN_KEY_ENV);
        Ok(Self {
            transport: match variable(servers::BRIDGE_TRANSPORT_ENV).as_deref() {
                Some("sse") => Transport::Sse,
                _ => Transport::Http,
            },
            headers: headers(&given).map_err(wrong)?,
            login: file.map(|file| Place {
                file: PathBuf::from(file),
                key: key.unwrap_or_else(|| url.clone()),
            }),
            url,
        })
    }

    fn headers(&self) -> HeaderMap {
        let mut headers = self.headers.clone();
        let Some(place) = &self.login else {
            return headers;
        };
        match place.kept() {
            // One that ran out may only be there because the gateway could not
            // save the next one, which it then gave the bridge itself.
            Ok(Some(login))
                if headers.contains_key(AUTHORIZATION)
                    && login.expires_at.is_some_and(|at| at <= now()) => {}
            Ok(Some(login)) => {
                if let Ok(token) = HeaderValue::try_from(format!("Bearer {}", login.access_token)) {
                    headers.insert(AUTHORIZATION, token);
                }
            }
            // Someone signed out, unless the agent keeps the bridge from the file.
            Ok(None) if place.file.exists() => _ = headers.remove(AUTHORIZATION),
            _ => {}
        }
        headers
    }

    /// Where the older transport takes messages, and whether what signs in may
    /// go there too, which it may not in the clear where the server is configured
    /// with https. One behind a proxy may not know that it is reached that way.
    /// `served` is where the stream came from: a redirect may have led to https,
    /// or to www.
    fn endpoint(&self, served: &Url, named: &str) -> Option<(Url, bool)> {
        let own = Url::parse(&self.url).ok()?;
        let is_safe = |url: &Url| url.scheme() == "https";
        let mut base = own.clone();
        if bare_host(served) == bare_host(&own) && (is_safe(served) || !is_safe(&own)) {
            base.set_scheme(served.scheme()).ok()?;
            base.set_host(served.host_str()).ok()?;
            base.set_port(served.port()).ok()?;
        }
        let mut at = base.join(named).ok()?;
        if is_here(&own) && is_here(&at) {
            return Some((at, true));
        }
        if is_safe(&base) && !is_safe(&at) && bare_host(&at) == bare_host(&base) {
            at.set_scheme("https").ok()?;
            at.set_port(base.port()).ok()?;
        }
        let trusted = !is_safe(&own) || is_safe(&at);
        Some((at, trusted))
    }

    /// The URL as it may be shown: what signs in may be in any other part of it.
    fn shown(&self) -> String {
        Url::parse(&self.url).map_or_else(
            |_| "the server".into(),
            |url| url.origin().ascii_serialization(),
        )
    }
}

/// Whether this is the machine itself, as a server that runs here may call it.
fn is_here(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(name)) => name == "localhost",
        Some(url::Host::Ipv4(ip)) => ip.is_loopback() || ip.is_unspecified(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback() || ip.is_unspecified(),
        None => false,
    }
}

fn bare_host(url: &Url) -> &str {
    let host = url.host_str().unwrap_or_default();
    host.strip_prefix("www.").unwrap_or(host)
}

/// Runs the bridge until the agent closes stdin, and returns how to exit.
pub async fn main() -> Exit {
    let ready = Remote::of(|name| std::env::var(name).ok())
        .and_then(|remote| Ok((remote, patient_client()?)));
    match ready {
        Ok((remote, client)) => {
            run(remote, client, tokio::io::stdin(), tokio::io::stdout()).await;
            Exit::Code(0)
        }
        Err(why) => {
            say(&format!("[mcp-bridge] {why}"));
            Exit::Code(1)
        }
    }
}

async fn run(
    remote: Remote,
    client: Client,
    mut input: impl tokio::io::AsyncRead + Unpin,
    mut output: impl tokio::io::AsyncWrite + Unpin + Send + 'static,
) {
    let (out, mut lines) = mpsc::unbounded_channel::<Option<String>>();
    let mut writing = tokio::spawn(async move {
        while let Some(Some(line)) = lines.recv().await {
            let written = output.write_all(format!("{line}\n").as_bytes()).await;
            if written.is_err() || output.flush().await.is_err() {
                break;
            }
        }
    });
    let relay = Arc::new(Relay::new(remote, client, out));
    let stream = (relay.remote.transport == Transport::Sse)
        .then(|| tokio::spawn(Arc::clone(&relay).follow()));
    let mut relayed = JoinSet::new();
    let (queue, mut queued) = mpsc::unbounded_channel::<String>();
    // On its own, so that it shows when the agent is gone whatever the server does.
    let reading = async move {
        let mut splitter = LineSplitter::new(usize::MAX);
        let mut chunk = vec![0; 64 * 1024];
        loop {
            let read = input.read(&mut chunk).await.unwrap_or_default();
            // The last line may have no end.
            let chunk = if read == 0 { b"\n" } else { &chunk[..read] };
            splitter.push(chunk, |line| {
                if let Line::Text(line) = line
                    && !line.trim().is_empty()
                {
                    let _over = queue.send(line);
                }
            });
            if read == 0 {
                break;
            }
        }
    };
    let relaying = async {
        while let Some(line) = queued.recv().await {
            let Some(said) = Said::read(line) else {
                say("[mcp-bridge] Dropped a line that is not JSON.");
                continue;
            };
            let (opens, opened) = (said.opens(), said.opened());
            let (on, go_on) = oneshot::channel();
            relayed.spawn(Arc::clone(&relay).relay(said, on));
            // Nothing overtakes these: a server may refuse what comes before
            // them, and its answer names the session of all the rest.
            if opens {
                let _over = go_on.await;
            } else if opened {
                let _late = tokio::time::timeout(READY, go_on).await;
            }
            while relayed.try_join_next().is_some() {}
        }
        while relayed.join_next().await.is_some() {}
    };
    let working = async {
        tokio::pin!(relaying);
        tokio::select! {
            () = &mut relaying => {}
            () = reading => {
                let _late = tokio::time::timeout(LAST_ANSWERS, relaying).await;
            }
        }
    };
    tokio::select! {
        () = working => {}
        // Nobody reads the answers any more.
        _ = &mut writing => {}
    }
    drop(relayed);
    if let Some(stream) = stream {
        stream.abort();
    }
    relay.part().await;
    relay.write_last();
    if !writing.is_finished() {
        let _over = writing.await;
    }
}

/// A line of the agent.
struct Said {
    line: String,
    /// The ids it is to be answered by, as they were written: one if it asks
    /// something, and more if it is a batch.
    asks: Vec<String>,
    method: Option<String>,
    /// The id of what it says the agent no longer wants to know.
    cancels: Option<String>,
}

impl Said {
    /// Nothing when it is not JSON.
    fn read(line: String) -> Option<Self> {
        serde_json::from_str::<&RawValue>(&line).ok()?;
        let batch: Vec<&RawValue> = serde_json::from_str(&line).unwrap_or_default();
        let asks = |message: &str| {
            let object = Object::parse(message)?;
            object.get("method")?;
            let id = object.get("id").filter(|id| *id != "null");
            id.map(plain)
        };
        let object = Object::parse(&line).unwrap_or_default();
        let method = object.text("method");
        let cancels = (method.as_deref() == Some("notifications/cancelled"))
            .then(|| object.object("params")?.get("requestId").map(plain));
        Some(Self {
            asks: if batch.is_empty() {
                asks(&line).into_iter().collect()
            } else {
                batch.iter().filter_map(|one| asks(one.get())).collect()
            },
            cancels: cancels.flatten(),
            method,
            line,
        })
    }

    fn opens(&self) -> bool {
        self.method.as_deref() == Some("initialize")
    }

    fn opened(&self) -> bool {
        self.method.as_deref() == Some("notifications/initialized")
    }
}

/// Why some of what the agent asked has no answer.
struct Failure {
    /// What it still waits for.
    asks: Vec<String>,
    why: String,
}

/// An id as it is compared. Not every server writes it the way it was sent: 1 may
/// come back as 1.0, and a slash with a backslash before it.
fn plain(id: &str) -> String {
    match serde_json::from_str(id) {
        Ok(Value::Number(number)) => {
            #[expect(
                clippy::cast_possible_truncation,
                reason = "it is small, and has nothing behind its point"
            )]
            let whole = number
                .as_f64()
                .filter(|number| number.fract() == 0.0 && number.abs() < 9e15)
                .map(|number| number as i64);
            whole.map_or_else(|| id.to_owned(), |whole| whole.to_string())
        }
        Ok(other) => other.to_string(),
        Err(_) => id.to_owned(),
    }
}

/// The messages in `text`, each on one line, and by which id each is an answer.
fn messages(text: &str) -> Vec<(String, Option<String>)> {
    // Some write a mark before UTF-8.
    let text = text.trim_start_matches('\u{feff}').trim();
    let all: Vec<&RawValue> = serde_json::from_str(text)
        .or_else(|_| serde_json::from_str(text).map(|one| vec![one]))
        .unwrap_or_default();
    let read = |message: &RawValue| {
        // Between the parts of JSON a line break is only a space.
        let line = message.get().replace(['\r', '\n'], " ");
        let object = Object::parse(&line).unwrap_or_default();
        let answers = object.get("method").is_none();
        let id = object.get("id").filter(|_| answers).map(plain);
        (line, id)
    };
    all.into_iter().map(read).collect()
}

/// The protocol version a server answers `initialize` with.
fn version(line: &str) -> Option<String> {
    Object::parse(line)?
        .object("result")?
        .text("protocolVersion")
}

#[derive(Clone, Debug, Default)]
struct Session {
    id: Option<String>,
    version: Option<String>,
}

/// The stream of the older transport, which also says where to send messages.
#[derive(Clone, Debug)]
enum Stream {
    Opening,
    /// Where it takes messages, and whether what signs in may go there.
    At(Url, bool),
    Over(String),
}

/// That a stream was read for as long as it was to be, or why it broke off.
type Read = Result<(), String>;

/// Learns when a stream has brought the answer by an id.
type Answers = Vec<(String, oneshot::Receiver<()>)>;

/// Whether a server that answers this may say something else a little later.
/// 409 means that it has not noticed yet that the stream before was cut.
fn is_passing(status: StatusCode) -> bool {
    status.is_server_error() || [401, 408, 409, 429].contains(&status.as_u16())
}

struct Relay {
    remote: Remote,
    client: Client,
    out: mpsc::UnboundedSender<Option<String>>,
    session: Mutex<Session>,
    /// What the agent said at its start, which starts another session.
    opening: Mutex<Option<String>>,
    opened: Mutex<Option<String>>,
    /// One session at a time is started in place of another.
    renewing: tokio::sync::Mutex<()>,
    renewals: AtomicUsize,
    /// What the server says on its own.
    listener: Mutex<Option<JoinHandle<()>>>,
    stream: watch::Sender<Stream>,
    /// Which listener may still bring something; 0 for none.
    listening: AtomicUsize,
    listeners: AtomicUsize,
    /// What the server took without an answer, which may come there, and when.
    later: Mutex<HashMap<String, Instant>>,
    /// Who waits for which answer, on whichever stream it comes.
    waiting: Mutex<HashMap<String, oneshot::Sender<()>>>,
    /// What the agent no longer wants an answer to.
    cancelled: Mutex<HashSet<String>>,
    nothing_new: Duration,
    answer: Duration,
}

fn held<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Relay {
    fn new(remote: Remote, client: Client, out: mpsc::UnboundedSender<Option<String>>) -> Self {
        Self {
            remote,
            client,
            out,
            session: Mutex::default(),
            opening: Mutex::default(),
            opened: Mutex::default(),
            renewing: tokio::sync::Mutex::default(),
            renewals: AtomicUsize::default(),
            listener: Mutex::default(),
            stream: watch::Sender::new(Stream::Opening),
            waiting: Mutex::default(),
            cancelled: Mutex::default(),
            listening: AtomicUsize::default(),
            listeners: AtomicUsize::default(),
            later: Mutex::default(),
            nothing_new: NOTHING_NEW,
            answer: ANSWER,
        }
    }

    fn write(&self, line: String) {
        let _gone = self.out.send(Some(line));
    }

    fn write_last(&self) {
        let _gone = self.out.send(None);
    }

    /// Says what went wrong, to the agent too if it waits for an answer.
    fn fail(&self, asks: &[String], why: &str) {
        say(&format!("[mcp-bridge] {why}"));
        for id in asks {
            let error = json!({ "code": -32603, "message": why });
            self.write(format!(r#"{{"jsonrpc":"2.0","id":{id},"error":{error}}}"#));
        }
    }

    fn unreachable(&self, why: &str) -> String {
        format!("Could not reach {}: {why}", self.remote.shown())
    }

    fn request(
        &self,
        request: RequestBuilder,
        accept: HeaderValue,
        session: &Session,
        last: Option<&str>,
    ) -> RequestBuilder {
        let mut headers = self.remote.headers();
        headers.insert(ACCEPT, accept);
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        let (id, version) = (session.id.as_deref(), session.version.as_deref());
        for (name, value) in [(SESSION, id), (VERSION, version), (LAST_EVENT, last)] {
            if let Some(Ok(value)) = value.map(HeaderValue::try_from) {
                headers.insert(name, value);
            }
        }
        request.headers(headers)
    }

    async fn post(&self, url: &str, line: &str, session: &Session) -> Result<Response, String> {
        let request = self.request(self.client.post(url), BOTH, session, None);
        let answer = request.body(line.to_owned()).send().await;
        answer.map_err(|error| because(&error.without_url()))
    }

    fn session(&self) -> Session {
        held(&self.session).clone()
    }

    /// Takes `said` to the server, and its answer back. `_on` is dropped once
    /// what comes after it may go too.
    async fn relay(self: Arc<Self>, said: Said, on: oneshot::Sender<()>) {
        if let Some(id) = &said.cancels {
            held(&self.cancelled).insert(id.clone());
            held(&self.waiting).remove(id);
        }
        let register = |id: &String| {
            let (answered, answer) = oneshot::channel();
            held(&self.waiting).insert(id.clone(), answered);
            (id.clone(), answer)
        };
        let mut answers: Answers = said.asks.iter().map(register).collect();
        // What is asked from now on may be answered by the stream that this opens.
        let expected = said.opened().then(|| self.expect_listener()).flatten();
        let done = if self.remote.transport == Transport::Sse {
            self.relay_to_stream(&said, &mut answers, on).await
        } else {
            self.relay_by_http(&said, &mut answers, on).await
        };
        if let Some(expected) = expected {
            self.stops_listening(expected);
        }
        for id in &said.asks {
            held(&self.waiting).remove(id);
            held(&self.later).remove(id);
        }
        let Err(Failure { mut asks, why }) = done else {
            return;
        };
        // A stream may have answered by now, whatever became of the request.
        asks.retain(|id| {
            let answer = answers.iter_mut().find(|(ask, _)| ask == id);
            answer.is_none_or(|(_, answer)| answer.try_recv().is_err())
        });
        self.drop_cancelled(&mut asks);
        if said.asks.is_empty() || !asks.is_empty() {
            self.fail(&asks, &why);
        }
    }

    /// Waits for a stream to bring all of these.
    async fn all_come(&self, answers: &mut Answers) -> Result<(), Failure> {
        let mut asks = Vec::new();
        for (id, answer) in answers {
            if answer.await.is_err() {
                asks.push(id.clone());
            }
        }
        if asks.is_empty() {
            return Ok(());
        }
        let shown = self.remote.shown();
        let why = format!("{shown} closed its event stream before it answered");
        Err(Failure { asks, why })
    }

    /// Passes on what a stream brings that is not of one request.
    fn pass_on(&self, text: &str) {
        for (line, id) in messages(text) {
            self.write(line);
            if let Some(answered) = id.and_then(|id| held(&self.waiting).remove(&id)) {
                let _gone = answered.send(());
            }
        }
    }

    async fn relay_by_http(
        self: &Arc<Self>,
        said: &Said,
        answers: &mut Answers,
        on: oneshot::Sender<()>,
    ) -> Result<(), Failure> {
        let url = &self.remote.url;
        let line = &said.line;
        if said.opens() {
            *held(&self.opening) = Some(line.clone());
        } else if said.opened() {
            *held(&self.opened) = Some(line.clone());
        }
        let unreachable = |why: String| Failure {
            asks: said.asks.clone(),
            why: self.unreachable(&why),
        };
        let mut session = self.session();
        let mut answer = self.post(url, line, &session).await.map_err(unreachable)?;
        if answer.status() == StatusCode::NOT_FOUND
            && !said.opens()
            && let Some(lost) = session.id.clone()
            && self.renew(&lost).await
        {
            // The new session has heard that already.
            if said.opened() {
                return Ok(());
            }
            session = self.session();
            answer = self.post(url, line, &session).await.map_err(unreachable)?;
        }
        // A late answer from a session that was replaced must not bring it back.
        if let Some(id) = header(&answer, SESSION)
            && (said.opens() || session.id.is_none())
        {
            held(&self.session).id = Some(id);
        }
        if !answer.status().is_success() {
            return self.refused(said.asks.clone(), answer).await;
        }
        let _on = said.opens().then_some(on);
        if said.opened() {
            self.listen();
        }
        if answer.status() == StatusCode::ACCEPTED && !said.asks.is_empty() {
            let took = said.asks.iter().map(|id| (id.clone(), Instant::now()));
            held(&self.later).extend(took);
            // Only now, as it may stop listening at any time.
            if self.listening.load(Ordering::SeqCst) != 0 {
                // It may have answered all the same.
                let Err(Failure { mut asks, .. }) = self.take_answer(said, answer).await else {
                    return Ok(());
                };
                self.drop_cancelled(&mut asks);
                answers.retain(|(id, _)| asks.contains(id));
                return self.all_come(answers).await;
            }
        }
        self.take_answer(said, answer).await
    }

    /// Passes on what a server says that refuses what the agent asked.
    async fn refused(&self, mut asks: Vec<String>, answer: Response) -> Result<(), Failure> {
        let status = answer.status().as_u16();
        let text = answer.text().await.unwrap_or_default();
        let asked = !asks.is_empty();
        // An error that does not say what it answers leaves the agent waiting.
        for (line, id) in messages(&text) {
            let at = asks.iter().position(|ask| Some(ask) == id.as_ref());
            // A stream may have answered it already.
            if let Some(at) = at
                && held(&self.waiting).remove(&asks[at]).is_some()
            {
                asks.remove(at);
                self.write(line);
            }
        }
        if asked && asks.is_empty() {
            return Ok(());
        }
        let more = shorten(&text, 200);
        let more = if more.is_empty() {
            more
        } else {
            format!(": {more}")
        };
        let why = format!("{} answered HTTP {status}{more}", self.remote.shown());
        Err(Failure { asks, why })
    }

    async fn take_answer(&self, said: &Said, answer: Response) -> Result<(), Failure> {
        let mut asks = said.asks.clone();
        // Says whether there is more to come: a server may leave a stream open
        // when it has answered.
        let pass = |asks: &mut Vec<String>, text: &str| {
            for (line, id) in messages(text) {
                if let Some(at) = asks.iter().position(|ask| Some(ask) == id.as_ref()) {
                    held(&self.waiting).remove(&asks.remove(at));
                    if let Some(version) = version(&line).filter(|_| said.opens()) {
                        held(&self.session).version = Some(version);
                    }
                }
                self.write(line);
            }
            said.asks.is_empty() || !asks.is_empty()
        };
        let read = if is_events(&answer) {
            let mut events = crate::sse::Events::default();
            let read = read_events(answer, &mut events, |event| pass(&mut asks, &event.data)).await;
            self.take_rest(&mut asks, events, read, pass).await
        } else {
            let text = answer.text().await;
            text.map(|text| _ = pass(&mut asks, &text))
                .map_err(|error| because(&error.without_url()))
        };
        if asks.is_empty() {
            return Ok(());
        }
        let why = read
            .err()
            .map_or_else(String::new, |why| format!(": {why}"));
        let why = format!("{} broke off its answer{why}", self.remote.shown());
        Err(Failure { asks, why })
    }

    fn drop_cancelled(&self, asks: &mut Vec<String>) {
        let cancelled = held(&self.cancelled);
        asks.retain(|id| !cancelled.contains(id));
    }

    /// Asks for what is missing of an answer. A server may end a stream on
    /// purpose, and have it asked for later.
    async fn take_rest(
        &self,
        asks: &mut Vec<String>,
        mut events: crate::sse::Events,
        mut read: Read,
        pass: impl Fn(&mut Vec<String>, &str) -> bool,
    ) -> Read {
        // A slow answer is no failure, but one that is lost must not be waited for
        // for ever.
        let mut left = TRIES;
        let mut since = Instant::now();
        while left > 0
            && since.elapsed() <= self.answer
            && let Some(last) = events.last.clone()
        {
            self.drop_cancelled(asks);
            // Another stream may bring it, or tell that it does not come.
            let waits = |id: &String| held(&self.waiting).contains_key(id);
            if !asks.iter().any(waits) {
                break;
            }
            let wait = events.retry.map_or(SOON, Duration::from_millis);
            tokio::time::sleep(wait.clamp(LEAST, LATE)).await;
            if !asks.iter().any(waits) {
                break;
            }
            left -= 1;
            let request = self.client.get(&self.remote.url);
            let request = self.request(request, EVENTS, &self.session(), Some(&last));
            match request.send().await {
                Ok(answer) if answer.status().is_success() && is_events(&answer) => {
                    let more = |event: crate::sse::Event| pass(asks, &event.data);
                    read = read_events(answer, &mut events, more).await;
                    let moved = events.last.as_ref() != Some(&last);
                    if moved {
                        since = Instant::now();
                    }
                    if read.is_ok() || moved {
                        left = TRIES;
                    }
                }
                Ok(answer) if !is_passing(answer.status()) => break,
                Ok(_) => {}
                Err(error) => read = Err(because(&error.without_url())),
            }
        }
        read
    }

    /// Makes sure there is another session than `lost`, which the server no
    /// longer has; false when none can be had. Those that find out while one is
    /// being started share what becomes of it, and one that does later tries
    /// again: the server may only have been down.
    async fn renew(self: &Arc<Self>, lost: &str) -> bool {
        let tried = self.renewals.load(Ordering::Relaxed);
        let _one = self.renewing.lock().await;
        if self.session().id.as_deref() != Some(lost) {
            return true;
        }
        // It did not work for another message, which this one waited for.
        if self.renewals.load(Ordering::Relaxed) != tried {
            return false;
        }
        say("[mcp-bridge] The server no longer holds the session: starting a new one.");
        let mut new = Session::default();
        let started = self.start_session(&mut new).await;
        self.renewals.fetch_add(1, Ordering::Relaxed);
        match started {
            Ok(()) => {
                let mut session = held(&self.session);
                session.id = new.id;
                session.version = new.version.or_else(|| session.version.take());
                drop(session);
                // The new session knows nothing of them.
                self.nothing_comes(Duration::ZERO);
                self.listen();
                true
            }
            Err(why) => {
                say(&format!(
                    "[mcp-bridge] Could not start a new session: {why}"
                ));
                if new.id.is_some() {
                    self.end_session(&new).await;
                }
                false
            }
        }
    }

    async fn start_session(&self, new: &mut Session) -> Result<(), String> {
        let opening = held(&self.opening).clone();
        let opening = opening.ok_or("the agent never started one")?;
        let refused = |status: StatusCode| {
            format!("{} answered HTTP {}.", self.remote.shown(), status.as_u16())
        };
        let answer = self
            .post(&self.remote.url, &opening, &Session::default())
            .await?;
        let status = answer.status();
        new.id = header(&answer, SESSION);
        if !status.is_success() || new.id.is_none() {
            return Err(refused(status));
        }
        let mut read = |text: &str| {
            let said = messages(text)
                .into_iter()
                .find_map(|(line, _)| version(&line));
            new.version = said.or_else(|| new.version.take());
            new.version.is_none()
        };
        if is_events(&answer) {
            read_events(answer, &mut crate::sse::Events::default(), |event| {
                read(&event.data)
            })
            .await?;
        } else {
            read(
                &answer
                    .text()
                    .await
                    .map_err(|error| because(&error.without_url()))?,
            );
        }
        let opened = held(&self.opened).clone();
        if let Some(opened) = opened {
            let answer = self.post(&self.remote.url, &opened, new).await?;
            if !answer.status().is_success() {
                return Err(format!("to initialized, {}", refused(answer.status())));
            }
        }
        Ok(())
    }

    /// Passes on what the server says on its own in this session. One that has
    /// nothing to say refuses, which is fine.
    fn listen(self: &Arc<Self>) {
        let relay = Arc::clone(self);
        let session = self.session();
        let mine = self.next_listener();
        self.listening.store(mine, Ordering::SeqCst);
        let listener = tokio::spawn(async move {
            let mut events = crate::sse::Events::default();
            let mut wait = SOON;
            let mut heard = Instant::now();
            loop {
                let request = relay.client.get(&relay.remote.url);
                let request = relay.request(request, EVENTS, &session, events.last.as_deref());
                let since = Instant::now();
                match request.send().await {
                    Ok(answer) if answer.status().is_success() && is_events(&answer) => {
                        let pass = |event: crate::sse::Event| {
                            relay.pass_on(&event.data);
                            true
                        };
                        let _over = read_events(answer, &mut events, pass).await;
                        heard = Instant::now();
                    }
                    Ok(answer) if !is_passing(answer.status()) => break,
                    _ => {}
                }
                if heard.elapsed() > relay.nothing_new {
                    relay.nothing_comes(relay.nothing_new);
                }
                // What is between it and the server may end a quiet stream.
                wait = if since.elapsed() > LATE / 2 {
                    SOON
                } else {
                    wait
                };
                let asked = events.retry.map_or(SOON, Duration::from_millis);
                tokio::time::sleep(wait.max(asked).min(LATE)).await;
                wait = (wait * 2).min(LATE);
            }
            relay.stops_listening(mine);
        });
        if let Some(before) = held(&self.listener).replace(listener) {
            before.abort();
        }
    }

    fn next_listener(&self) -> usize {
        self.listeners.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Counts as listening already, unless there is a listener.
    fn expect_listener(&self) -> Option<usize> {
        let (mine, order) = (self.next_listener(), Ordering::SeqCst);
        let taken = self.listening.compare_exchange(0, mine, order, order);
        taken.is_ok().then_some(mine)
    }

    /// Nothing comes from this listener any more. Another may have taken its
    /// place by now.
    fn stops_listening(&self, mine: usize) {
        let order = Ordering::SeqCst;
        let stopped = self.listening.compare_exchange(mine, 0, order, order);
        if stopped.is_ok() {
            self.nothing_comes(Duration::ZERO);
        }
    }

    /// Lets those know who have waited for this long for an answer on a stream
    /// that is over.
    fn nothing_comes(&self, waited: Duration) {
        held(&self.later).retain(|id, since| {
            let goes_on = since.elapsed() < waited;
            if !goes_on {
                held(&self.waiting).remove(id);
            }
            goes_on
        });
    }

    async fn end_session(&self, session: &Session) {
        let request = self.request(self.client.delete(&self.remote.url), BOTH, session, None);
        let _gone = request.timeout(GOODBYE).send().await;
    }

    /// Ends what is still going on with the server.
    async fn part(&self) {
        let listener = held(&self.listener).take();
        if let Some(listener) = listener {
            listener.abort();
        }
        let session = self.session();
        if session.id.is_some() {
            self.end_session(&session).await;
        }
    }

    async fn relay_to_stream(
        &self,
        said: &Said,
        answers: &mut Answers,
        on: oneshot::Sender<()>,
    ) -> Result<(), Failure> {
        let unreachable = |why: &str| Failure {
            asks: said.asks.clone(),
            why: self.unreachable(why),
        };
        let mut stream = self.stream.subscribe();
        let ready = stream.wait_for(|stream| !matches!(stream, Stream::Opening));
        let (url, trusted) = match ready.await.as_deref() {
            Ok(Stream::At(url, trusted)) => (url.to_string(), *trusted),
            Ok(Stream::Over(why)) => return Err(unreachable(why)),
            _ => return Err(unreachable("it is over")),
        };
        let posted = if trusted {
            self.post(&url, &said.line, &Session::default()).await
        } else {
            let request = self.client.post(&url).header(ACCEPT, BOTH);
            let request = request.header(CONTENT_TYPE, "application/json");
            let answer = request.body(said.line.clone()).send().await;
            answer.map_err(|error| because(&error.without_url()))
        };
        let posted = posted.map_err(|why| unreachable(&why))?;
        if !posted.status().is_success() {
            return self.refused(said.asks.clone(), posted).await;
        }
        // The server may ask something itself before it answers.
        drop(on);
        self.all_come(answers).await
    }

    /// Follows the stream of the older transport, which brings every answer.
    async fn follow(self: Arc<Self>) {
        let request = self.request(
            self.client.get(&self.remote.url),
            EVENTS,
            &Session::default(),
            None,
        );
        let over = match request.send().await {
            Ok(answer) if answer.status().is_success() => {
                let served = answer.url().clone();
                let mut events = crate::sse::Events::default();
                let read = read_events(answer, &mut events, |event| {
                    self.take_event(&served, &event);
                    true
                })
                .await;
                read.err()
                    .unwrap_or_else(|| "the server closed its event stream".into())
            }
            Ok(answer) => format!("the server answered {}", answer.status().as_u16()),
            Err(error) => because(&error.without_url()),
        };
        self.stream.send_replace(Stream::Over(over));
        // Whoever waits learns that nothing will come.
        held(&self.waiting).clear();
    }

    fn take_event(&self, served: &Url, event: &crate::sse::Event) {
        if event.kind == "endpoint" {
            let at = self.remote.endpoint(served, event.data.trim());
            if let Some((_, false)) = at {
                say(
                    "[mcp-bridge] The server takes messages at another host, without https: they go there without what signs in.",
                );
            }
            self.stream.send_replace(at.map_or_else(
                || Stream::Over("the server does not say where it takes messages".into()),
                |(url, trusted)| Stream::At(url, trusted),
            ));
            return;
        }
        self.pass_on(&event.data);
    }
}

fn header(answer: &Response, name: &str) -> Option<String> {
    let value = answer.headers().get(name)?.to_str().ok()?;
    (!value.is_empty()).then(|| value.to_owned())
}

fn is_events(answer: &Response) -> bool {
    let kind = answer.headers().get(CONTENT_TYPE);
    kind.and_then(|kind| kind.to_str().ok())
        .is_some_and(|kind| kind.contains("text/event-stream"))
}

/// Reads a stream to its end, or until `event` says that no more is needed.
async fn read_events(
    mut answer: Response,
    events: &mut crate::sse::Events,
    mut event: impl FnMut(crate::sse::Event) -> bool,
) -> Read {
    let read = loop {
        match answer.chunk().await {
            Ok(Some(chunk)) => {
                let mut more = true;
                events.push(&chunk, |read| more &= event(read));
                if !more {
                    return Ok(());
                }
            }
            Ok(None) => break Ok(()),
            Err(error) => break Err(because(&error.without_url())),
        }
    };
    match read {
        Ok(()) => events.end(|read| _ = event(read)),
        Err(_) => events.broke_off(),
    }
    read
}

#[cfg(test)]
mod tests;
