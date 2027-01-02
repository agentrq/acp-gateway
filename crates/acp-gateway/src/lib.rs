//! Bridges an ACP agent to an `AgentRQ` workspace.
//!
//! The agent's ACP messages go to `AgentRQ` over a WebSocket, and `AgentRQ`'s to
//! the agent. The gateway itself reads as little of them as it can.

pub mod agent;
pub mod agent_info;
pub mod ask;
pub mod auth;
pub mod bridge;
pub mod commands;
pub mod config;
pub mod control;
mod courier;
pub mod endpoint;
pub mod http;
pub mod install;
pub mod json;
pub mod launch;
pub mod lines;
pub mod log;
pub mod logins;
pub mod mcp_bridge;
pub mod mcp_login;
pub mod models;
mod names;
mod npx;
pub mod options;
mod process;
mod progress;
mod prompt;
pub mod registry;
pub mod replay;
pub mod rpc;
pub mod run;
pub mod servers;
mod signals;
pub mod sse;

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use crate::launch::Launch;
use crate::options::{Command, Options};
use crate::registry::Registry;
pub use crate::signals::Exit;
use crate::signals::Signals;

/// The npm package's own description, which has the name and version the
/// gateway gives itself.
static PACKAGE: LazyLock<serde_json::Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../../package.json")).unwrap_or_default()
});

/// What the gateway calls itself.
pub fn name() -> &'static str {
    PACKAGE["name"].as_str().unwrap_or_default()
}

/// The gateway's version.
pub fn version() -> &'static str {
    // A release is built with the version its tag names.
    option_env!("ACP_GATEWAY_VERSION")
        .or_else(|| PACKAGE["version"].as_str())
        .unwrap_or_default()
}

/// The full help.
pub fn help() -> String {
    format!(
        "acp-gateway {} — bridges an ACP agent to an agentrq workspace.\n{}",
        version(),
        include_str!("help.txt").trim_end()
    )
}

/// Does what the command line asks, and returns how to exit.
pub async fn main(args: Vec<String>) -> Exit {
    signals::know_the_script();
    if args.first().is_some_and(|arg| arg == servers::BRIDGE_FLAG) {
        return mcp_bridge::main().await;
    }
    let folder = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    match Options::parse(args, log::say) {
        Ok(options) => match carry_out(&options, &folder).await {
            Ok(exit) => exit,
            Err(error) => {
                log::say(&format!("[acp-gateway] {error}"));
                Exit::Code(1)
            }
        },
        Err(error) => {
            log::say(&error);
            Exit::Code(1)
        }
    }
}

async fn carry_out(options: &Options, folder: &Path) -> Result<Exit, String> {
    log::set_verbose(options.verbose);
    match options.command {
        Command::Help => {
            log::print(&help());
            return Ok(Exit::Code(0));
        }
        Command::ListAgents => {
            let registry = Registry::fetch(
                options
                    .registry_url
                    .as_deref()
                    .unwrap_or(registry::DEFAULT_URL),
            )
            .await?;
            let target = registry::host_target();
            let target = target.as_deref();
            log::print(&if options.json {
                registry.listing(target).to_string()
            } else {
                registry.table(target)
            });
            return Ok(Exit::Code(0));
        }
        Command::McpLogin | Command::McpLogout => {
            let mut signals = Signals::new();
            return tokio::select! {
                done = sign_in_or_out(options, folder) => done.map(|()| Exit::Code(0)),
                // The terminal is given back as it was.
                signal = signals.next() => Ok(Exit::Signal(signal)),
            };
        }
        _ => {}
    }
    // Nothing to run: whoever started this does not know yet what to type.
    if options.agent.is_none() && options.agent_command.is_empty() {
        log::print(&help());
        return Ok(Exit::Code(1));
    }
    if !options.json && (options.command == Command::Run || options.verbose) {
        log::print(&format!("Starting [acp-gateway] {} v{}", name(), version()));
    }
    if options.command.needs_no_workspace() {
        return match launch(options, folder, Vec::new()).await? {
            Ok((launch, signals)) => ask::run(options, &launch, signals).await,
            Err(exit) => Ok(exit),
        };
    }
    let mut servers = config::load(folder, options.mcp_json.as_deref())?;
    let workspace = config::workspace(&servers)?;
    let workspace_name = workspace.name.clone();
    let token =
        endpoint::token(workspace).ok_or("acp-gateway needs the workspace token from .mcp.json")?;
    let url = workspace.url.as_deref().unwrap_or_default();
    let given = options.acp_url.as_deref();
    let endpoint = endpoint::endpoint(url, given).ok_or_else(|| {
        format!(
            "acp-gateway cannot work out the AgentRQ endpoint from \"{}\"; pass --acp-url",
            endpoint::shown(given.unwrap_or(url))
        )
    })?;
    let (launch, mut signals) = match launch(options, folder, workspace.env.clone()).await? {
        Ok(ready) => ready,
        Err(exit) => return Ok(exit),
    };
    let renewals = tokio::select! {
        renewals = mcp_login::authorize(&mut servers, &workspace_name) => renewals,
        signal = signals.next() => return Ok(Exit::Signal(signal)),
    };
    let settings = settings(options, folder, endpoint, token, &servers);
    Ok(Exit::Code(
        run::run(settings, launch, renewals, signals).await,
    ))
}

/// `--mcp-login` and `--mcp-logout`. No agent has a part in it.
async fn sign_in_or_out(options: &Options, folder: &Path) -> Result<(), String> {
    let out = options.command == Command::McpLogout;
    let flag = if out { "--mcp-logout" } else { "--mcp-login" };
    let name = options
        .mcp_server
        .as_deref()
        .filter(|name| !name.is_empty());
    let name = name.ok_or_else(|| {
        format!("{flag} needs the name of a server in .mcp.json, e.g. {flag} <name>")
    })?;
    let servers = config::load(folder, options.mcp_json.as_deref())?;
    let server = servers.iter().find(|server| server.name == name);
    let server = server.ok_or_else(|| {
        let names: Vec<_> = servers.iter().map(|server| &*server.name).collect();
        let names = names.join(", ");
        format!("There is no MCP server named \"{name}\" in .mcp.json. It has: {names}.")
    })?;
    if out {
        mcp_login::sign_out(server).await
    } else {
        mcp_login::sign_in(server, prompt::is_interactive()).await
    }
}

/// How the agent is started, once it is known that it can run, or how to exit
/// instead. `env` is what `.mcp.json` gives it. The signals are listened to from
/// here on: one that came between two listeners would be lost.
async fn launch(
    options: &Options,
    folder: &Path,
    mut env: Vec<(String, String)>,
) -> Result<Result<(Launch, Signals), Exit>, String> {
    let mut signals = None;
    let command = if let Some(id) = &options.agent {
        let url = options.registry_url.as_deref();
        let registry = Registry::fetch(url.unwrap_or(registry::DEFAULT_URL)).await?;
        let terms = install::Terms {
            target: registry::host_target(),
            cache: install::cache(),
            unverified: options.allow_unverified_agent,
            // A program that asks for the models checks the agent: to pick a
            // name must not download hundreds of megabytes.
            install: options.command != Command::ListModels || !options.json,
        };
        let signals = signals.insert(Signals::new());
        let found = tokio::select! {
            found = install::find(&registry, id, &terms) => found?,
            // What was downloaded so far goes with this.
            signal = signals.next() => return Ok(Err(Exit::Signal(signal))),
        };
        let Some(found) = found else {
            let answer = serde_json::json!({ "agent": id, "models": [], "installed": false });
            log::print(&answer.to_string());
            return Ok(Err(Exit::Code(0)));
        };
        log::debug(|| format!("[registry] Running \"{id}\": {}", found.command.join(" ")));
        env.extend(found.env);
        found.command
    } else {
        options.agent_command.clone()
    };
    let program = command.first().map_or("", String::as_str);
    launch::check(program, options.agent.is_some())?;
    let launch = Launch {
        command,
        env,
        folder: folder.to_owned(),
    };
    Ok(Ok((launch, signals.unwrap_or_else(Signals::new))))
}

/// What the bridge runs with.
fn settings(
    options: &Options,
    folder: &Path,
    endpoint: String,
    token: String,
    servers: &[config::McpServer],
) -> bridge::Settings {
    let program = options.agent_command.first().map(String::as_str);
    let name = program.map(Path::new).and_then(Path::file_name);
    let name = name.map(|name| name.to_string_lossy().into_owned());
    let agent = options.agent.clone().or(name);
    let cwd = folder.to_string_lossy().into_owned();
    let this = std::env::current_exe().unwrap_or_default();
    bridge::Settings {
        endpoint,
        agent: agent.clone().unwrap_or_default(),
        introduction: endpoint::Introduction {
            token,
            version: version().to_owned(),
            cwd: cwd.clone(),
            platform: endpoint::node_platform(std::env::consts::OS, std::env::consts::ARCH),
            agent,
            model: options.model.clone(),
            effort: options.effort.clone(),
            mode: options.mode.clone(),
            permission_timeout_minutes: options.permission_timeout_minutes,
            auth_method: options.auth_method.clone(),
            machine_session: std::env::var(endpoint::MACHINE_SESSION_ENV).ok(),
            ..endpoint::Introduction::default()
        },
        cwd,
        servers: servers.to_vec(),
        program: this.to_string_lossy().into_owned(),
        interactive: prompt::can_ask,
        bridging: std::env::var(servers::BRIDGING_ENV).as_deref() != Ok("0"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn code(line: &[&str]) -> Exit {
        main(line.iter().map(|arg| (*arg).to_owned()).collect()).await
    }

    #[test]
    fn the_help_names_the_version() {
        let help = help();
        assert!(
            help.starts_with(&format!("acp-gateway {} — ", version())) && !help.ends_with('\n')
        );
        assert_eq!(version().split('.').count(), 3);
    }

    #[test]
    fn the_help_has_every_option() {
        let options = |text: &str, before: char| {
            let found = text.split(before).filter(|word| word.starts_with("--"));
            let found = found.map(|word| {
                let ends = |c: char| c != '-' && !c.is_ascii_lowercase();
                word.split(ends).next().unwrap_or_default().to_owned()
            });
            found.collect::<std::collections::BTreeSet<_>>()
        };
        let help = help();
        let lines = help.lines().filter_map(|line| line.strip_prefix("  "));
        let listed = options(&lines.collect::<Vec<_>>().join("\n"), '\n');
        // Those that are read, as the source spells them.
        let source = include_str!("options.rs");
        let (source, _) = source.split_once("mod tests").unwrap();
        let mut read = options(source, '"');
        // The separator, and one that only old scripts still name.
        for hidden in ["--", "--acp-version"] {
            assert!(read.remove(hidden), "{hidden}");
        }
        assert_eq!(listed, read);
    }

    #[tokio::test]
    async fn a_mistake_ends_with_1() {
        assert_eq!(code(&["--help"]).await, Exit::Code(0));
        for line in [
            &[][..],
            &["--acp-version", "2"],
            &["--list-agents", "--registry-url", "no url"],
            &["--mcp-login", "x"],
            &["--agent-info", "x"],
            &["--mcp-bridge"],
        ] {
            assert_eq!(code(line).await, Exit::Code(1), "{line:?}");
        }
    }

    /// How a run in `folder` with this `.mcp.json` ends.
    async fn outcome(config: &str, line: &[&str]) -> Result<Exit, String> {
        let folder = tempfile::TempDir::new().unwrap();
        std::fs::write(folder.path().join(".mcp.json"), config).unwrap();
        let args = line.iter().map(|arg| (*arg).to_owned()).collect();
        carry_out(&Options::parse(args, |_| {}).unwrap(), folder.path()).await
    }

    #[tokio::test]
    async fn a_run_needs_a_workspace_it_can_reach() {
        let with = |entry: &str| format!(r#"{{"mcpServers":{{"a":{entry}}}}}"#);
        let good = with(r#"{"url":"http://h/mcp?token=t"}"#);
        for (config, line, why) in [
            (with("{}"), &["x"][..], "is stdio but has no command"),
            (
                with(r#"{"command":"x"}"#),
                &["x"],
                "No HTTP MCP server found",
            ),
            (
                with(r#"{"url":"http://h/mcp"}"#),
                &["--agent", "x"],
                "needs the workspace token",
            ),
            (
                good.clone(),
                &["--acp-url", "odd", "x"],
                "the AgentRQ endpoint from \"odd\"",
            ),
            (
                with(r#"{"url":"odd","headers":{"Authorization":"Bearer t"}}"#),
                &["x"],
                "the AgentRQ endpoint from \"odd\"",
            ),
            (good.clone(), &["x"], "Agent command \"x\" was not found"),
            (
                good.clone(),
                &["--agent", "x", "--registry-url", "http://127.0.0.1:1/"],
                "Failed to fetch the ACP registry from",
            ),
            (
                good,
                &["--agent", "x", "--registry-url", "no url", "--", "sh"],
                "Failed to fetch the ACP registry from",
            ),
        ] {
            let error = outcome(&config, line).await.unwrap_err();
            assert!(error.contains(why), "{error}");
        }
    }

    #[tokio::test]
    async fn the_registry_is_listed_both_ways() {
        for json in [&[][..], &["--json"]] {
            let url = registry::tests::serve("200 OK", r#"{"agents":[]}"#);
            let line = [&["--list-agents", "--registry-url", &url][..], json].concat();
            assert_eq!(outcome("", &line).await, Ok(Exit::Code(0)));
        }
    }
}
