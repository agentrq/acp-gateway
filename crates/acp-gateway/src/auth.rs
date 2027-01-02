//! Signing an agent in and out.
//!
//! An agent names the ways to sign in when it is greeted, and says that one is
//! needed only when a session is asked for. See
//! <https://agentclientprotocol.com/protocol/v1/authentication>.

use std::path::Path;

use serde_json::{Value, json};
use url::Url;

use crate::agent::{Agent, Failure, Terminal, text};
use crate::agent_info::can;
use crate::launch::{self, Launch};
use crate::{http, log, prompt};

/// How much of what an agent says is looked through for a sign-in's address.
const LOOKED_THROUGH: usize = 8 * 1024;
/// How often someone may answer before the gateway gives up.
const ATTEMPTS: usize = 3;

/// What kind of sign-in a method is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// The agent does it itself.
    Agent,
    /// The agent's program, run at a terminal.
    Terminal,
    /// An API key in the agent's environment.
    Key,
}

/// A way to sign in, as the agent describes it.
#[derive(Clone, Debug)]
pub struct Method {
    /// What `--login` takes.
    pub id: String,
    /// What people call it.
    pub name: String,
    description: String,
    kind: Kind,
    said: Value,
}

/// The ways to sign in that an agent named when it was greeted.
pub fn methods(said: &Value) -> Vec<Method> {
    let all = said["authMethods"].as_array().into_iter().flatten();
    all.map(|method| Method {
        id: text(&method["id"]),
        name: text(&method["name"]),
        description: text(&method["description"]),
        kind: match method["type"].as_str() {
            Some("terminal") => Kind::Terminal,
            Some("env_var") => Kind::Key,
            _ => Kind::Agent,
        },
        said: method.clone(),
    })
    .collect()
}

impl Method {
    /// The variables a key goes in, each with a name.
    fn vars(&self) -> Vec<Value> {
        let all = self.said["vars"].as_array().into_iter().flatten();
        all.filter_map(|var| {
            let name = var["name"].as_str().filter(|name| !name.is_empty())?;
            let mut listed = json!({ "name": name });
            if let Some(label) = var["label"].as_str().filter(|label| !label.is_empty()) {
                listed["label"] = label.into();
            }
            // A variable is a secret, and needed, unless the agent says otherwise.
            listed["secret"] = (var["secret"] != false).into();
            listed["optional"] = (var["optional"] == true).into();
            Some(listed)
        })
        .collect()
    }

    fn var_names(&self) -> String {
        let names: Vec<String> = self.vars().iter().map(|var| text(&var["name"])).collect();
        names.join(", ")
    }

    /// The method for a program to read.
    fn listing(&self) -> Value {
        let kind = match self.kind {
            Kind::Agent => "agent",
            Kind::Terminal => "terminal",
            Kind::Key => "env_var",
        };
        let mut listed = json!({
            "id": self.id, "name": self.name, "description": self.description, "type": kind,
        });
        if self.kind == Kind::Key {
            listed["vars"] = self.vars().into();
        }
        if let Some(link) = self.said["link"].as_str().filter(|link| !link.is_empty()) {
            listed["link"] = link.into();
        }
        listed
    }

    fn label(&self) -> String {
        format!("\"{}\" ({})", self.name, self.id)
    }
}

/// The methods for a program to read.
pub fn listing(methods: &[Method]) -> Value {
    methods.iter().map(Method::listing).collect()
}

/// The methods as a numbered list for a person.
pub fn describe(methods: &[Method]) -> String {
    if methods.is_empty() {
        return "The agent advertises no authentication methods — no login is needed.".into();
    }
    let lines = methods.iter().enumerate().map(|(at, method)| {
        let kind = match method.kind {
            Kind::Agent => String::new(),
            Kind::Terminal => " [terminal login]".into(),
            Kind::Key => format!(" [API key: {}]", method.var_names()),
        };
        let description = if method.description.is_empty() {
            String::new()
        } else {
            format!(" — {}", method.description)
        };
        let (number, name, id) = (at + 1, &method.name, &method.id);
        format!("  {number}. {name} ({id}){kind}{description}")
    });
    lines.collect::<Vec<_>>().join("\n")
}

/// Whether the agent can be signed out.
pub fn can_sign_out(said: &Value) -> bool {
    can(&said["agentCapabilities"]["auth"]["logout"])
}

/// Signs the agent out, if it can be.
pub async fn sign_out(agent: &Agent) -> Result<(), Failure> {
    if !can_sign_out(&agent.said) {
        log::say("[auth] The agent does not support logout.");
        return Ok(());
    }
    agent.ask("logout", json!({})).await?;
    log::say("[auth] Logged out.");
    Ok(())
}

/// How a sign-in is done.
#[derive(Clone, Copy, Debug)]
pub struct SignIn<'a> {
    /// How the agent is started: some sign-ins are its program, run differently.
    pub launch: &'a Launch,
    /// The method the person named.
    pub method: Option<&'a str>,
    /// Whether someone is at the terminal.
    pub interactive: bool,
}

/// Signs the agent in, and makes sure that it is.
pub async fn sign_in(sign_in: SignIn<'_>) -> Result<(), String> {
    let terminal = Terminal {
        interactive: sign_in.interactive,
        offered: sign_in.interactive,
    };
    let agent = Agent::start(sign_in.launch, "login", terminal).await?;
    let done = sign_in.run(&agent).await;
    // The agent that signed in goes first, so that the check starts afresh.
    agent.end().await;
    sign_in.check(done?.as_deref()).await
}

impl SignIn<'_> {
    /// Signs the agent in, and returns what with: nothing when it knows no way.
    pub async fn run(&self, agent: &Agent) -> Result<Option<String>, String> {
        let methods = methods(&agent.said);
        if methods.is_empty() {
            log::say("[auth] The agent advertises no login methods.");
            return Ok(None);
        }
        let method = self.choose(&methods).await?;
        self.carry_out(agent, method).await?;
        // Only a session the agent accepts says that it worked.
        let label = method.label();
        log::debug(|| format!("[auth] Sign-in with {label} finished."));
        Ok(Some(label))
    }

    /// The method the person named or picks. With nobody there it is one the
    /// agent does by itself.
    async fn choose<'m>(&self, methods: &'m [Method]) -> Result<&'m Method, String> {
        if let Some(id) = self.method {
            return methods
                .iter()
                .find(|method| method.id == id)
                .ok_or_else(|| {
                    format!(
                        "Unknown authentication method \"{id}\". Available:\n{}",
                        describe(methods)
                    )
                });
        }
        let method = if self.interactive {
            pick(methods).await
        } else {
            methods.iter().find(|method| method.kind == Kind::Agent)
        };
        method.ok_or_else(|| {
            format!(
                "No usable authentication method. Available:\n{}\nTerminal logins need an interactive terminal; re-run acp-gateway from one, or pass --auth-method <id>.",
                describe(methods)
            )
        })
    }

    async fn carry_out(&self, agent: &Agent, method: &Method) -> Result<(), String> {
        match method.kind {
            Kind::Key => {
                let names = method.var_names();
                let names = if names.is_empty() {
                    "its variables"
                } else {
                    &names
                };
                Err(format!(
                    "{} is an API key: set {names} in the agent's environment, then start it again.",
                    method.label()
                ))
            }
            Kind::Terminal => {
                let mut launch = self.launch.clone();
                let args = method.said["args"].as_array().into_iter().flatten();
                launch.command.extend(args.map(text));
                let env = method.said["env"].as_object().into_iter().flatten();
                launch
                    .env
                    .extend(env.map(|(name, value)| (name.clone(), text(value))));
                at_terminal(&method.id, &launch).await
            }
            Kind::Agent => {
                // Some methods only tell the person to run a command first, and
                // sign nobody in by themselves.
                if let Some(command) = login_command(&method.description) {
                    self.run_command(&command).await?;
                }
                self.authenticate(agent, method).await
            }
        }
    }

    /// Runs the sign-in command an agent names, if someone is there to follow
    /// it and it is this agent's. Returns whether it ran.
    async fn run_command(&self, command: &[String]) -> Result<bool, String> {
        let Some(launch) = login_launch(command, self.launch).filter(|_| self.interactive) else {
            return Ok(false);
        };
        at_terminal(&command.join(" "), &launch).await?;
        Ok(true)
    }

    /// Has the agent sign in, showing what it says meanwhile: that may be the
    /// only place that says where to.
    async fn authenticate(&self, agent: &Agent, method: &Method) -> Result<(), String> {
        let mut listening = agent.listen();
        let relay = async {
            let mut said = Vec::new();
            while let Some(more) = listening.said.recv().await {
                said.extend(more);
                let over = said.len().saturating_sub(LOOKED_THROUGH);
                said.drain(..over);
                // Only whole lines: half an address may name another port.
                let whole = said.iter().rposition(|&byte| byte == b'\n').unwrap_or(0);
                let redirect = loopback_redirect(&String::from_utf8_lossy(&said[..whole]));
                if let Some(redirect) = redirect.filter(|_| self.interactive) {
                    relay(&redirect).await;
                    break;
                }
            }
            std::future::pending::<()>().await;
        };
        let answer = agent.ask("authenticate", json!({ "methodId": method.id }));
        tokio::select! {
            answer = answer => answer.map(drop).map_err(String::from),
            () = relay => unreachable!("the relay never ends"),
        }
    }

    /// Asks for a session, and signs in first if the agent refuses without.
    pub async fn session(&self, agent: &Agent, folder: &Path) -> Result<Value, String> {
        match agent.session(folder).await {
            Err(failure) if failure.wants_sign_in() => {}
            other => return Ok(other?),
        }
        log::say("[auth] Agent requires authentication before a session can start.");
        let method = self.run(agent).await?;
        let session = match agent.session(folder).await {
            Ok(session) => session,
            Err(again) => {
                let command = login_command(&again.to_string()).unwrap_or_default();
                if !self.run_command(&command).await? {
                    return Err(again.into());
                }
                agent.session(folder).await?
            }
        };
        announce(method.as_deref());
        Ok(session)
    }

    /// Checks that a sign-in worked: a new agent, started as tasks will start
    /// it, has to accept a session. One that says it worked and signed nobody
    /// in shows here, not at the first task.
    pub async fn check(&self, method: Option<&str>) -> Result<(), String> {
        log::say("[auth] Checking that the agent accepts the login (starting a session)...");
        let Some(refusal) = self.refusal().await? else {
            announce(method);
            return Ok(());
        };
        let command = login_command(&refusal).unwrap_or_default();
        let refusal = if self.run_command(&command).await? {
            self.refusal().await?
        } else {
            Some(refusal)
        };
        let Some(refusal) = refusal else {
            announce(method);
            return Ok(());
        };
        let advice = if command.is_empty() || self.interactive {
            String::new()
        } else {
            format!(
                ". Run \"{}\" for this agent in a terminal, or this --login from one.",
                command.join(" ")
            )
        };
        Err(format!(
            "The agent still refuses to start a session after the login: {refusal}{advice}"
        ))
    }

    /// Why a new agent wants a sign-in, if it does.
    async fn refusal(&self) -> Result<Option<String>, String> {
        let folder = EmptyFolder::new()?;
        let terminal = Terminal {
            interactive: self.interactive,
            offered: self.interactive,
        };
        let agent = Agent::start(&folder.launch(self.launch), "login check", terminal).await?;
        let session = agent.session(folder.path()).await;
        agent.end().await;
        match session {
            Ok(_) => Ok(None),
            Err(failure) if failure.wants_sign_in() => Ok(Some(failure.to_string())),
            Err(failure) => Err(failure.into()),
        }
    }
}

fn announce(method: Option<&str>) {
    let with = method.map_or_else(String::new, |label| format!(" with {label}"));
    log::say(&format!(
        "[auth] Logged in{with}: the agent accepts a session."
    ));
}

/// A new, empty folder to run an agent in. In the workspace's own it would find
/// the workspace's MCP servers, connect to them, and be taken for its agent.
pub struct EmptyFolder(std::path::PathBuf);

impl EmptyFolder {
    /// Makes one.
    pub fn new() -> Result<Self, String> {
        let name = format!(
            "acp-gateway-list-models-{}-{:x}",
            std::process::id(),
            std::time::UNIX_EPOCH
                .elapsed()
                .unwrap_or_default()
                .as_nanos()
        );
        // Of this person alone, where the system has such a folder.
        let own = std::env::var_os("XDG_RUNTIME_DIR").map(std::path::PathBuf::from);
        let own = own.filter(|folder| cfg!(unix) && folder.is_absolute() && folder.is_dir());
        let folder = own.unwrap_or_else(std::env::temp_dir).join(name);
        let made = make_private(&folder);
        made.map_err(|error| format!("Could not make {}: {error}", folder.display()))?;
        Ok(Self(folder))
    }

    /// Where it is.
    pub fn path(&self) -> &Path {
        &self.0
    }

    /// The agent, started in it. Cursor refuses a folder nobody trusted, and
    /// nobody can have trusted this one. Never for a workspace: that trust is
    /// the person's to give.
    pub fn launch(&self, launch: &Launch) -> Launch {
        let mut launch = launch.clone();
        // A path to the program goes from the folder it is started in.
        if let Some(program) = launch.command.first_mut()
            && Path::new(program).components().count() > 1
        {
            let from_here = launch.folder.join(&*program);
            *program = from_here.to_string_lossy().into_owned();
        }
        launch.folder.clone_from(&self.0);
        let program = launch.command.first().map(|command| {
            // The registry's command for Windows has backslashes.
            let name = command.rsplit(['/', '\\']).next().unwrap_or_default();
            name.to_lowercase()
        });
        if matches!(
            program.as_deref(),
            Some("cursor-agent" | "cursor-agent.cmd" | "cursor-agent.exe")
        ) {
            launch.command.insert(1, "--trust".into());
        }
        launch
    }
}

impl Drop for EmptyFolder {
    fn drop(&mut self) {
        // On Windows it cannot go while the agent is still in it. A stray
        // empty folder is not worth failing over.
        let _stays = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(unix)]
fn make_private(folder: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt as _;
    std::fs::DirBuilder::new().mode(0o700).create(folder)
}

/// A person's temporary folder is their own on Windows.
#[cfg(not(unix))]
fn make_private(folder: &Path) -> std::io::Result<()> {
    std::fs::create_dir(folder)
}

/// Runs the agent's program for the person to sign in with, at their terminal.
async fn at_terminal(name: &str, launch: &Launch) -> Result<(), String> {
    log::say(&format!(
        "[auth] Running terminal login: {}\n[auth] Complete the login in your terminal; the gateway resumes when it exits.",
        launch.command.join(" ")
    ));
    let _as_it_was = prompt::hand_over().await;
    let ended = launch.at_terminal().await;
    let status =
        ended.map_err(|error| format!("Terminal login \"{name}\" failed to start: {error}"))?;
    if status.success() {
        return Ok(());
    }
    Err(format!(
        "Terminal login \"{name}\" failed ({status}). If it showed a code or a link, it may have expired before it was approved: run the same --login again and approve it within a few minutes."
    ))
}

/// Asks the person which method to use. One alone needs no question, and an
/// empty answer takes the first.
async fn pick(methods: &[Method]) -> Option<&Method> {
    if let [only] = methods {
        return Some(only);
    }
    log::say(&format!(
        "\n[auth] The agent requires a login. Available methods:\n{}",
        describe(methods)
    ));
    let question = format!("[auth] Choose a method [1-{}, default 1]: ", methods.len());
    for _ in 0..ATTEMPTS {
        let answer = prompt::ask(&question).await?;
        let answer = answer.trim();
        if answer.is_empty() {
            return methods.first();
        }
        let number = answer.parse().ok().and_then(|at: usize| at.checked_sub(1));
        let numbered = number.and_then(|at| methods.get(at));
        let named = || methods.iter().find(|method| method.id == answer);
        if let Some(method) = numbered.or_else(named) {
            return Some(method);
        }
        log::say(&format!(
            "[auth] \"{answer}\" is not one of the listed methods."
        ));
    }
    None
}

/// The address on this machine that a sign-in an agent shows sends the browser
/// back to. A browser on another computer is sent to its own, where nobody
/// listens, and the sign-in waits until it gives up.
pub(crate) fn loopback_redirect(said: &str) -> Option<Url> {
    let ends = |c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>');
    said.split(ends).find_map(|word| {
        let start = [word.find("http://"), word.find("https://")];
        let start = start.into_iter().flatten().min()?;
        let page = Url::parse(&word[start..]).ok()?;
        let (_, redirect) = page
            .query_pairs()
            .find(|(name, _)| name == "redirect_uri")?;
        let redirect = Url::parse(&redirect).ok()?;
        let here = ["127.0.0.1", "localhost", "[::1]"];
        (redirect.scheme() == "http" && here.contains(&redirect.host_str()?)).then_some(redirect)
    })
}

/// What to ask the agent's server for, from the address the person pasted. The
/// server answers once, so what is not the sign-in's answer is not passed on.
/// Only the question is taken from what was pasted: it goes nowhere else.
fn to_deliver(answer: &str, redirect: &Url) -> Option<Url> {
    let pasted = redirect.join(answer.trim()).ok()?;
    let answers = pasted
        .query_pairs()
        .any(|(name, _)| name == "code" || name == "error");
    let same = pasted.host_str() == redirect.host_str()
        && pasted.port_or_known_default() == redirect.port_or_known_default()
        && pasted.path() == redirect.path();
    (same && answers).then(|| {
        let mut deliver = redirect.clone();
        deliver.set_query(pasted.query());
        deliver
    })
}

/// Asks the person for the browser's last address, where the browser is on
/// another computer and could not come back to `redirect`.
pub(crate) async fn pasted(tag: &str, redirect: &Url) -> Option<Url> {
    let server = server(redirect);
    log::say(&format!(
        "[{tag}] Signing in from a browser on another computer? Its last page, on {server}, will not load there. Copy that page's address from the address bar and paste it here."
    ));
    for _ in 0..ATTEMPTS {
        let question = format!("[{tag}] Address the browser ended up on: ");
        let answer = prompt::ask(&question).await?;
        let Some(url) = to_deliver(&answer, redirect) else {
            log::say(&format!(
                "[{tag}] That is not an address on {server}{} with a code in it.",
                redirect.path()
            ));
            continue;
        };
        return Some(url);
    }
    None
}

/// Takes the browser's last address from the person to the agent, as a browser
/// on this machine would have.
pub(crate) async fn relay(redirect: &Url) {
    let Some(url) = pasted("auth", redirect).await else {
        return;
    };
    let server = server(redirect);
    log::say(&match http::knock(url).await {
        Ok(()) => "[auth] Handed the sign-in to the agent; waiting for it to finish.".into(),
        Err(why) => format!(
            "[auth] Could not reach the agent at {server} ({why}); its login may have timed out already."
        ),
    });
}

/// The host and port of `url`.
fn server(url: &Url) -> String {
    let host = url.host_str().unwrap_or_default();
    let port = url
        .port()
        .map_or_else(String::new, |port| format!(":{port}"));
    format!("{host}{port}")
}

/// The command an agent tells people to sign in with, as in "Please run `x
/// login`". Only one that signs in counts: nothing else is ever run.
fn login_command(said: &str) -> Option<Vec<String>> {
    let quote = |c: char| matches!(c, '`' | '\'' | '"');
    let lower = said.to_ascii_lowercase();
    lower.match_indices("run").find_map(|(at, _)| {
        let inside = said[..at].chars().next_back();
        if inside.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_') {
            return None;
        }
        let after = &said[at + "run".len()..];
        let quoted = after.trim_start();
        let quoted = quoted
            .strip_prefix(quote)
            .filter(|_| quoted.len() < after.len())?;
        let (command, _) = quoted.split_once(quote)?;
        let words: Vec<String> = command.split_whitespace().map(str::to_owned).collect();
        let signs_in = |word: &String| {
            let word = word.to_ascii_lowercase();
            matches!(&*word, "login" | "auth" | "signin" | "sign-in")
        };
        words.iter().skip(1).any(signs_in).then_some(words)
    })
}

/// How to run an agent's own sign-in command: from the package the agent comes
/// from, as the agent's program, or as one beside it. Nothing for a command
/// that is not this agent's.
fn login_launch(command: &[String], launch: &Launch) -> Option<Launch> {
    let (program, rest) = command.split_first()?;
    let (started, args) = launch.command.split_first()?;
    let path = Path::new(started);
    let name = path.file_name()?.to_string_lossy();
    let ending = name.rfind('.').filter(|&at| {
        let ending = name[at..].to_lowercase();
        matches!(&*ending, ".exe" | ".cmd" | ".bat")
    });
    let name = &name[..ending.unwrap_or(name.len())];
    let run = |words: Vec<String>| {
        Some(Launch {
            command: [words, rest.to_vec()].concat(),
            ..launch.clone()
        })
    };
    if matches!(name, "npx" | "uvx") {
        let package = args.iter().find(|arg| !arg.starts_with('-'))?;
        let options: &[&str] = if name == "npx" {
            &["-y", "-p"]
        } else {
            &["--from"]
        };
        let options = options.iter().map(|&option| option.to_owned());
        let tail = [package.clone(), program.clone()];
        return run([started.clone()]
            .into_iter()
            .chain(options)
            .chain(tail)
            .collect());
    }
    if name == program || name.ends_with(&format!("-{program}")) {
        return run(vec![started.clone()]);
    }
    let beside = launch::beside(path, program).filter(|_| path.is_absolute())?;
    run(vec![beside.to_string_lossy().into_owned()])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(text: &str) -> Vec<String> {
        text.split_whitespace().map(str::to_owned).collect()
    }

    #[test]
    fn a_command_to_sign_in_with_is_found() {
        for (said, command) in [
            ("Please run `auggie login`", "auggie login"),
            ("Run 'agent login' first", "agent login"),
            ("RUN  \"kilo auth x\".", "kilo auth x"),
            (
                "then run `tool --fast`, or run `tool Sign-In`",
                "tool Sign-In",
            ),
            ("run `login`", ""),
            ("run `rm -rf /`", ""),
            ("rerun `x login`", ""),
            ("run`x login`", ""),
            ("run `x login", ""),
            ("é run é `x login`", ""),
            ("", ""),
        ] {
            let found = login_command(said).unwrap_or_default().join(" ");
            assert_eq!(found, command, "{said}");
        }
    }

    #[test]
    fn a_command_runs_as_the_agent_does() {
        let temp = tempfile::TempDir::new().unwrap();
        // Windows looks for the endings as its own list spells them.
        let ending = if cfg!(windows) { ".EXE" } else { "" };
        let [agent, tool] = ["agent", "tool"].map(|name| {
            let file = temp.path().join(format!("{name}{ending}"));
            std::fs::write(&file, "").unwrap();
            file.to_str().unwrap().to_owned()
        });
        for (launched, command, run) in [
            (
                "npx -y @kilo/cli@1 acp",
                "kilo auth login",
                Some("npx -y -p @kilo/cli@1 kilo auth login"),
            ),
            (
                "/bin/npx.CMD pkg",
                "kilo login",
                Some("/bin/npx.CMD -y -p pkg kilo login"),
            ),
            (
                "uvx pkg@2 --acp",
                "x login",
                Some("uvx --from pkg@2 x login"),
            ),
            ("npx -y", "kilo login", None),
            (
                "./cursor-agent acp",
                "agent login",
                Some("./cursor-agent login"),
            ),
            ("auggie --acp", "auggie login", Some("auggie login")),
            ("auggie.exe --acp", "auggie login", Some("auggie.exe login")),
            ("other --acp", "auggie login", None),
            ("", "auggie login", None),
            (&agent, "tool login", Some(&format!("{tool} login"))),
            (&agent, "gone login", None),
        ] {
            let launch = Launch {
                command: words(launched),
                ..Launch::default()
            };
            let run_as = login_launch(&words(command), &launch);
            let run_as = run_as.map(|launch| launch.command.join(" "));
            assert_eq!(run_as.as_deref(), run, "{launched}: {command}");
        }
        assert!(login_launch(&[], &Launch::default()).is_none());
    }

    #[test]
    fn a_sign_in_that_comes_back_here_is_noticed() {
        let to = |redirect: &str| format!("open \"https://a.b/c?x=1&redirect_uri={redirect}\" now");
        for (said, found) in [
            (
                to("http%3A%2F%2F127.0.0.1%3A80%2Fcb"),
                "http://127.0.0.1/cb",
            ),
            (to("http://localhost:7/"), "http://localhost:7/"),
            (to("http://[::1]:7/cb"), "http://[::1]:7/cb"),
            (to("https://localhost:7/"), ""),
            (to("http://example.com/"), ""),
            (to("nonsense"), ""),
            (
                format!("see https:// and https://x.y {}", to("http://localhost:1/")),
                "http://localhost:1/",
            ),
            ("nothing here".into(), ""),
        ] {
            let found_at = loopback_redirect(&said).map(String::from);
            assert_eq!(found_at.unwrap_or_default(), found, "{said}");
        }
    }

    #[test]
    fn only_the_answer_of_this_sign_in_is_passed_on() {
        let redirect = Url::parse("http://127.0.0.1:7/cb?keep=no").unwrap();
        for (pasted, delivered) in [
            (
                " http://127.0.0.1:7/cb?code=1&state=2#x \n",
                "http://127.0.0.1:7/cb?code=1&state=2",
            ),
            ("/cb?error=denied", "http://127.0.0.1:7/cb?error=denied"),
            (
                "https://127.0.0.1:7/cb?code=1",
                "http://127.0.0.1:7/cb?code=1",
            ),
            ("http://127.0.0.1:7/cb?state=2", ""),
            ("http://127.0.0.1:8/cb?code=1", ""),
            ("http://127.0.0.1:7/other?code=1", ""),
            ("http://evil.example/cb?code=1", ""),
            ("http://[", ""),
        ] {
            let url = to_deliver(pasted, &redirect).map(String::from);
            assert_eq!(url.unwrap_or_default(), delivered, "{pasted}");
        }
    }

    #[test]
    fn only_cursor_is_told_to_trust_the_empty_folder() {
        let folder = EmptyFolder::new().unwrap();
        for (command, run) in [
            ("./cursor-agent acp", "./cursor-agent --trust acp"),
            (
                r"C:\x\Cursor-Agent.CMD acp",
                r"C:\x\Cursor-Agent.CMD --trust acp",
            ),
            ("my-cursor-agent acp", "my-cursor-agent acp"),
        ] {
            let launch = Launch {
                command: words(command),
                folder: "/here".into(),
                ..Launch::default()
            };
            let launch = folder.launch(&launch);
            let run = run.replace(
                "./",
                &format!("{}", Path::new("/here").join("./").display()),
            );
            assert_eq!(launch.command.join(" "), run);
            assert_eq!(launch.folder, folder.path());
        }
        let path = folder.path().to_owned();
        assert!(path.is_dir());
        drop(folder);
        assert!(!path.exists());
    }

    #[test]
    fn a_key_says_which_variables_it_goes_in() {
        let said = json!({ "authMethods": [
            { "id": "k", "type": "env_var", "vars": [null, { "name": "" }, { "label": "x" }, { "name": "A", "label": "" }] },
            { "id": "odd", "type": "new", "link": "" },
            { "id": "odder", "link": 5 },
        ] });
        let all = methods(&said);
        assert_eq!(
            all[0].vars(),
            [json!({ "name": "A", "secret": true, "optional": false })]
        );
        assert_eq!(
            all[1].listing(),
            json!({ "id": "odd", "name": "", "description": "", "type": "agent" })
        );
        assert_eq!(all[2].listing().get("link"), None);
    }
}
