//! The bridge between an agent and AgentRQ: connecting, moving messages, and
//! what it says and does as either side comes and goes.

mod common;

use common::{PROMPT, bridged, connect_with, handshake, open_session, ready};
use gateway_tests::{Answer, Frame, Gateway, Server, Workspace, entry, fake_agent, place_agent};
use serde_json::json;

#[tokio::test]
async fn asks_first_then_connects_and_says_what_it_is() {
    let mut server = Server::start().await;
    let workspace = Workspace::of(&server);
    let mut gateway = Gateway::bridge(&workspace, &[]).await;

    let asked = server.preflight().await;
    assert_eq!(asked.path, "/api/acp/v1");
    assert_eq!(asked.headers["authorization"], "Bearer secret-token");

    let connection = server.welcome("c1").await;
    assert_eq!(connection.path(), "/api/acp/v1");
    assert_eq!(
        connection.header("authorization"),
        Some("Bearer secret-token")
    );
    assert_eq!(
        connection
            .header("sec-websocket-protocol")
            .unwrap()
            .replace(' ', ""),
        "agentrq.bridge.2,agentrq.bridge.1"
    );
    assert_eq!(
        connection.header("x-agentrq-cwd"),
        Some(&*workspace.dir.to_string_lossy())
    );
    assert_eq!(
        connection.header("x-agentrq-permission-timeout"),
        Some("30")
    );
    assert!(
        connection
            .header("x-agentrq-agent")
            .unwrap()
            .starts_with("fake-agent")
    );
    assert_eq!(
        connection.header("x-agentrq-agent-instance").unwrap().len(),
        36
    );
    let version = connection.header("x-agentrq-bridge-version").unwrap();
    // One that is tried out has more behind it, as in 0.6.0-next.1.
    let release = version.split('-').next().unwrap();
    assert_eq!(release.split('.').count(), 3, "{version}");
    let platform = connection.header("x-agentrq-platform").unwrap();
    let (os, arch) = platform.split_once('/').unwrap();
    assert!(
        ["linux", "darwin", "win32"].contains(&os) && ["x64", "arm64"].contains(&arch),
        "{platform}"
    );
    for absent in ["model", "effort", "mode"] {
        assert_eq!(
            connection.header(&format!("x-agentrq-agent-{absent}")),
            None
        );
    }
    for absent in [
        "x-agentrq-auth-method",
        "x-agentrq-machine-session",
        "x-agentrq-resume",
    ] {
        assert_eq!(connection.header(absent), None);
    }
    gateway
        .says("Connected to AgentRQ; waiting for tasks...")
        .await;
}

#[tokio::test]
async fn passes_its_options_on_as_headers() {
    let mut server = Server::start().await;
    let workspace = Workspace::of(&server);
    let agent = fake_agent();
    let args = [
        "--model",
        "m-1",
        "--effort",
        "high",
        "--mode",
        "plan",
        "--permission-timeout",
        "0",
        "--auth-method",
        "key",
        "--",
        &agent,
        "--acp",
        "-x y",
    ];
    let mut gateway =
        Gateway::start_with(&workspace, &args, &[("AGENTRQ_MACHINE_SESSION", "77")]).await;
    let connection = server.welcome("c1").await;
    assert_eq!(connection.header("x-agentrq-agent-model"), Some("m-1"));
    assert_eq!(connection.header("x-agentrq-agent-effort"), Some("high"));
    assert_eq!(connection.header("x-agentrq-agent-mode"), Some("plan"));
    assert_eq!(connection.header("x-agentrq-permission-timeout"), Some("0"));
    assert_eq!(connection.header("x-agentrq-auth-method"), Some("key"));
    assert_eq!(connection.header("x-agentrq-machine-session"), Some("77"));

    let agent = gateway.agent().await;
    assert_eq!(agent.args, ["--acp", "-x y"]);
    assert_eq!(agent.cwd, workspace.dir.to_string_lossy());
    assert_eq!(
        agent.env("AGENTRQ_MACHINE_SESSION"),
        None,
        "a gateway the agent starts is not that session"
    );
}

#[tokio::test]
async fn an_agents_name_beyond_ascii_is_encoded_and_one_too_long_left_out() {
    let mut server = Server::start().await;
    for (name, told) in [
        ("ajan-日本".to_owned(), Some("ajan-%E6%97%A5%E6%9C%AC")),
        ("日".repeat(15), None),
    ] {
        let workspace = Workspace::of(&server);
        let file = format!("{name}{}", std::env::consts::EXE_SUFFIX);
        let agent = workspace.dir.join(file);
        place_agent(&agent);
        let args = ["--", agent.to_str().unwrap()];
        let _gateway = Gateway::start(&workspace, &args).await;
        let connection = server.welcome("c1").await;
        let header = connection.header("x-agentrq-agent");
        let header = header.map(|header| header.trim_end_matches(".exe"));
        assert_eq!(header, told, "{name}");
    }
}

#[tokio::test]
async fn a_folder_beyond_ascii_reaches_the_header_encoded_and_the_agent_as_it_is() {
    let mut server = Server::start().await;
    let workspace = Workspace::named("é 日本 100%");
    workspace.write(
        ".mcp.json",
        &json!({ "mcpServers": { "agentrq-workspace": entry(&server) } }).to_string(),
    );
    let mut gateway = Gateway::bridge(&workspace, &[]).await;
    let mut connection = server.welcome("c1").await;
    let header = connection.header("x-agentrq-cwd").unwrap().to_owned();
    assert!(
        header.ends_with("%C3%A9 %E6%97%A5%E6%9C%AC 100%25"),
        "{header}"
    );
    let mut agent = gateway.agent().await;
    connection.request(json!(1), "session/new", json!({})).await;
    assert_eq!(
        agent.expect("session/new").await["params"]["cwd"],
        *workspace.dir.to_string_lossy()
    );
}

#[tokio::test]
async fn moves_lines_both_ways_untouched() {
    let (_server, mut connection, _gateway, mut agent) = bridged().await;
    let odd = r#"{ "jsonrpc":"2.0", "z":1e400,"method":"x/y","big":12345678901234567890123,"u":"\u00e9é😀","params":{"b":1,"a":1.0} }"#;
    connection.send(odd).await;
    assert_eq!(agent.line().await, odd);
    agent.write(&format!("{odd}\n")).await;
    assert_eq!(connection.line().await, odd);

    // Lines come in pieces, several at once, with Windows line ends, or empty.
    agent.write("{\"a\":").await;
    agent.write("1}\r\n\n{\"b\":2}\n{\"c\"").await;
    agent.write(":3}\n").await;
    assert_eq!(connection.line().await, r#"{"a":1}"#);
    assert_eq!(connection.line().await, r#"{"b":2}"#);
    assert_eq!(connection.line().await, r#"{"c":3}"#);
}

#[tokio::test]
async fn sends_what_the_agent_said_before_the_welcome() {
    let mut server = Server::start().await;
    let workspace = Workspace::of(&server);
    let mut gateway = Gateway::bridge(&workspace, &[]).await;
    let mut agent = gateway.agent().await;
    agent.write("{\"early\":1}\n").await;
    let mut connection = server.welcome("c1").await;
    assert_eq!(connection.line().await, r#"{"early":1}"#);
}

#[tokio::test]
async fn drops_what_neither_side_may_send() {
    let (_server, mut connection, mut gateway, mut agent) = bridged().await;
    agent.write("{\"agentrqBridge\":\"bye\"}\n{\"jsonrpc\":\"2.0\",\"method\":\"agentrq/caughtUp\"}\n{\"ok\":1}\n").await;
    assert_eq!(connection.frame().await, Frame::Line(r#"{"ok":1}"#.into()));
    gateway
        .says("Dropped a line that looks like a bridge control frame from the agent.")
        .await;
    gateway
        .says(
            "Dropped a line that claims to be the gateway's own (agentrq/caughtUp) from the agent.",
        )
        .await;

    connection.send("{\"a\":\n1}").await;
    connection.send_binary(b"{}").await;
    connection
        .control(json!({ "agentrqBridge": "something new" }))
        .await;
    connection.send(r#"{"ok":2}"#).await;
    assert_eq!(agent.line().await, r#"{"ok":2}"#);
    gateway
        .says("Dropped a frame from AgentRQ that contains a newline.")
        .await;
    gateway.says("Dropped a binary frame from AgentRQ.").await;
}

#[tokio::test]
async fn drops_a_line_past_16_mib_and_carries_on() {
    let (_server, mut connection, mut gateway, mut agent) = bridged().await;
    let largest = format!("\"{}\"", "x".repeat(16 * 1024 * 1024 - 2));
    agent.write(&format!("{largest}\n")).await;
    assert!(
        connection.line().await == largest,
        "the largest line arrives whole"
    );
    agent.write(&format!("{largest}x\n{{\"ok\":1}}\n")).await;
    let told = connection.told("stderr").await;
    assert_eq!(
        told["lines"],
        json!(["acp-gateway dropped a line over 16 MiB from the agent"])
    );
    assert_eq!(connection.line().await, r#"{"ok":1}"#);
    gateway
        .says("Dropped a line over 16 MiB from the agent.")
        .await;
}

#[tokio::test]
async fn acknowledges_each_64_frames_and_otherwise_within_a_second() {
    let (_server, mut connection, _gateway, _agent) = bridged().await;
    connection.send("{}").await;
    assert_eq!(connection.told("ack").await["received"], 1);
    // By the clock alone, every burst but the first would wait a whole second.
    let started = std::time::Instant::now();
    for burst in 1..=10 {
        for _ in 0..64 {
            connection.send("{}").await;
        }
        let all = 1 + 64 * burst;
        let mut received = 0;
        while received < all {
            received = connection.told("ack").await["received"].as_u64().unwrap();
        }
        assert_eq!(received, all);
    }
    let took = started.elapsed();
    assert!(took < std::time::Duration::from_secs(5), "{took:?}");
}

#[tokio::test]
async fn gives_each_session_this_folder_and_the_servers_of_mcp_json() {
    let mut server = Server::start().await;
    // One without an Authorization header is asked whether it wants a sign-in,
    // which here would go out to the internet.
    let workspace = Workspace::with(json!({
        "agentrq-workspace": entry(&server),
        "files": { "command": "files-mcp", "args": ["--root", "/"], "env": { "KEY": "v" } },
        "docs": { "type": "http", "url": "https://docs.example/mcp", "headers": { "Authorization": "Bearer d" } },
        // No agent opens a socket for MCP.
        "socket": { "url": "wss://socket.example/mcp", "headers": { "Authorization": "Bearer s" } },
    }));
    let mut gateway = Gateway::bridge(&workspace, &[]).await;
    let mut connection = server.welcome("c1").await;
    let mut agent = gateway.agent().await;
    handshake(
        &mut connection,
        &mut agent,
        json!({ "mcpCapabilities": { "http": true } }),
    )
    .await;
    let theirs = json!([
        { "type": "http", "name": "agentrq-workspace", "url": "https://other.example", "headers": [] },
        { "type": "http", "name": "extra", "url": "https://extra.example", "headers": [] },
    ]);
    for method in [
        "session/new",
        "session/load",
        "session/resume",
        "session/fork",
    ] {
        let params =
            json!({ "sessionId": "s", "cwd": "/theirs", "mcpServers": theirs, "other": true });
        connection.request(json!(method), method, params).await;
        let params = &agent.expect(method).await["params"];
        assert_eq!(params["cwd"], *workspace.dir.to_string_lossy());
        assert_eq!(params["other"], true);
        let url = format!("http://{}/mcp/workspace?token=secret-token", server.addr);
        assert_eq!(
            params["mcpServers"],
            json!([
                { "type": "http", "name": "agentrq-workspace", "url": url, "headers": [] },
                { "name": "files", "command": "files-mcp", "args": ["--root", "/"], "env": [{ "name": "KEY", "value": "v" }] },
                { "type": "http", "name": "docs", "url": "https://docs.example/mcp", "headers": [{ "name": "Authorization", "value": "Bearer d" }] },
                { "type": "http", "name": "socket", "url": "https://socket.example/mcp", "headers": [{ "name": "Authorization", "value": "Bearer s" }] },
                { "type": "http", "name": "extra", "url": "https://extra.example", "headers": [] },
            ])
        );
    }
}

#[tokio::test]
async fn an_agent_that_speaks_no_http_gets_the_gateway_itself_as_a_stdio_server() {
    let mut server = Server::start().await;
    let workspace = Workspace::with(json!({
        "agentrq-workspace": entry(&server),
        "old": { "type": "sse", "url": "https://old.example/sse", "headers": { "Authorization": "Bearer t" } },
    }));
    let mut gateway = Gateway::bridge(&workspace, &[]).await;
    let mut connection = server.welcome("c1").await;
    let mut agent = gateway.agent().await;
    handshake(&mut connection, &mut agent, json!({})).await;
    let theirs = json!([{ "type": "http", "name": "extra", "url": "https://extra.example", "headers": [{ "name": "a", "value": "b" }] }]);
    connection
        .request(json!(2), "session/new", json!({ "mcpServers": theirs }))
        .await;
    let request = agent.expect("session/new").await;
    let servers = request["params"]["mcpServers"].as_array().unwrap();
    let names: Vec<_> = servers
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["agentrq-workspace", "old", "extra"]);
    for (server, (url, transport, headers)) in servers.iter().zip([
        (
            format!("http://{}/mcp/workspace?token=secret-token", server.addr),
            "http",
            "{}",
        ),
        (
            "https://old.example/sse".into(),
            "sse",
            r#"{"Authorization":"Bearer t"}"#,
        ),
        ("https://extra.example".into(), "http", r#"{"a":"b"}"#),
    ]) {
        assert!(server.get("type").is_none());
        assert_eq!(
            server["args"].as_array().unwrap().last().unwrap(),
            "--mcp-bridge"
        );
        assert!(std::path::Path::new(server["command"].as_str().unwrap()).is_absolute());
        assert_eq!(
            server["env"],
            json!([
                { "name": "ACP_GATEWAY_BRIDGE_URL", "value": url },
                { "name": "ACP_GATEWAY_BRIDGE_TRANSPORT", "value": transport },
                { "name": "ACP_GATEWAY_BRIDGE_HEADERS", "value": headers },
            ])
        );
    }
}

#[tokio::test]
async fn says_under_verbose_what_becomes_of_a_server_the_agent_may_not_reach() {
    for (bridging, old, new) in [
        ("1", "\"old\" is sse, which", "\"new\" is http, which"),
        (
            "0",
            "Not passing MCP server \"old\"",
            "\"new\" is http, which the agent does not advertise",
        ),
    ] {
        let mut server = Server::start().await;
        let workspace = Workspace::with(json!({
            "agentrq-workspace": entry(&server),
            "old": { "type": "sse", "url": "https://old.example/sse" },
            "new": { "type": "http", "url": "https://new.example/mcp" },
        }));
        let agent = fake_agent();
        let args = ["--verbose", "--", &agent];
        let env = [("ACP_GATEWAY_MCP_BRIDGE", bridging)];
        let mut gateway = Gateway::start_with(&workspace, &args, &env).await;
        let mut connection = server.welcome("c1").await;
        let mut agent = gateway.agent().await;
        let can = json!({ "mcpCapabilities": { "sse": false } });
        handshake(&mut connection, &mut agent, can).await;
        connection
            .request(json!(2), "session/new", json!({ "mcpServers": [] }))
            .await;
        let request = agent.expect("session/new").await;
        let servers = request["params"]["mcpServers"].as_array().unwrap();
        let has = |name: &str| servers.iter().any(|server| server["name"] == name);
        assert!(has("new"));
        assert_eq!(has("old"), bridging == "1");
        gateway.says(old).await;
        gateway.says(new).await;
    }
}

#[tokio::test]
async fn tells_the_terminal_of_the_task_its_approval_and_its_end() {
    let (_server, mut connection, mut gateway, mut agent) = ready().await;
    gateway.says("Agent ready: Fake Agent v1.2.3").await;
    open_session(&mut connection, &mut agent, "s1").await;
    connection
        .request(json!(3), "session/prompt", json!({ "sessionId": "s1", "prompt": [{ "type": "text", "text": "[Task t1]\nFix   the\nbug" }] }))
        .await;
    let prompt = agent.expect("session/prompt").await;
    gateway.says("[task t1] Fix the bug").await;

    agent
        .say(json!({ "jsonrpc": "2.0", "method": "session/update", "params": { "sessionId": "s1", "update": { "sessionUpdate": "tool_call", "toolCallId": "c1", "title": "Run ls" } } }))
        .await;
    agent
        .say(json!({ "jsonrpc": "2.0", "id": 9, "method": "session/request_permission", "params": { "sessionId": "s1", "toolCall": { "toolCallId": "c1" }, "options": [] } }))
        .await;
    connection.message().await;
    assert_eq!(connection.message().await["id"], 9);
    gateway
        .says("ACP Permission requested: Run ls (ID: c1)")
        .await;
    gateway
        .says("Waiting for human approval in the agentrq dashboard...")
        .await;
    connection
        .send(&json!({ "jsonrpc": "2.0", "id": 9, "result": { "outcome": { "outcome": "selected", "optionId": "allow" } } }).to_string())
        .await;
    agent.message().await;
    gateway.says("Permission verdict received: allow").await;

    agent
        .say(json!({ "jsonrpc": "2.0", "id": 10, "method": "elicitation/create", "params": { "sessionId": "s1", "mode": "url", "message": "Sign in" } }))
        .await;
    gateway
        .says("[acp] Elicitation requested (mode=url): Sign in")
        .await;
    agent
        .answer(&prompt, json!({ "stopReason": "end_turn" }))
        .await;
    gateway.says("[task t1] Finished: end_turn").await;
}

#[tokio::test]
async fn names_a_command_codex_left_running_when_it_was_stopped() {
    let (_server, mut connection, _gateway, mut agent) = bridged().await;
    connection.request(json!(1), "initialize", json!({})).await;
    let request = agent.expect("initialize").await;
    agent
        .answer(
            &request,
            json!({ "agentInfo": { "name": "@agentclientprotocol/codex-acp" } }),
        )
        .await;
    connection.message().await;
    open_session(&mut connection, &mut agent, "s1").await;
    connection
        .request(
            json!(3),
            "session/prompt",
            common::turn("t1", "turn-1", "s1"),
        )
        .await;
    let prompt = agent.expect("session/prompt").await;
    for (id, status) in [
        ("a", "in_progress"),
        ("b", "in_progress"),
        ("b", "completed"),
    ] {
        let update = json!({ "sessionUpdate": "tool_call", "toolCallId": id, "kind": "execute", "status": status, "rawInput": { "command": format!("sleep {id}") } });
        agent.say(json!({ "jsonrpc": "2.0", "method": "session/update", "params": { "sessionId": "s1", "update": update } })).await;
        connection.message().await;
    }
    agent
        .answer(&prompt, json!({ "stopReason": "cancelled" }))
        .await;
    let note = connection.message().await;
    assert_eq!(
        note["params"]["update"]["sessionUpdate"],
        "agent_message_chunk"
    );
    let text = note["params"]["update"]["content"]["text"]
        .as_str()
        .unwrap();
    assert!(
        text.contains("did not say that this command ended") && text.contains("```\nsleep a\n```"),
        "{text}"
    );
    assert!(!text.contains("sleep b"), "{text}");
    assert_eq!(connection.message().await["id"], 3);
}

#[tokio::test]
async fn keeps_agentrqs_name_for_the_turn_from_the_agent() {
    let (_server, mut connection, _gateway, mut agent) = ready().await;
    open_session(&mut connection, &mut agent, "s1").await;
    connection
        .request(
            json!(3),
            "session/prompt",
            common::turn("t1", "turn-1", "s1"),
        )
        .await;
    assert_eq!(
        agent.expect("session/prompt").await["params"],
        json!({ "sessionId": "s1", "prompt": PROMPT.clone() })
    );
    let mut params = common::turn("t1", "turn-2", "s1");
    params["_meta"]["theirs"] = json!(1);
    connection.request(json!(4), "session/prompt", params).await;
    assert_eq!(
        agent.expect("session/prompt").await["params"]["_meta"],
        json!({ "theirs": 1 })
    );
}

#[tokio::test]
async fn gives_up_only_when_agentrq_refuses_it_for_good() {
    let realm = Answer::new(401, "no").header("WWW-Authenticate", "Bearer realm=\"agentrq\"");
    for (answer, reason) in [
        (realm, "put the workspace's current token in .mcp.json"),
        (
            Answer::new(401, "not a workspace access token"),
            "put the workspace's current token in .mcp.json",
        ),
        (
            Answer::new(403, "workspace is archived"),
            "unarchive the workspace",
        ),
        (
            Answer::new(403, "this token is from another region, use x"),
            "point .mcp.json (or --acp-url) at the URL it names",
        ),
    ] {
        let server = Server::start().await;
        server.answer_plain([answer.clone()]);
        let gateway = Gateway::bridge(&Workspace::of(&server), &[]).await;
        let finished = gateway.finish().await;
        assert_eq!(finished.code, Some(1), "{answer:?}");
        let why = format!(
            "AgentRQ refused the workspace token (HTTP {}): {}. Giving up: ",
            answer.status,
            String::from_utf8_lossy(&answer.body)
        );
        assert!(
            finished.stderr.contains(&why) && finished.stderr.contains(reason),
            "{}",
            finished.stderr
        );
    }
}

#[tokio::test]
async fn goes_on_trying_while_agentrq_is_away() {
    let mut server = Server::start().await;
    server.answer_plain([Answer::new(503, "<h1>down</h1>"), Answer::new(426, "")]);
    server.refuse_upgrades([Answer::new(503, ""), Answer::new(502, "")]);
    let mut gateway = Gateway::bridge(&Workspace::of(&server), &[]).await;
    gateway.says("answers HTTP 503 instead of offering a WebSocket upgrade: <h1>down</h1>. Trying again until AgentRQ answers.").await;
    server.welcome("c1").await;
    gateway.says("AgentRQ answers again.").await;
}

#[tokio::test]
async fn an_answer_that_points_elsewhere_is_not_followed() {
    let mut server = Server::start().await;
    let elsewhere = Answer::new(302, "").header("Location", "/sign-in");
    server.answer_plain([elsewhere, Answer::new(426, "")]);
    let mut gateway = Gateway::bridge(&Workspace::of(&server), &[]).await;
    gateway
        .says("answers HTTP 302 instead of offering a WebSocket upgrade")
        .await;
    server.welcome("c1").await;
}

#[tokio::test]
async fn an_agent_faster_than_agentrq_is_held_up_until_that_reads_or_is_gone() {
    const LINES: usize = 30;
    let line = format!("{{\"x\":\"{}\"}}\n", "x".repeat(1024 * 1024));
    for gone in [false, true] {
        let (server, mut connection, mut gateway, mut agent) =
            connect_with(Server::start().await, &["--verbose"]).await;
        for _ in 0..LINES {
            agent.write(&line).await;
        }
        agent.complain("all is written").await;
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        assert!(!gateway.said().contains("all is written"));
        if gone {
            server.refuse_upgrades(vec![Answer::new(503, ""); 10]);
            connection.cut();
        } else {
            for _ in 0..LINES {
                assert_eq!(connection.line().await.len() + 1, line.len());
            }
        }
        gateway.says("all is written").await;
    }
}

#[tokio::test]
async fn shows_all_its_agent_says_when_asked_to() {
    let (_server, mut connection, mut gateway, mut agent) =
        connect_with(Server::start().await, &["--verbose"]).await;
    agent.complain("for nobody in particular").await;
    gateway.says("for nobody in particular").await;
    connection
        .request(json!(1), "session/new", json!({ "mcpServers": [] }))
        .await;
    agent.expect("session/new").await;
    let page = "Open https://sign.in/?redirect_uri=http%3A%2F%2F127.0.0.1%3A1%2Fback";
    agent.complain(page).await;
    gateway
        .says("[auth] The agent started browser sign-in during session setup")
        .await;
    agent.complain("and more").await;
    let said = gateway.says("and more").await;
    assert_eq!(said.matches(page).count(), 1, "{said}");
}

#[tokio::test]
async fn ends_when_agentrq_closes_it_for_good() {
    for (code, reason) in [(4002, "versions"), (4003, "log in"), (1008, "policy")] {
        let (_server, connection, gateway, mut agent) = bridged().await;
        connection.close(code, reason).await;
        let finished = gateway.finish().await;
        assert_eq!(finished.code, Some(1));
        let why = format!("AgentRQ closed the connection ({code}): {reason}");
        assert!(finished.stderr.contains(&why), "{}", finished.stderr);
        agent.gone().await;
    }
}

#[tokio::test]
async fn ends_with_the_reason_agentrq_gave() {
    let (_server, mut connection, gateway, _agent) = bridged().await;
    connection.control(json!({ "agentrqBridge": "error", "code": "workspace_archived", "message": "It is archived." })).await;
    connection.close(1000, "").await;
    let finished = gateway.finish().await;
    assert_eq!(finished.code, Some(1));
    assert!(
        finished.stderr.contains("[acp-gateway] It is archived."),
        "{}",
        finished.stderr
    );
}

#[cfg(unix)]
#[tokio::test]
async fn says_goodbye_and_ends_its_agent_when_it_is_stopped() {
    // The last is what a terminal sends that is closed.
    for signal in ["TERM", "INT", "HUP"] {
        let (_server, mut connection, gateway, mut agent) = bridged().await;
        gateway.signal(signal).await;
        connection.told("bye").await;
        assert_eq!(connection.closed().await, Some(1000));
        connection.cut();
        agent.gone().await;
        let finished = gateway.finish().await;
        assert_eq!(finished.code, Some(0));
        let why = format!("Received SIG{signal}, shutting down...");
        assert!(finished.stderr.contains(&why), "{}", finished.stderr);
    }
}
