//! The commands that ask the agent something, or sign it in or out, and exit.

use std::time::Duration;

use serde_json::{Value, json};

use crate::agent::{Agent, Terminal, text};
use crate::agent_info::{self, can};
use crate::auth::{self, EmptyFolder, SignIn};
use crate::launch::Launch;
use crate::options::{Command, Options};
use crate::signals::Signals;
use crate::{log, models, prompt};

/// How long an agent may take to close a session before it is ended anyway.
const CLOSING: Duration = Duration::from_secs(2);

/// Carries out the command that `options` name with the agent of `launch`, and
/// returns the code to exit with.
pub async fn run(options: &Options, launch: &Launch) -> Result<u8, String> {
    let mut signals = Signals::new();
    tokio::select! {
        done = carry_out(options, launch) => done.map(|()| 0),
        // What was under way is dropped, which ends the agent and gives the
        // terminal back as it was.
        signal = signals.next() => Ok(match signal {
            "SIGINT" => 130,
            "SIGHUP" => 129,
            _ => 143,
        }),
    }
}

async fn carry_out(options: &Options, launch: &Launch) -> Result<(), String> {
    let interactive = prompt::is_interactive();
    let sign_in = SignIn {
        launch,
        method: options.auth_method.as_deref(),
        interactive,
    };
    let name = launch.command.join(" ");
    let (label, folder) = match options.command {
        Command::ListModels => ("list-models", Some(EmptyFolder::new()?)),
        Command::ListAuthMethods => ("list-auth-methods", None),
        Command::AgentInfo => ("agent-info", None),
        Command::Logout => ("logout", None),
        _ => ("login", None),
    };
    let terminal = Terminal {
        interactive,
        // A program that reads the list runs a terminal sign-in in a terminal
        // of its own, so it is told of every one there is.
        offered: interactive || (options.command == Command::ListAuthMethods && options.json),
    };
    let isolated = folder.as_ref().map(|folder| folder.launch(launch));
    let agent = Agent::start(isolated.as_ref().unwrap_or(launch), label, terminal).await?;
    let done = match (options.command, &folder) {
        (Command::AgentInfo, _) => {
            log::print(&agent_info::describe(&agent.said, &name));
            Ok(None)
        }
        (Command::ListAuthMethods, _) => {
            list_methods(&agent.said, &name, options.json);
            Ok(None)
        }
        (Command::ListModels, Some(folder)) => {
            list_models(&agent, folder, &name, options.json, sign_in)
                .await
                .map(|()| None)
        }
        (Command::Logout, _) => auth::sign_out(&agent)
            .await
            .map(|()| None)
            .map_err(String::from),
        _ => sign_in.run(&agent).await.map(Some),
    };
    // The agent that signed in goes first, so that the check starts afresh.
    agent.end().await;
    match done? {
        Some(method) => sign_in.check(method.as_deref()).await,
        None => Ok(()),
    }
}

fn list_methods(said: &Value, name: &str, json: bool) {
    let methods = auth::methods(said);
    let out = auth::can_sign_out(said);
    if json {
        let listed = auth::listing(&methods);
        log::print(&json!({ "agent": name, "authMethods": listed, "logout": out }).to_string());
        return;
    }
    let methods = auth::describe(&methods);
    log::print(&format!(
        "Authentication methods for \"{name}\":\n{methods}"
    ));
    if out {
        log::print("\nThe agent also supports --logout.");
    }
}

async fn list_models(
    agent: &Agent,
    folder: &EmptyFolder,
    name: &str,
    json: bool,
    sign_in: SignIn<'_>,
) -> Result<(), String> {
    let session = if json {
        // A program that asks is not signing anyone in: that one is needed is
        // its answer.
        match agent.session(folder.path()).await {
            Err(failure) if failure.wants_sign_in() => {
                let answer = json!({ "agent": name, "models": [], "signInRequired": true });
                log::print(&answer.to_string());
                return Ok(());
            }
            session => session?,
        }
    } else {
        sign_in.session(agent, folder.path()).await?
    };
    let all = models::models(&session["configOptions"]);
    // Every mode there is: which to offer people is for AgentRQ to say.
    let modes = models::modes(&session);
    if json {
        let mut answer = json!({ "agent": name, "models": models::listing(&all) });
        if let Some((modes, current)) = modes {
            answer["modes"] = modes;
            if !current.is_null() {
                answer["currentMode"] = current;
            }
        }
        log::print(&answer.to_string());
    } else {
        log::print(&if all.is_empty() {
            providers(agent, name).await
        } else {
            models::table(&all, name)
        });
        if let Some((modes, current)) = modes {
            log::print(&format!("\n{}", models::modes_table(&modes, &current)));
        }
    }
    close(agent, &session["sessionId"]).await;
    Ok(())
}

/// What an agent without models can be given instead: where its models come from.
async fn providers(agent: &Agent, name: &str) -> String {
    let none = format!("No configurable models advertised by \"{name}\".");
    if !can(&agent.said["agentCapabilities"]["providers"]) {
        return none;
    }
    let answer = agent.ask("providers/list", json!({})).await;
    let answer = answer.unwrap_or_default();
    let listed = answer["providers"].as_array().into_iter().flatten();
    let listed = listed.map(|provider| {
        let kinds = provider["supported"].as_array().into_iter().flatten();
        let kinds: Vec<String> = kinds.map(text).collect();
        format!(
            "\n  * {} ({})",
            text(&provider["providerId"]),
            kinds.join(", ")
        )
    });
    let listed: String = listed.collect();
    if listed.is_empty() {
        return none;
    }
    format!("Configurable providers for \"{name}\":\n{listed}")
}

/// Closes the session, where the agent can.
async fn close(agent: &Agent, session: &Value) {
    if !can(&agent.said["agentCapabilities"]["sessionCapabilities"]["close"]) {
        return;
    }
    let closing = agent.ask("session/close", json!({ "sessionId": session }));
    let id = text(session);
    match tokio::time::timeout(CLOSING, closing).await {
        Ok(Ok(_)) => {}
        Ok(Err(failure)) => log::say(&format!(
            "[acp] Failed to cleanly close session {id}: {failure}"
        )),
        Err(_) => log::say(&format!(
            "[acp] session/close for {id} did not complete in {}ms",
            CLOSING.as_millis()
        )),
    }
}
