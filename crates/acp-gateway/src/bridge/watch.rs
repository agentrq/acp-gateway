//! What the person at the terminal is told while the agent signs in, opens a
//! session or runs a tool.

use std::time::{Duration, Instant};

use url::Url;

use super::{Action, Bridge};
use crate::auth::loopback_redirect;
use crate::json::Object;
use crate::rpc::Id;

/// How long a session may take to open before that is mentioned.
const STALLED: Duration = Duration::from_secs(15);
/// How much is kept of what the agent says on stderr while one opens.
const STDERR_KEPT: usize = 8 * 1024;
const TITLES_KEPT: usize = 1024;

/// What is going on that the person may have to help with.
#[derive(Debug, Default)]
pub(super) struct Watch {
    /// AgentRQ's `authenticate` requests: the method of each.
    signing_in: Vec<(Id, String)>,
    opening: Vec<Opening>,
    /// What the agent said on stderr while a session opens, in case that fails.
    unshown: Vec<u8>,
    /// Whether that took so long that stderr is shown as it comes.
    showing: bool,
    /// The line the agent has not finished on stderr, which may name a sign-in.
    heard: Vec<u8>,
    browser: Option<Browser>,
    /// What the agent called its latest tool calls, newest last.
    titles: Vec<(String, String)>,
}

/// A sign-in in a browser that the agent waits for.
#[derive(Debug)]
struct Browser {
    /// Where the browser is sent back to, on this machine.
    redirect: Url,
    /// The requests that were open meanwhile: it is over with the last of
    /// them. AgentRQ may have forgotten them, with the connection they came on.
    requests: Vec<Id>,
    question: Question,
}

/// The question for the address the browser ended up on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Question {
    Asked,
    /// It was answered, or the person gave up.
    Over,
    /// Nobody is here to answer it.
    Impossible,
}

/// A request to open a session.
#[derive(Debug)]
struct Opening {
    id: Id,
    method: String,
    since: Instant,
    stalled: bool,
    said_something: bool,
}

impl Watch {
    pub(super) fn deadline(&self) -> Option<Instant> {
        let waiting = self.opening.iter().filter(|opening| !opening.stalled);
        waiting.map(|opening| opening.since + STALLED).min()
    }

    fn take_opening(&mut self, id: &Id) -> Option<Opening> {
        let at = self.opening.iter().position(|opening| opening.id == *id)?;
        Some(self.opening.remove(at))
    }

    /// Remembers what a tool call is called, as a permission request may not say.
    pub(super) fn note_title(&mut self, update: &Object<'_>) {
        let (Some(call), Some(title)) = (update.text("toolCallId"), update.text("title")) else {
            return;
        };
        if title.is_empty() {
            return;
        }
        self.titles.retain(|(id, _)| *id != call);
        if self.titles.len() >= TITLES_KEPT {
            self.titles.remove(0);
        }
        self.titles.push((call, title));
    }
}

/// What an error says: its message, or else its code.
pub(super) fn error_text(error: &Object<'_>) -> String {
    let code = || error.get("code").map(str::to_owned);
    error
        .text("message")
        .or_else(code)
        .unwrap_or_else(|| "unknown".into())
}

/// Keeps the end of what was said.
fn trim(kept: &mut Vec<u8>) {
    let over = kept.len().saturating_sub(STDERR_KEPT);
    kept.drain(..over);
}

impl Bridge {
    /// Forgets what is under way. The tool calls keep their titles.
    pub(super) fn stop_watching(&mut self) {
        self.talk.watch.signing_in.clear();
        self.talk.watch.opening.clear();
        self.tidy_watch();
    }

    /// Forgets what was only kept for what is now over.
    fn tidy_watch(&mut self) {
        let watch = &mut self.talk.watch;
        if !watch.opening.is_empty() {
            return;
        }
        watch.unshown.clear();
        watch.showing = false;
        if watch.signing_in.is_empty() {
            watch.heard.clear();
        }
    }

    /// Takes back the question for the browser's address, if it is asked.
    pub(super) fn stop_relaying(&mut self) {
        let browser = self.talk.watch.browser.take();
        if browser.is_some_and(|browser| browser.question == Question::Asked) {
            self.actions.push(Action::StopRelaying);
        }
    }

    /// The question is over. The agent may show its page again.
    pub(super) fn relayed(&mut self) {
        if let Some(browser) = &mut self.talk.watch.browser {
            browser.question = Question::Over;
        }
    }

    /// This request came while the agent may wait for a browser.
    fn browser_for(&mut self, id: &Id) {
        if let Some(browser) = &mut self.talk.watch.browser {
            browser.requests.push(id.clone());
        }
    }

    /// This request is over, and with the last of them the browser's sign-in.
    fn browser_done(&mut self, id: &Id) {
        if let Some(browser) = &mut self.talk.watch.browser {
            browser.requests.retain(|request| request != id);
            if browser.requests.is_empty() {
                self.stop_relaying();
            }
        }
    }

    /// Looks for a sign-in in a browser in what the agent says while it signs
    /// in or opens a session.
    fn watch_for_browser(&mut self, bytes: &[u8]) {
        let watch = &mut self.talk.watch;
        let asked_to = !watch.signing_in.is_empty();
        if !asked_to && watch.opening.is_empty() && watch.browser.is_none() {
            return;
        }
        watch.heard.extend_from_slice(bytes);
        let whole = watch.heard.iter().rposition(|&byte| byte == b'\n');
        let lines: Vec<u8> = watch.heard.drain(..whole.map_or(0, |at| at + 1)).collect();
        trim(&mut watch.heard);
        let lines = String::from_utf8_lossy(&lines);
        // The latest is the one that is waited for.
        let Some(redirect) = lines.lines().rev().find_map(loopback_redirect) else {
            return;
        };
        let known = watch
            .browser
            .as_ref()
            .filter(|browser| browser.redirect == redirect && browser.question != Question::Over);
        let question = known.map(|browser| browser.question);
        let here =
            question.map_or_else(self.settings.interactive, |known| known == Question::Asked);
        if question.is_none() {
            let earlier = watch.browser.take().map(|browser| browser.requests);
            let requests = earlier.unwrap_or_else(|| {
                let signing_in = watch.signing_in.iter().map(|(id, _)| id);
                let opening = watch.opening.iter().map(|opening| &opening.id);
                signing_in.chain(opening).cloned().collect()
            });
            watch.browser = Some(Browser {
                redirect: redirect.clone(),
                requests,
                question: if here {
                    Question::Asked
                } else {
                    Question::Impossible
                },
            });
        }
        // A page that goes back to the same place may still be a new one.
        let seen = question.is_some() && (self.verbose || watch.showing);
        if !asked_to && !seen {
            // AgentRQ did not ask for it, so nobody knows yet.
            watch.showing = !watch.opening.is_empty();
            self.show_kept();
            self.say_everywhere(if here {
                "[auth] The agent started browser sign-in during session setup; waiting for sign-in..."
            } else {
                "[auth] The agent started browser sign-in during session setup, but no interactive terminal is attached; run `acp-gateway --login` to re-authenticate."
            }.into());
        }
        if here && question.is_none() {
            self.actions.push(Action::Relay(redirect));
        }
    }

    pub(super) fn watch_sign_in(&mut self, id: &Id, method: Option<String>) {
        let method = method
            .filter(|method| !method.is_empty())
            .unwrap_or_else(|| "default".into());
        self.say(format!(
            "[auth] The agent requires authentication ({method}); waiting for sign-in..."
        ));
        self.talk.watch.signing_in.push((id.clone(), method));
        self.browser_for(id);
    }

    pub(super) fn watch_opening(&mut self, id: &Id, method: &str) {
        self.talk.watch.opening.push(Opening {
            id: id.clone(),
            method: method.to_owned(),
            since: self.now.steady,
            stalled: false,
            said_something: false,
        });
        self.browser_for(id);
    }

    /// The agent answered a request, with this error if it failed.
    pub(super) fn watched_answered(&mut self, id: &Id, error: Option<&Object<'_>>) {
        self.browser_done(id);
        let watch = &mut self.talk.watch;
        if let Some(at) = watch.signing_in.iter().position(|(asked, _)| asked == id) {
            let (_, method) = watch.signing_in.remove(at);
            if error.is_none() {
                self.stop_relaying();
            }
            self.say(match error {
                Some(error) => format!(
                    "[auth] Authentication failed ({method}): {}",
                    error_text(error)
                ),
                None => format!("[auth] Logged in with \"{method}\"."),
            });
            self.tidy_watch();
        }
        let Some(opening) = self.talk.watch.take_opening(id) else {
            return;
        };
        let method = opening.method;
        if let Some(error) = error {
            self.show_kept();
            self.say_everywhere(format!(
                "[acp-gateway] {method} failed: {}",
                error_text(error)
            ));
        } else if opening.stalled {
            let seconds = self.seconds_since(opening.since);
            self.say(format!(
                "[acp-gateway] {method} completed after {seconds} s."
            ));
        }
        self.tidy_watch();
    }

    /// AgentRQ took a request back.
    pub(super) fn watched_cancelled(&mut self, id: &Id) {
        self.browser_done(id);
        let watch = &mut self.talk.watch;
        watch.signing_in.retain(|(asked, _)| asked != id);
        if let Some(opening) = self.talk.watch.take_opening(id) {
            self.show_kept();
            self.say_everywhere(format!(
                "[acp-gateway] {} was cancelled while waiting on the agent.",
                opening.method
            ));
        }
        self.tidy_watch();
    }

    pub(super) fn warn_of_stalls(&mut self) {
        let now = self.now.steady;
        let mut stalled = Vec::new();
        let watch = &mut self.talk.watch;
        for opening in &mut watch.opening {
            if !opening.stalled && opening.since + STALLED <= now {
                opening.stalled = true;
                let hint = if watch.browser.is_some() {
                    " (waiting for browser sign-in)."
                } else if opening.said_something {
                    "."
                } else {
                    " (no output on stderr; if the agent is stuck on login, run `acp-gateway --login` or pass --verbose)."
                };
                stalled.push((opening.method.clone(), opening.since, hint));
            }
        }
        for (method, since, hint) in stalled {
            self.talk.watch.showing = true;
            self.show_kept();
            let seconds = self.seconds_since(since);
            self.say_everywhere(format!(
                "[acp-gateway] {method} is still waiting on the agent after {seconds} s{hint}"
            ));
        }
    }

    fn seconds_since(&self, since: Instant) -> u64 {
        let waited = self.now.steady.saturating_duration_since(since);
        (waited + Duration::from_millis(500)).as_secs().max(1)
    }

    /// Shows what the agent says on stderr, or keeps it while that may be needed.
    pub(super) fn watch_stderr(&mut self, bytes: &[u8]) {
        let verbose = self.verbose;
        let watch = &mut self.talk.watch;
        for opening in &mut watch.opening {
            opening.said_something = true;
        }
        if verbose || watch.showing || !watch.signing_in.is_empty() {
            self.actions.push(Action::Show(bytes.to_vec()));
        } else if !watch.opening.is_empty() || watch.browser.is_some() {
            watch.unshown.extend_from_slice(bytes);
        }
        // It shows all that was kept, so only the rest is cut.
        self.watch_for_browser(bytes);
        trim(&mut self.talk.watch.unshown);
    }

    fn show_kept(&mut self) {
        let mut kept = std::mem::take(&mut self.talk.watch.unshown);
        if kept.is_empty() {
            return;
        }
        let text = String::from_utf8_lossy(&kept).into_owned();
        let lines: Vec<_> = text.lines().filter(|line| !line.is_empty()).collect();
        if !lines.is_empty() {
            self.control("stderr", serde_json::json!({ "lines": lines }));
        }
        if !kept.ends_with(b"\n") {
            kept.push(b'\n');
        }
        self.actions.push(Action::Show(kept));
    }

    /// Tells the person here that the agent waits for one in AgentRQ.
    pub(super) fn note_request(&mut self, method: &str, params: &Object<'_>) {
        let text =
            |object: &Object<'_>, name: &str| object.text(name).filter(|text| !text.is_empty());
        if method == "session/request_permission" {
            let call = params.object("toolCall").unwrap_or_default();
            let id = call.text("toolCallId");
            let known = || {
                let titles = &self.talk.watch.titles;
                let known = titles.iter().find(|(call, _)| Some(call) == id.as_ref());
                known.map(|(_, title)| title.clone())
            };
            let title = text(&call, "title")
                .or_else(|| text(&call, "name"))
                .or_else(known)
                .unwrap_or_else(|| "Unknown Tool".into());
            let id = id.filter(|id| !id.is_empty());
            let id = id.map_or_else(String::new, |id| format!(" (ID: {id})"));
            self.say(format!("🔐 ACP Permission requested: {title}{id}"));
            self.say("⌛ Waiting for human approval in the agentrq dashboard...".into());
        } else if method == "elicitation/create" {
            let mode = params.text("mode").unwrap_or_else(|| "form".into());
            let message = params.text("message").unwrap_or_default();
            self.say(format!(
                "[acp] Elicitation requested (mode={mode}): {message}"
            ));
        }
    }
}
