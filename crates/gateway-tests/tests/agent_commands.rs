//! The commands that ask the agent something and exit. None needs a workspace.

use gateway_tests::{Agent, Finished, Gateway, Workspace, fake_agent, place_agent};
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
    // There is no terminal here to sign in at. But a program that reads the
    // list runs such a sign-in in a terminal of its own.
    let listed = args == ["--list-auth-methods", "--json"];
    assert_eq!(
        params["clientCapabilities"]["auth"],
        json!({ "terminal": listed })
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
        // Which to offer people is for AgentRQ to say.
        { "id": "bypassPermissions", "name": "Bypass", "description": null },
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
             Modes:\n\n  * ask (current) — asks first\n    code\n    bypassPermissions\n"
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
        "modes": [{ "id": "ask", "name": "Ask", "description": "asks first" }, { "id": "code", "name": "Code" }, { "id": "bypassPermissions", "name": "Bypass" }],
        "currentMode": "ask",
    });
    assert_eq!(
        (finished.code, finished.stdout),
        (Some(0), format!("{expected}\n"))
    );

    // The modes count even where the models cannot be read.
    let (gateway, mut agent) = ask(
        &["--list-models", "--json"],
        json!({ "protocolVersion": 1 }),
    )
    .await;
    let request = agent.expect("session/new").await;
    let session = json!({ "sessionId": "s", "configOptions": [null], "modes": modes() });
    agent.answer(&request, session).await;
    let finished = end(gateway, agent).await;
    let mut expected = expected;
    expected["models"] = json!([]);
    assert_eq!(finished.stdout, format!("{expected}\n"));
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

    let said = json!({ "protocolVersion": 1 });
    let (gateway, agent) = ask(&["--list-auth-methods", "--json"], said).await;
    let finished = end(gateway, agent).await;
    let expected = json!({ "agent": fake_agent(), "authMethods": [], "logout": false });
    assert_eq!(finished.stdout, format!("{expected}\n"));
}

#[tokio::test]
async fn describes_the_agent() {
    let said = json!({ "protocolVersion": 1, "agentInfo": { "name": "fake", "title": "Fake Agent", "version": "1.2" }, "agentCapabilities": {
        "loadSession": true, "sessionCapabilities": { "close": {} }, "promptCapabilities": { "image": true, "audio": false }, "mcpCapabilities": { "http": true },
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

    let said = json!({ "protocolVersion": 2, "authMethods": methods(), "agentCapabilities": {
        "loadSession": false, "sessionCapabilities": { "list": null, "delete": {}, "fork": {} }, "auth": { "logout": {} },
    } });
    let (gateway, agent) = ask(&["--agent-info"], said).await;
    let finished = end(gateway, agent).await;
    for part in [
        "\nACP protocol version 2\n",
        "  session/load    no\n  session/list    no\n",
        "  session/delete  yes\n  session/fork    yes\n",
        "AUTHENTICATION\n  logout  yes\n\n  Login methods:\n",
        "Browser",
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
        (
            "bare",
            "\"Bare\" (bare) is an API key: set its variables in the agent's environment, then start it again.",
        ),
    ] {
        let mut known = methods();
        let bare = json!({ "id": "bare", "name": "Bare", "type": "env_var" });
        known.as_array_mut().unwrap().push(bare);
        let (gateway, agent) = ask(
            &["--login", method],
            json!({ "protocolVersion": 1, "authMethods": known }),
        )
        .await;
        let finished = end(gateway, agent).await;
        assert_eq!(finished.code, Some(1), "{method}");
        assert!(finished.stderr.contains(why), "{}", finished.stderr);
    }
}

#[tokio::test]
async fn with_nobody_there_only_the_agent_signs_itself_in() {
    let [browser, tty, key] = [0, 1, 2].map(|at| methods()[at].clone());
    let all = json!([tty, key, browser]);
    let (mut gateway, mut agent) = ask(
        &["--login"],
        json!({ "protocolVersion": 1, "authMethods": all }),
    )
    .await;
    let request = agent.expect("authenticate").await;
    assert_eq!(request["params"]["methodId"], "browser");
    // An address whose answer a person would be asked for.
    let address = "https://sign.in/?redirect_uri=http%3A%2F%2F127.0.0.1%3A1%2Fback";
    agent.complain(address).await;
    gateway.says(address).await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    agent
        .say(json!({ "jsonrpc": "2.0", "id": request["id"], "error": { "code": -32603, "message": "No browser" } }))
        .await;
    let finished = end(gateway, agent).await;
    assert!(
        !finished.stderr.contains("browser on another computer"),
        "{}",
        finished.stderr
    );

    for (methods, listed) in [
        (json!([tty]), "  1. Terminal (tty) [terminal login]\n"),
        (json!([key]), "  1. Key (key) [API key: API_KEY, ORG]\n"),
    ] {
        let said = json!({ "protocolVersion": 1, "authMethods": methods });
        let (gateway, agent) = ask(&["--login"], said).await;
        let finished = end(gateway, agent).await;
        assert_eq!(finished.code, Some(1));
        let why = format!("No usable authentication method. Available:\n{listed}");
        assert!(finished.stderr.contains(&why), "{}", finished.stderr);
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

#[tokio::test]
async fn refuses_what_it_has_nobody_to_ask() {
    let (mut gateway, mut agent) = ask(
        &["--login", "browser"],
        json!({ "protocolVersion": 1, "authMethods": methods() }),
    )
    .await;
    let request = agent.expect("authenticate").await;
    for (method, params, answer) in [
        (
            "elicitation/create",
            json!({ "mode": "url", "message": "Code 12", "url": "https://sign.in", "elicitationId": "e", "requestId": request["id"] }),
            json!({ "action": "cancel" }),
        ),
        (
            "elicitation/create",
            json!({ "mode": "form", "message": "Your name?", "requestId": request["id"], "requestedSchema": { "type": "object", "properties": {} } }),
            json!({ "action": "cancel" }),
        ),
        (
            "session/request_permission",
            json!({ "sessionId": "s", "toolCall": { "toolCallId": "t" }, "options": [] }),
            json!({ "outcome": { "outcome": "cancelled" } }),
        ),
    ] {
        agent
            .say(json!({ "jsonrpc": "2.0", "id": 7, "method": method, "params": params }))
            .await;
        let said = agent.message().await;
        assert_eq!(said["result"], answer, "{method}: {said}");
    }
    gateway.says("    https://sign.in\n").await;
    gateway
        .says("[acp] Cannot answer a \"form\" elicitation here, cancelling: Your name?")
        .await;
    let params = json!({ "sessionId": "s", "path": "/etc/passwd" });
    agent
        .say(json!({ "jsonrpc": "2.0", "id": 8, "method": "fs/read_text_file", "params": params }))
        .await;
    // No file is read for it. The TypeScript gateway answers with nothing.
    let answer = agent.message().await;
    assert_eq!(
        (&answer["id"], &answer["result"]["content"]),
        (&json!(8), &Value::Null)
    );
    agent
        .say(json!({ "jsonrpc": "2.0", "id": request["id"], "error": { "code": -32603, "message": "No browser" } }))
        .await;
    let finished = end(gateway, agent).await;
    assert_eq!(finished.code, Some(1));
    assert!(
        finished.stderr.contains("[acp-gateway] No browser"),
        "{}",
        finished.stderr
    );
}

#[tokio::test]
async fn a_sign_in_that_changed_nothing_is_an_error() {
    let (mut gateway, mut agent) = ask(
        &["--login"],
        json!({ "protocolVersion": 1, "authMethods": methods() }),
    )
    .await;
    let request = agent.expect("authenticate").await;
    agent.answer(&request, json!({})).await;
    agent.gone().await;
    let mut second = gateway.agent().await;
    let request = second.expect("initialize").await;
    second
        .answer(&request, json!({ "protocolVersion": 1 }))
        .await;
    let request = second.expect("session/new").await;
    let error = json!({ "code": -32000, "message": "Authentication required", "data": { "details": "run `fake-agent login`" } });
    second
        .say(json!({ "jsonrpc": "2.0", "id": request["id"], "error": error }))
        .await;
    let finished = end(gateway, second).await;
    assert_eq!(finished.code, Some(1));
    let said = "The agent still refuses to start a session after the login: Authentication required: run `fake-agent login`. Run \"fake-agent login\" for this agent in a terminal, or this --login from one.";
    assert!(finished.stderr.contains(said), "{}", finished.stderr);
}

#[tokio::test]
async fn an_agent_without_models_may_take_providers() {
    let said = json!({ "protocolVersion": 1, "agentCapabilities": { "providers": {} } });
    let none = format!(
        "No configurable models advertised by \"{}\".\n",
        fake_agent()
    );
    let some = format!(
        "Configurable providers for \"{}\":\n\n  * main (anthropic, openai)\n",
        fake_agent()
    );
    for (providers, shown) in [
        (
            json!([{ "providerId": "main", "supported": ["anthropic", "openai"], "required": true }]),
            some,
        ),
        (json!([]), none),
    ] {
        let (gateway, mut agent) = ask(&["--list-models"], said.clone()).await;
        let request = agent.expect("session/new").await;
        agent.answer(&request, json!({ "sessionId": "s" })).await;
        let request = agent.expect("providers/list").await;
        agent
            .answer(&request, json!({ "providers": providers }))
            .await;
        assert_eq!(end(gateway, agent).await.stdout, shown);
    }
}

#[tokio::test]
async fn a_session_that_does_not_close_holds_nothing_up() {
    let said = json!({ "protocolVersion": 1, "agentCapabilities": { "sessionCapabilities": { "close": {} } } });
    for (answers, why) in [
        (true, "[acp] Failed to cleanly close session s:"),
        (
            false,
            "[acp] session/close for s did not complete in 2000ms",
        ),
    ] {
        let (gateway, mut agent) = ask(&["--list-models"], said.clone()).await;
        let request = agent.expect("session/new").await;
        agent.answer(&request, json!({ "sessionId": "s" })).await;
        let request = agent.expect("session/close").await;
        if answers {
            agent
                .say(json!({ "jsonrpc": "2.0", "id": request["id"], "error": { "code": -32603, "message": "Busy" } }))
                .await;
        }
        let finished = end(gateway, agent).await;
        assert_eq!(finished.code, Some(0));
        assert!(finished.stderr.contains(why), "{}", finished.stderr);
    }
}

#[tokio::test]
async fn a_session_is_closed_only_where_the_agent_can() {
    for sessions in [json!({}), json!({ "close": false })] {
        let said = json!({ "protocolVersion": 1, "agentCapabilities": { "sessionCapabilities": sessions } });
        let (gateway, mut agent) = ask(&["--list-models"], said).await;
        let request = agent.expect("session/new").await;
        agent.answer(&request, json!({ "sessionId": "s" })).await;
        assert_eq!(agent.last_lines().await, [""; 0]);
        assert_eq!(gateway.finish().await.code, Some(0));
    }
}

#[tokio::test]
async fn shows_why_an_agent_failed() {
    let mut gateway = Gateway::bridge(&Workspace::empty(), &["--agent-info"]).await;
    let mut agent = gateway.agent().await;
    agent.expect("initialize").await;
    agent.complain("no licence found").await;
    agent.exit(7).await;
    let finished = gateway.finish().await;
    assert_eq!(finished.code, Some(1));
    let said = "[acp] Agent process for agent-info exited (code=7, signal=null)\n[acp] The agent's last output:\nno licence found\n[acp-gateway] ACP connection closed\n";
    assert!(finished.stderr.contains(said), "{}", finished.stderr);
}

#[tokio::test]
async fn an_agent_is_quoted_only_where_that_explains_something() {
    // None of these commands reads an MCP config, so it may name what is not there.
    let workspace = Workspace::empty();
    let args = ["--agent-info", "--mcp-json", "gone.json"];
    let mut gateway = Gateway::bridge(&workspace, &args).await;
    let mut agent = gateway.agent().await;
    assert_eq!(agent.cwd, workspace.dir.to_string_lossy());
    agent.complain("all is well").await;
    let request = agent.expect("initialize").await;
    agent
        .answer(&request, json!({ "protocolVersion": 1 }))
        .await;
    let finished = end(gateway, agent).await;
    assert_eq!((finished.code, &*finished.stderr), (Some(0), ""));

    // One that is still there has said itself what is wrong.
    let args = ["--list-models", "--json"];
    let (gateway, mut agent) = ask(&args, json!({ "protocolVersion": 1 })).await;
    let request = agent.expect("session/new").await;
    agent.complain("all is well").await;
    agent
        .say(json!({ "jsonrpc": "2.0", "id": request["id"], "error": { "code": -32603, "message": "Out of space" } }))
        .await;
    let finished = end(gateway, agent).await;
    assert_eq!(
        (finished.code, &*finished.stdout, &*finished.stderr),
        (Some(1), "", "[acp-gateway] Out of space\n")
    );

    // One that said nothing, and one whose words were shown as they came.
    for (args, said) in [
        (&["--agent-info"][..], ""),
        (&["--agent-info", "--verbose"], "no licence found"),
    ] {
        let mut gateway = Gateway::bridge(&Workspace::empty(), args).await;
        let mut agent = gateway.agent().await;
        agent.expect("initialize").await;
        agent.complain(said).await;
        agent.exit(7).await;
        let finished = gateway.finish().await;
        assert_eq!(finished.code, Some(1));
        let shown = finished.stderr.matches("no licence found").count();
        assert_eq!(shown, usize::from(!said.is_empty()), "{}", finished.stderr);
        assert!(
            !finished.stderr.contains("last output"),
            "{}",
            finished.stderr
        );
    }
}

#[tokio::test]
async fn a_command_says_that_it_starts_only_when_asked_to_tell_all() {
    for (args, first) in [
        (
            &["--list-auth-methods", "--verbose"][..],
            "Starting [acp-gateway] ",
        ),
        (
            &["--list-auth-methods", "--json", "--verbose"],
            "{\"agent\"",
        ),
        (&["--list-auth-methods"], "Authentication methods for "),
    ] {
        let mut gateway = Gateway::bridge(&Workspace::empty(), args).await;
        let mut agent = gateway.agent().await;
        let request = agent.expect("initialize").await;
        agent
            .answer(&request, json!({ "protocolVersion": 1 }))
            .await;
        let finished = end(gateway, agent).await;
        assert!(finished.stdout.starts_with(first), "{}", finished.stdout);
    }
}

#[tokio::test]
async fn tells_all_when_asked_to() {
    let mut gateway = Gateway::bridge(&Workspace::empty(), &["--login", "--verbose"]).await;
    let mut agent = gateway.agent().await;
    let request = agent.expect("initialize").await;
    agent.complain("starting up").await;
    agent
        .answer(
            &request,
            json!({ "protocolVersion": 1, "authMethods": methods() }),
        )
        .await;
    let request = agent.expect("authenticate").await;
    let update = json!({ "sessionUpdate": "available_commands_update", "availableCommands": [] });
    let update = json!({ "sessionId": "s", "update": update });
    agent
        .say(json!({ "jsonrpc": "2.0", "method": "session/update", "params": update }))
        .await;
    let call = json!({ "sessionId": "s", "toolCall": { "toolCallId": "t", "title": "rm" }, "options": [] });
    agent
        .say(json!({ "jsonrpc": "2.0", "id": 7, "method": "session/request_permission", "params": call }))
        .await;
    agent.message().await;
    agent.answer(&request, json!({})).await;
    agent.gone().await;
    // One that leaves of its own accord before it answers.
    let mut second = gateway.agent().await;
    second.expect("initialize").await;
    second.exit(0).await;
    let finished = gateway.finish().await;
    assert_eq!(finished.code, Some(1));
    for said in [
        "[acp] Spawning agent for login: ",
        "starting up\n",
        "[acp] Connected to agent for login (protocol v1)",
        "[auth] Agent offers these login methods:\n",
        "[acp] Session update: available_commands_update",
        "[acp] Refusing permission request outside a task: rm",
        "[auth] Sign-in with \"Browser\" (browser) finished.",
        "[acp] Agent process for login check exited (code=0, signal=null)",
        "[acp-gateway] ACP connection closed",
    ] {
        assert!(
            finished.stderr.contains(said),
            "{said:?} is not in {}",
            finished.stderr
        );
    }
}

#[tokio::test]
async fn checks_an_agent_that_knows_no_way_to_sign_in() {
    for failing in [false, true] {
        let (mut gateway, mut agent) = ask(&["--login"], json!({ "protocolVersion": 1 })).await;
        agent.gone().await;
        let mut second = gateway.agent().await;
        let request = second.expect("initialize").await;
        second
            .answer(&request, json!({ "protocolVersion": 1 }))
            .await;
        let request = second.expect("session/new").await;
        let answer = if failing {
            json!({ "error": { "code": -32603, "message": "Out of space", "data": { "left": 0 } } })
        } else {
            json!({ "result": { "sessionId": "s" } })
        };
        let mut message = json!({ "jsonrpc": "2.0", "id": request["id"] });
        let fields = answer.as_object().unwrap().clone();
        message.as_object_mut().unwrap().extend(fields);
        second.say(message).await;
        let finished = end(gateway, second).await;
        let said = [
            "[auth] Logged in: the agent accepts a session.",
            "[acp-gateway] Out of space",
        ];
        let (code, said) = (i32::from(failing), said[usize::from(failing)]);
        assert_eq!(finished.code, Some(code));
        for said in ["[auth] The agent advertises no login methods.", said] {
            assert!(finished.stderr.contains(said), "{}", finished.stderr);
        }
    }
}

#[tokio::test]
async fn cursor_is_told_to_trust_only_the_empty_folder() {
    let workspace = Workspace::empty();
    let name = format!("cursor-agent{}", std::env::consts::EXE_SUFFIX);
    let cursor = workspace.dir.join(name);
    place_agent(&cursor);
    let cursor = cursor.to_str().unwrap();
    let mut gateway = Gateway::start(&workspace, &["--login", "--", cursor, "acp"]).await;
    let mut agent = gateway.agent().await;
    assert_eq!(agent.args, ["acp"]);
    let request = agent.expect("initialize").await;
    agent
        .answer(&request, json!({ "protocolVersion": 1 }))
        .await;
    agent.gone().await;
    let mut second = gateway.agent().await;
    assert_eq!(second.args, ["--trust", "acp"]);
    let request = second.expect("initialize").await;
    second
        .answer(&request, json!({ "protocolVersion": 1 }))
        .await;
    let request = second.expect("session/new").await;
    second.answer(&request, json!({ "sessionId": "s" })).await;
    assert_eq!(end(gateway, second).await.code, Some(0));
}

#[tokio::test]
async fn an_agent_beside_it_runs_in_the_empty_folder_too() {
    let workspace = Workspace::empty();
    let name = format!("my-agent{}", std::env::consts::EXE_SUFFIX);
    place_agent(&workspace.dir.join(&name));
    let agent = format!("./{name}");
    let args = ["--list-models", "--json", "--", &agent];
    let mut gateway = Gateway::start(&workspace, &args).await;
    let mut agent = gateway.agent().await;
    assert!(agent.cwd.contains("acp-gateway-list-models-"));
    let request = agent.expect("initialize").await;
    agent
        .answer(&request, json!({ "protocolVersion": 1 }))
        .await;
    let request = agent.expect("session/new").await;
    agent.answer(&request, json!({ "sessionId": "s" })).await;
    let finished = end(gateway, agent).await;
    let expected = json!({ "agent": format!("./{name}"), "models": [] });
    assert_eq!(finished.stdout, format!("{expected}\n"));
}

#[tokio::test]
async fn an_agent_that_refuses_its_greeting_is_ended() {
    let mut gateway = Gateway::bridge(&Workspace::empty(), &["--agent-info"]).await;
    let mut agent = gateway.agent().await;
    let request = agent.expect("initialize").await;
    agent
        .say(json!({ "jsonrpc": "2.0", "id": request["id"], "error": { "code": -32603, "message": "No licence" } }))
        .await;
    let finished = end(gateway, agent).await;
    assert_eq!(finished.code, Some(1));
    assert!(
        finished.stderr.contains("[acp-gateway] No licence"),
        "{}",
        finished.stderr
    );
}

#[tokio::test]
async fn an_agent_that_quits_quietly_is_explained_too() {
    let (gateway, mut agent) = ask(&["--list-models"], json!({ "protocolVersion": 1 })).await;
    agent.expect("session/new").await;
    agent.complain("licence expired").await;
    agent.exit(0).await;
    let finished = gateway.finish().await;
    assert_eq!(finished.code, Some(1));
    let said =
        "[acp] The agent's last output:\nlicence expired\n[acp-gateway] ACP connection closed\n";
    assert!(finished.stderr.ends_with(said), "{}", finished.stderr);
}

#[tokio::test]
async fn an_answer_with_an_empty_error_is_not_waited_for() {
    let (gateway, mut agent) = ask(&["--list-models"], json!({ "protocolVersion": 1 })).await;
    let request = agent.expect("session/new").await;
    agent
        .say(json!({ "jsonrpc": "2.0", "id": request["id"], "result": { "sessionId": "s" }, "error": null }))
        .await;
    agent.gone().await;
    gateway.finish().await;
}

/// Where the system has a folder of this person alone, the empty one goes there.
#[cfg(unix)]
#[tokio::test]
async fn the_empty_folder_is_this_persons_alone() {
    use std::os::unix::fs::PermissionsExt as _;
    let workspace = Workspace::empty();
    let own = workspace.dir.join("run");
    std::fs::create_dir(&own).unwrap();
    let agent = fake_agent();
    let args = ["--list-models", "--", &agent];
    let env = [("XDG_RUNTIME_DIR", own.to_str().unwrap())];
    let mut gateway = Gateway::start_with(&workspace, &args, &env).await;
    let mut agent = gateway.agent().await;
    let folder = std::path::PathBuf::from(&agent.cwd);
    assert_eq!(folder.parent(), Some(&*own));
    let mode = std::fs::metadata(&folder).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700);
    agent.exit(1).await;
    gateway.finish().await;
}

/// Batch files read their arguments again, and npm starts everything by one.
#[cfg(windows)]
#[tokio::test]
async fn a_batch_file_hands_its_arguments_on_as_they_are() {
    let agent = fake_agent();
    let workspace = Workspace::empty();
    let plain = format!("@echo off\r\n\"{agent}\" %*\r\n");
    let own = workspace.write(r"my tools\my-agent.cmd", &plain);
    // As npm writes them for the commands of a package.
    let npms = format!(
        "@ECHO off\r\nSETLOCAL\r\nSET \"_prog={agent}\"\r\nendLocal & goto #_undefined_# 2>NUL || title %COMSPEC% & \"%_prog%\" %*\r\n"
    );
    let npms = workspace.write(r"my tools\node_modules\.bin\npm-agent.cmd", &npms);
    let usual = std::env::var_os("PATH").unwrap();
    let folders = [own.parent().unwrap().to_owned()];
    let folders = folders.into_iter().chain(std::env::split_paths(&usual));
    let path = std::env::join_paths(folders).unwrap();
    let env = [("PATH", path.to_str().unwrap())];
    let given = [
        "two words",
        "a&b",
        "a|b",
        "%PATH%",
        "100%",
        "a^b",
        "a!b!",
        "say \"hi\"",
        r"C:\my files\",
        r"C:\",
        "",
        "(a) <b> c,d;e=f",
        "--last",
    ];
    for command in ["my-agent", own.to_str().unwrap(), npms.to_str().unwrap()] {
        let args = [&["--agent-info", "--", command], &given[..]].concat();
        let mut gateway = Gateway::start_with(&workspace, &args, &env).await;
        let mut agent = gateway.agent().await;
        assert_eq!(agent.args, given, "{command}");
        let request = agent.expect("initialize").await;
        agent
            .answer(&request, json!({ "protocolVersion": 1 }))
            .await;
        // The batch file is what the gateway started, and the agent goes with it.
        agent.gone().await;
        let finished = gateway.finish().await;
        assert_eq!(finished.code, Some(0), "{}", finished.stderr);
    }
}
