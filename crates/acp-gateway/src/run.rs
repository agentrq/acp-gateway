//! Runs a [`Bridge`]: tells it what the agent, AgentRQ and the clock do, and
//! does what it answers.

mod socket;

use std::collections::VecDeque;
use std::future::Future;
use std::io::Write as _;
use std::pin::Pin;
use std::time::Duration;

use tokio::task::JoinHandle;

use crate::auth::{self, SignIn};
use crate::bridge::{Action, Answer, Bridge, Event, Now, Settings};
use crate::endpoint::preflight_url;
use crate::http;
use crate::launch::Launch;
use crate::log::{debug, is_verbose, say};
use crate::mcp_login::Renewals;
use crate::process::{PARTING, Process};
use crate::signals::Signals;

use self::socket::Socket;

/// The agent is not read while this much waits to be sent, until little does.
const TOO_MUCH_WAITS: usize = 8 * 1024 * 1024;
const LITTLE_WAITS: usize = 1024 * 1024;
const LOOK_AGAIN: Duration = Duration::from_millis(50);
const PREFLIGHT_TIMEOUT: Duration = Duration::from_secs(15);

type Pending<T> = Pin<Box<dyn Future<Output = T>>>;

/// Everything outside this process that the bridge works with.
struct World {
    launch: Launch,
    endpoint: String,
    token: String,
    agent: Option<Process>,
    socket: Option<Socket>,
    /// A connection that is closing on its own.
    closing: Option<JoinHandle<()>>,
    asking: Option<Pending<Result<Answer, String>>>,
    /// The way to sign in that was asked for, and the sign-in at the terminal.
    method: Option<String>,
    signing_in: Option<Pending<Result<(), String>>>,
    /// The last agent, while it ends on its own.
    parting: Option<JoinHandle<()>>,
    /// Asking the person for where the agent's sign-in left the browser.
    relaying: Option<Pending<()>>,
    /// What went wrong at once as something was done.
    failed: VecDeque<Event>,
    /// Whether the agent is not read, as too much waits to be sent.
    held: bool,
    /// New tokens for the servers of `.mcp.json`.
    renewals: Renewals,
    signals: Signals,
}

/// Bridges the agent until told to end, and returns the code to exit with.
pub(crate) async fn run(
    settings: Settings,
    launch: Launch,
    renewals: Renewals,
    signals: Signals,
) -> u8 {
    let mut world = World {
        launch,
        endpoint: settings.endpoint.clone(),
        token: settings.introduction.token.clone(),
        agent: None,
        socket: None,
        closing: None,
        asking: None,
        method: settings.introduction.auth_method.clone(),
        signing_in: None,
        parting: None,
        relaying: None,
        failed: VecDeque::new(),
        held: false,
        renewals,
        signals,
    };
    let mut bridge = Bridge::new(settings, is_verbose(), random, Now::get());
    let mut actions = bridge.start();
    loop {
        for action in actions {
            if let Some(code) = world.act(action) {
                world.say_goodbye().await;
                return code;
            }
        }
        let event = match world.failed.pop_front() {
            Some(event) => event,
            None => world.next(bridge.deadline().map(Into::into)).await,
        };
        actions = bridge.on(event, Now::get());
    }
}

/// From 0 to 1.
fn random() -> f64 {
    let mut bytes = [0; 4];
    // Without randomness the gateways only reconnect in step.
    let _ = aws_lc_rs::rand::fill(&mut bytes);
    f64::from(u32::from_ne_bytes(bytes)) / f64::from(u32::MAX)
}

impl World {
    fn act(&mut self, action: Action) -> Option<u8> {
        match action {
            Action::Say(line) => say(&line),
            Action::Debug(line) => debug(|| line),
            Action::Show(bytes) => {
                let _gone = std::io::stderr().write_all(&bytes);
            }
            Action::Preflight => {
                self.asking = Some(Box::pin(ask(self.endpoint.clone(), self.token.clone())));
            }
            Action::Connect(headers) => {
                self.close();
                match Socket::connect(&self.endpoint, headers) {
                    Ok(socket) => self.socket = Some(socket),
                    Err(error) => self.failed.push_back(Event::Unusable(error)),
                }
            }
            Action::Send(frame) => {
                if let Some(socket) = &self.socket {
                    socket.send(frame);
                    self.held |= socket.waiting() > TOO_MUCH_WAITS;
                }
            }
            Action::Close => self.close(),
            Action::Start => {
                debug(|| format!("[native] Spawning agent: {}", self.launch.command.join(" ")));
                match Process::start(&self.launch) {
                    Ok(agent) => self.agent = Some(agent),
                    Err(error) => self.failed.push_back(Event::NotStarted(error.to_string())),
                }
            }
            Action::Tell(line) => {
                if let Some(agent) = &self.agent {
                    agent.tell(line);
                }
            }
            Action::Kill => {
                if let Some(agent) = self.agent.take() {
                    self.parting = Some(agent.end());
                }
            }
            Action::SignIn => {
                let (launch, method) = (self.launch.clone(), self.method.clone());
                let parting = self.parting.take();
                self.signing_in = Some(Box::pin(async move {
                    if let Some(parting) = parting {
                        // It may hold what the sign-in needs, such as a port.
                        let _gone = tokio::time::timeout(PARTING, parting).await;
                    }
                    auth::sign_in(SignIn {
                        launch: &launch,
                        method: method.as_deref(),
                        interactive: true,
                    })
                    .await
                }));
            }
            Action::Relay(redirect) => {
                self.relaying = Some(Box::pin(async move { auth::relay(&redirect).await }));
            }
            Action::StopRelaying => self.relaying = None,
            Action::Exit(code) => return Some(code),
        }
        None
    }

    fn close(&mut self) {
        self.held = false;
        if let Some(closing) = self.socket.take().and_then(Socket::close) {
            self.closing = Some(closing);
        }
    }

    async fn say_goodbye(&mut self) {
        if let Some(closing) = self.closing.take() {
            let _over = closing.await;
        }
    }

    /// What happens next, at the latest `deadline`.
    async fn next(&mut self, deadline: Option<tokio::time::Instant>) -> Event {
        loop {
            let Self {
                agent,
                socket,
                asking,
                signing_in,
                relaying,
                held,
                renewals,
                signals,
                ..
            } = self;
            *held &= socket
                .as_ref()
                .is_some_and(|socket| socket.waiting() >= LITTLE_WAITS);
            let event = tokio::select! {
                biased;
                signal = signals.next() => Event::Signal(signal),
                () = until(deadline) => Event::Tick,
                renewed = renewals.next() => Event::Renewed(renewed),
                answer = happens(asking.as_mut(), |asking| asking) => {
                    self.asking = None;
                    Event::Preflight(answer)
                }
                outcome = happens(signing_in.as_mut(), |signing_in| signing_in) => {
                    self.signing_in = None;
                    Event::SignedIn(outcome)
                }
                () = happens(relaying.as_mut(), |relaying| relaying) => {
                    self.relaying = None;
                    Event::Relayed
                }
                event = happens(socket.as_mut(), Socket::next) => {
                    if matches!(event, Event::Closed(..)) {
                        // It ends by itself.
                        self.socket = None;
                    }
                    event
                }
                event = happens(agent.as_mut(), |agent| agent.next(*held)) => {
                    if matches!(event, Event::Exited(..) | Event::NotStarted(_)) {
                        self.agent = None;
                    }
                    event
                }
                () = tokio::time::sleep(LOOK_AGAIN), if *held => continue,
            };
            return event;
        }
    }
}

async fn until(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// What `next` of something gives; waits for ever for what is not there.
async fn happens<'a, T, F>(what: Option<&'a mut T>, next: impl FnOnce(&'a mut T) -> F) -> F::Output
where
    F: Future,
{
    match what {
        Some(what) => next(what).await,
        None => std::future::pending().await,
    }
}

/// Asks AgentRQ over plain HTTP whether it can be connected to.
async fn ask(endpoint: String, token: String) -> Result<Answer, String> {
    let failed = |error: reqwest::Error| http::because(&error.without_url());
    let request = http::asking_client()?
        .get(preflight_url(&endpoint))
        .bearer_auth(token)
        .timeout(PREFLIGHT_TIMEOUT);
    let response = request.send().await.map_err(failed)?;
    let authenticate = response.headers().get("WWW-Authenticate");
    Ok(Answer {
        status: response.status().as_u16(),
        authenticate: authenticate
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned(),
        body: response.text().await.unwrap_or_default(),
    })
}

#[cfg(test)]
mod tests;
