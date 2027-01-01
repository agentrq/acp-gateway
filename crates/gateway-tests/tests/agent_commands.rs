//! The commands that ask the agent something and exit. None needs a workspace.

use gateway_tests::{Agent, Finished, Gateway, Workspace, fake_agent};
use serde_json::{Value, json};

/// Starts `args` and answers the agent's `initialize` with `said`.
async fn ask(args: &[&str], said: Value) -> (Gateway, Agent) {
    let mut gateway = Gateway::bridge(&Workspace::empty(), args).await;
    let mut agent = gateway.agent().await;
    let request = agent.expect("initialize").await;
    let params = &request["params"];
    assert_eq!(params["protocolVersion"], 1);
    assert_eq!(params["clientInfo"]["name"], "@agentrq/acp-gateway");
    assert_eq!(
        params["clientCapabilities"]["elicitation"],
        json!({ "url": {} })
    );
    agent.answer(&request, said).await;
    (gateway, agent)
}

async fn end(gateway: Gateway, mut agent: Agent) -> Finished {
    agent.gone().await;
    gateway.finish().await
}

fn models() -> Value {
    json!([
        { "id": "effort", "name": "Effort", "type": "select", "currentValue": "low", "options": [{ "value": "low", "name": "Low" }] },
        { "id": "model", "name": "Model", "type": "select", "category": "model", "currentValue": "m2", "options": [
            { "value": "m1", "name": "Model One", "description": "small" },
            { "group": "g", "name": "Big", "options": [{ "value": "m2", "name": "Model Two" }] },
        ] },
    ])
}

fn modes() -> Value {
    json!({ "currentModeId": "ask", "availableModes": [
        { "id": "ask", "name": "Ask", "description": "asks first" }, { "id": "code", "name": "Code" },
    ] })
}

#[tokio::test]
async fn lists_models_and_modes_from_an_empty_folder() {
    let (gateway, mut agent) = ask(&["--list-models"], json!({ "protocolVersion": 1, "agentCapabilities": { "sessionCapabilities": { "close": {} } } })).await;
    let request = agent.expect("session/new").await;
    assert_eq!(request["params"]["mcpServers"], json!([]));
    let folder = request["params"]["cwd"].as_str().unwrap().to_owned();
    assert!(folder.contains("acp-gateway-list-models-"), "{folder}");
    assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 0);
    agent
        .answer(
            &request,
            json!({ "sessionId": "s", "configOptions": models(), "modes": modes() }),
        )
        .await;
    let close = agent.expect("session/close").await;
    assert_eq!(close["params"]["sessionId"], "s");
    agent.answer(&close, json!({})).await;
    let finished = end(gateway, agent).await;
    assert_eq!((finished.code, &*finished.stderr), (Some(0), ""));
    let name = fake_agent();
    assert_eq!(
        finished.stdout,
        format!(
            "Models supported by \"{name}\":\n\n    m1            Model One        — small\n  * m2 (current)  [Big] Model Two\n\n\
             Modes:\n\n  * ask (current) — asks first\n    code\n"
        )
    );
    assert!(cfg!(windows) || !std::path::Path::new(&folder).exists());
}

#[tokio::test]
async fn lists_models_for_a_program() {
    let (gateway, mut agent) = ask(
        &["--list-models", "--json"],
        json!({ "protocolVersion": 1 }),
    )
    .await;
    let request = agent.expect("session/new").await;
    agent
        .answer(
            &request,
            json!({ "sessionId": "s", "configOptions": models(), "modes": modes() }),
        )
        .await;
    let finished = end(gateway, agent).await;
    let expected = json!({
        "agent": fake_agent(),
        "models": [
            { "id": "m1", "name": "Model One", "description": "small", "current": false },
            { "id": "m2", "name": "Model Two", "description": "", "current": true },
        ],
        "modes": [{ "id": "ask", "name": "Ask", "description": "asks first" }, { "id": "code", "name": "Code" }],
        "currentMode": "ask",
    });
    assert_eq!(
        (finished.code, finished.stdout),
        (Some(0), format!("{expected}\n"))
    );
}

#[tokio::test]
async fn an_agent_that_wants_a_sign_in_says_so_to_a_program() {
    let (gateway, mut agent) = ask(
        &["--list-models", "--json"],
        json!({ "protocolVersion": 1 }),
    )
    .await;
    let request = agent.expect("session/new").await;
    agent.say(json!({ "jsonrpc": "2.0", "id": request["id"], "error": { "code": -32000, "message": "Authentication required" } })).await;
    let finished = end(gateway, agent).await;
    let expected = json!({ "agent": fake_agent(), "models": [], "signInRequired": true });
    assert_eq!(
        (finished.code, finished.stdout),
        (Some(0), format!("{expected}\n"))
    );
}

#[tokio::test]
async fn an_agent_without_models_says_so() {
    let (gateway, mut agent) = ask(&["--list-models"], json!({ "protocolVersion": 1 })).await;
    let request = agent.expect("session/new").await;
    agent.answer(&request, json!({ "sessionId": "s" })).await;
    let finished = end(gateway, agent).await;
    assert_eq!(
        finished.stdout,
        format!(
            "No configurable models advertised by \"{}\".\n",
            fake_agent()
        )
    );
}

fn methods() -> Value {
    json!([
        { "id": "browser", "name": "Browser", "description": "Opens a page" },
        { "id": "tty", "name": "Terminal", "type": "terminal" },
        { "id": "key", "name": "Key", "type": "env_var", "link": "https://keys.example", "vars": [{ "name": "API_KEY", "label": "Key" }, { "name": "ORG", "secret": false, "optional": true }] },
    ])
}

#[tokio::test]
async fn lists_ways_to_sign_in() {
    let said = json!({ "protocolVersion": 1, "authMethods": methods(), "agentCapabilities": { "auth": { "logout": {} } } });
    let (gateway, agent) = ask(&["--list-auth-methods"], said.clone()).await;
    let finished = end(gateway, agent).await;
    assert_eq!(
        finished.stdout,
        format!(
            "Authentication methods for \"{}\":\n  1. Browser (browser) — Opens a page\n  2. Terminal (tty) [terminal login]\n  3. Key (key) [API key: API_KEY, ORG]\n\nThe agent also supports --logout.\n",
            fake_agent()
        )
    );

    let (gateway, agent) = ask(&["--list-auth-methods", "--json"], said).await;
    let finished = end(gateway, agent).await;
    let expected = json!({ "agent": fake_agent(), "authMethods": [
        { "id": "browser", "name": "Browser", "description": "Opens a page", "type": "agent" },
        { "id": "tty", "name": "Terminal", "description": "", "type": "terminal" },
        { "id": "key", "name": "Key", "description": "", "type": "env_var", "vars": [
            { "name": "API_KEY", "label": "Key", "secret": true, "optional": false }, { "name": "ORG", "secret": false, "optional": true },
        ], "link": "https://keys.example" },
    ], "logout": true });
    assert_eq!(finished.stdout, format!("{expected}\n"));
}

#[tokio::test]
async fn describes_the_agent() {
    let said = json!({ "protocolVersion": 1, "agentInfo": { "name": "fake", "title": "Fake Agent", "version": "1.2" }, "agentCapabilities": {
        "loadSession": true, "sessionCapabilities": { "close": {} }, "promptCapabilities": { "image": true }, "mcpCapabilities": { "http": true },
    } });
    let (gateway, agent) = ask(&["--agent-info"], said).await;
    let finished = end(gateway, agent).await;
    assert_eq!(finished.code, Some(0));
    for part in [
        "fake — Fake Agent 1.2\nACP protocol version 1\n\nSESSIONS\n",
        "  session/load    yes\n  session/list    no\n  session/resume  no\n  session/close   yes\n",
        "PROMPT CONTENT\n  image             yes\n  audio             no\n",
        "MCP TRANSPORTS\n  http  yes\n  sse   no\n  acp   no\n",
        "AUTHENTICATION\n  logout  no\n\n  Login methods:\nThe agent advertises no authentication methods — no login is needed.\n",
    ] {
        assert!(
            finished.stdout.contains(part),
            "{part:?} is not in {}",
            finished.stdout
        );
    }
}

#[tokio::test]
async fn signs_in_and_checks_it_with_a_new_agent() {
    let (mut gateway, mut agent) = ask(
        &["--login", "browser"],
        json!({ "protocolVersion": 1, "authMethods": methods() }),
    )
    .await;
    let request = agent.expect("authenticate").await;
    assert_eq!(request["params"], json!({ "methodId": "browser" }));
    agent.complain("Open https://sign.in/here").await;
    gateway.says("Open https://sign.in/here").await;
    agent.answer(&request, json!({})).await;
    agent.gone().await;

    let mut second = gateway.agent().await;
    let request = second.expect("initialize").await;
    second
        .answer(&request, json!({ "protocolVersion": 1 }))
        .await;
    let request = second.expect("session/new").await;
    second.answer(&request, json!({ "sessionId": "s" })).await;
    let finished = end(gateway, second).await;
    assert_eq!(finished.code, Some(0), "{}", finished.stderr);
    assert!(
        finished
            .stderr
            .contains("[auth] Logged in with \"Browser\" (browser): the agent accepts a session.")
    );
}

#[tokio::test]
async fn refuses_a_sign_in_it_cannot_do() {
    for (method, why) in [
        ("nope", "Unknown authentication method \"nope\". Available:"),
        (
            "key",
            "\"Key\" (key) is an API key: set API_KEY, ORG in the agent's environment, then start it again.",
        ),
    ] {
        let (gateway, agent) = ask(
            &["--login", method],
            json!({ "protocolVersion": 1, "authMethods": methods() }),
        )
        .await;
        let finished = end(gateway, agent).await;
        assert_eq!(finished.code, Some(1), "{method}");
        assert!(finished.stderr.contains(why), "{}", finished.stderr);
    }
}

#[tokio::test]
async fn signs_out_where_the_agent_can() {
    let (gateway, mut agent) = ask(
        &["--logout"],
        json!({ "protocolVersion": 1, "agentCapabilities": { "auth": { "logout": {} } } }),
    )
    .await;
    let request = agent.expect("logout").await;
    agent.answer(&request, json!({})).await;
    let finished = end(gateway, agent).await;
    assert_eq!(finished.code, Some(0));
    assert!(
        finished.stderr.contains("[auth] Logged out."),
        "{}",
        finished.stderr
    );

    let (gateway, agent) = ask(&["--logout"], json!({ "protocolVersion": 1 })).await;
    let finished = end(gateway, agent).await;
    assert!(
        finished
            .stderr
            .contains("[auth] The agent does not support logout."),
        "{}",
        finished.stderr
    );
}

#[tokio::test]
async fn fails_when_the_agent_dies_at_once() {
    let mut gateway = Gateway::bridge(&Workspace::empty(), &["--agent-info"]).await;
    let mut agent = gateway.agent().await;
    agent.expect("initialize").await;
    agent.exit(7).await;
    let finished = gateway.finish().await;
    // The TypeScript gateway reports the exit or the closed connection,
    // whichever it sees first.
    assert_eq!((finished.code, &*finished.stdout), (Some(1), ""));
    assert_ne!(finished.stderr, "");
}
