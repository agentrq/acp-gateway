//! The command line: options, where `.mcp.json` comes from, and the registry.

use gateway_tests::{Answer, FileServer, Gateway, Server, Web, Workspace, entry, fake_agent};
use serde_json::{Value, json};

async fn run(workspace: &Workspace, args: &[&str]) -> gateway_tests::Finished {
    Gateway::start(workspace, args).await.finish().await
}

#[tokio::test]
async fn help_is_asked_for_or_earned() {
    for (args, code) in [
        (&["--help"][..], 0),
        (&["-h"], 0),
        (&["--agent", "x", "--help"], 0),
        (&[], 1),
        (&["--verbose"], 1),
    ] {
        let finished = run(&Workspace::empty(), args).await;
        assert_eq!(finished.code, Some(code), "{args:?}");
        for part in [
            "bridges an ACP agent to an agentrq workspace.",
            "USAGE",
            "--permission-timeout <min>",
            "--mcp-login <name>",
            "--mcp-logout <name>",
            "EXAMPLES",
        ] {
            assert!(finished.stdout.contains(part), "{args:?}: {part}");
        }
        assert_eq!(finished.stderr, "");
    }
}

#[tokio::test]
async fn warns_of_an_option_without_its_value_and_refuses_another_protocol() {
    let agent = fake_agent();
    let args = [
        "--model",
        "--effort",
        "--mode",
        "--mcp-json",
        "--acp-url",
        "--acp-version",
        "1",
        "--",
        &agent,
    ];
    let finished = run(&Workspace::empty(), &args).await;
    assert_eq!(finished.code, Some(1));
    for warning in [
        "[acp] Warning: --model provided without a valid model identifier; ignoring.",
        "[acp] Warning: --effort provided without a level; ignoring.",
        "[acp] Warning: --mode provided without a mode id; ignoring.",
        "[acp-gateway] Warning: --mcp-json provided without a path; ignoring.",
        "[acp-gateway] Warning: --acp-url provided without a URL; ignoring.",
        "[acp-gateway] Could not find .mcp.json",
    ] {
        assert!(
            finished.stderr.contains(warning),
            "{warning} is not in {}",
            finished.stderr
        );
    }
    for args in [&["--acp-version", "2", "--", "x"][..], &["--acp-version"]] {
        let finished = run(&Workspace::empty(), args).await;
        assert_eq!(finished.code, Some(1));
        assert!(
            finished
                .stderr
                .contains("--acp-version must be 1, the only version supported")
        );
    }
}

#[tokio::test]
async fn says_that_it_starts_and_as_what() {
    let finished = run(&Workspace::empty(), &["--", "x"]).await;
    assert!(
        finished
            .stdout
            .starts_with("Starting [acp-gateway] @agentrq/acp-gateway v"),
        "{}",
        finished.stdout
    );
}

#[tokio::test]
async fn names_what_is_wrong_with_a_config() {
    for (text, why) in [
        ("{", "is not valid JSON"),
        ("{}", "defines no MCP servers under \"mcpServers\"."),
        (
            r#"{"mcpServers":{"a":{"type":"ws","url":"x"}}}"#,
            "has transport \"ws\", which this gateway cannot hand to an agent. Use one of: http, sse, stdio.",
        ),
        (
            r#"{"mcpServers":{"a":{"type":"sse"}}}"#,
            "is sse but has no url.",
        ),
        (r#"{"mcpServers":{"a":{}}}"#, "is stdio but has no command."),
        (
            r#"{"mcpServers":{"a":{"command":"x"}}}"#,
            "No HTTP MCP server found in .mcp.json",
        ),
        (
            r#"{"mcpServers":{"a":{"url":"http://127.0.0.1:1/mcp"}}}"#,
            "needs the workspace token from .mcp.json",
        ),
    ] {
        let workspace = Workspace::empty();
        workspace.write("given.json", text);
        let finished = run(
            &workspace,
            &["--mcp-json", "given.json", "--", &fake_agent()],
        )
        .await;
        assert_eq!(finished.code, Some(1), "{text}");
        assert!(finished.stderr.contains(why), "{text}: {}", finished.stderr);
    }
    let finished = run(&Workspace::empty(), &["--mcp-json", "gone.json", "--", "x"]).await;
    assert_eq!(finished.code, Some(1));
    assert!(
        finished
            .stderr
            .contains("Could not read the MCP config at "),
        "{}",
        finished.stderr
    );
}

#[tokio::test]
async fn says_where_a_config_is_broken_and_not_what_is_there() {
    let workspace = Workspace::empty();
    workspace.write("given.json", r#"{"key":"sk-secret",}"#);
    // The one that is used is of another workspace.
    workspace.write("../.mcp.json", r#"{"key":sk-secret}"#);
    workspace.write("../../.mcp.json", r#"{"mcpServers":{"a":{"command":"x"}}}"#);

    let given = run(&workspace, &["--mcp-json", "given.json", "--", "x"]).await;
    let found = run(&workspace, &["--", "x"]).await;
    for finished in [&given, &found] {
        let said = &finished.stderr;
        assert_eq!(finished.code, Some(1), "{said}");
        assert!(!said.contains("sk-secret"), "{said}");
    }
    let place = "line 1 column 20";
    assert!(given.stderr.contains(place), "{}", given.stderr);
    let passed_over: Vec<_> = found
        .stderr
        .lines()
        .filter(|line| line.contains("Passing over"))
        .collect();
    // Nothing is said of the folders that have none.
    assert_eq!(passed_over.len(), 1, "{}", found.stderr);
    let near = workspace.dir.parent().unwrap().join(".mcp.json");
    let why = format!(
        "[config] Passing over {}, which is not valid JSON",
        near.display()
    );
    assert!(passed_over[0].starts_with(&why), "{}", found.stderr);
    assert!(
        found.stderr.contains("No HTTP MCP server found"),
        "{}",
        found.stderr
    );
}

/// The token the gateway connects with.
async fn token_used(server: &mut Server, workspace: &Workspace, args: &[&str]) -> String {
    let _gateway = Gateway::bridge(workspace, args).await;
    loop {
        // The other servers are asked whether they want a sign-in.
        let asked = server.preflight().await;
        if asked.path == "/api/acp/v1" {
            return asked.headers["authorization"].clone();
        }
    }
}

#[tokio::test]
async fn finds_its_workspace_among_the_servers() {
    let mut server = Server::start().await;
    let addr = server.addr.clone();
    let named = |token: &str| json!({ "url": format!("http://{addr}/mcp?token={token}") });
    let order = [
        "agentrq-workspace",
        "AgentRQ-0an2BXTfpGj",
        "acp-gateway",
        "my agentrq",
        "other",
    ];
    let all: Vec<_> = order
        .iter()
        .rev()
        .enumerate()
        .map(|(i, name)| (*name, named(&format!("t{}", 4 - i))))
        .collect();
    for first in 0..order.len() {
        let servers: serde_json::Map<String, Value> = all
            .iter()
            .take(order.len() - first)
            .map(|(name, entry)| ((*name).to_owned(), entry.clone()))
            .collect();
        let used = token_used(&mut server, &Workspace::with(Value::Object(servers)), &[]).await;
        assert_eq!(used, format!("Bearer t{first}"), "{}", order[first]);
    }
}

#[tokio::test]
async fn looks_three_folders_up_and_prefers_the_file_it_is_given() {
    let mut server = Server::start().await;
    let addr = server.addr.clone();
    let config = |token: &str| {
        let url = format!("http://{addr}/mcp?token={token}");
        json!({ "mcpServers": { "agentrq-workspace": { "url": url } } }).to_string()
    };
    let workspace = Workspace::empty();
    workspace.write("../../../.mcp.json", &config("above"));
    assert_eq!(
        token_used(&mut server, &workspace, &[]).await,
        "Bearer above"
    );
    workspace.write("../.mcp.json", "not json");
    assert_eq!(
        token_used(&mut server, &workspace, &[]).await,
        "Bearer above"
    );
    workspace.write("folder/.mcp.json", &config("given"));
    assert_eq!(
        token_used(&mut server, &workspace, &["--mcp-json", "folder"]).await,
        "Bearer given"
    );
}

#[tokio::test]
async fn takes_the_token_from_a_header_and_the_endpoint_from_an_option() {
    let mut server = Server::start().await;
    let workspace = Workspace::with(json!({
        "agentrq-workspace": { "url": "https://agentrq.invalid/mcp", "headers": { "authorization": "Bearer from-header" } },
    }));
    let url = format!("ws://{}/elsewhere", server.addr);
    let _gateway = Gateway::bridge(&workspace, &["--acp-url", &url]).await;
    let asked = server.preflight().await;
    assert_eq!(
        (asked.path.as_str(), asked.headers["authorization"].as_str()),
        ("/elsewhere", "Bearer from-header")
    );
    assert_eq!(server.connection().await.path(), "/elsewhere");

    let finished = run(&workspace, &["--acp-url", "no url", "--", &fake_agent()]).await;
    assert_eq!(finished.code, Some(1));
    assert!(
        finished
            .stderr
            .contains("cannot work out the AgentRQ endpoint from \"no url\"; pass --acp-url")
    );
}

/// A registry with an agent of each kind, for every platform.
fn registry() -> Value {
    let on_all = |build: &Value| {
        let mut all = serde_json::Map::new();
        for os in ["darwin", "linux", "windows"] {
            for arch in ["aarch64", "x86_64"] {
                all.insert(format!("{os}-{arch}"), build.clone());
            }
        }
        Value::Object(all)
    };
    let checked = json!({ "archive": "https://x.invalid/a.zip", "sha256": "00", "cmd": "./a" });
    let unchecked = json!({ "archive": "https://x.invalid/a.zip", "cmd": "./a" });
    json!({ "version": "1.2.3", "agents": [
        { "id": "both", "name": "Both", "version": "1", "description": "", "distribution": { "npx": { "package": "p@1" }, "uvx": { "package": "q" }, "binary": on_all(&unchecked) } },
        { "id": "checked", "name": "Checked", "version": "1", "description": "", "distribution": { "binary": on_all(&checked) } },
        { "id": "unchecked", "name": "Unchecked", "version": "1", "description": "", "distribution": { "binary": on_all(&unchecked) } },
        { "id": "elsewhere", "name": "Elsewhere", "version": "1", "description": "", "distribution": { "binary": { "plan9-mips": checked } } },
    ] })
}

#[tokio::test]
async fn lists_the_registry_for_people_and_for_programs() {
    let files = FileServer::start(Answer::new(200, &registry().to_string())).await;
    let finished = run(
        &Workspace::empty(),
        &["--list-agents", "--registry-url", &files.url],
    )
    .await;
    assert_eq!((finished.code, &*finished.stderr), (Some(0), ""));
    assert!(
        finished
            .stdout
            .starts_with("ACP registry v1.2.3 — 4 agents (this machine: "),
        "{}",
        finished.stdout
    );
    for row in [
        "\n  both                   Both — npx, uvx, binary\n",
        "\n  checked                Checked — binary\n",
        "\n  unchecked              Unchecked — binary, unverified\n",
        "\n  elsewhere              Elsewhere — unavailable on this platform\n",
        "\n\nRun one with: acp-gateway --agent <id>\n",
    ] {
        assert!(
            finished.stdout.contains(row),
            "{row:?} is not in {}",
            finished.stdout
        );
    }

    let finished = run(
        &Workspace::empty(),
        &["--list-agents", "--json", "--registry-url", &files.url],
    )
    .await;
    let expected = json!({ "agents": [
        { "id": "both", "name": "Both", "runtimes": ["npx", "uvx", "binary"] },
        { "id": "checked", "name": "Checked", "runtimes": ["binary"] },
        { "id": "unchecked", "name": "Unchecked", "runtimes": ["binary"], "unverified": true },
        { "id": "elsewhere", "name": "Elsewhere", "runtimes": [] },
    ] });
    assert_eq!(finished.stdout, format!("{expected}\n"));
}

#[tokio::test]
async fn asks_the_acp_projects_registry_unless_told_otherwise() {
    // A proxy is told where a request is to go, and lets none out.
    let mut proxy = Web::start().await;
    let url = proxy.url.clone();
    let env = [("NODE_USE_ENV_PROXY", "1"), ("HTTPS_PROXY", &*url)];
    for args in [&["--list-agents"][..], &["--agent-info", "--agent", "x"]] {
        let gateway = Gateway::start_with(&Workspace::empty(), args, &env).await;
        let registry = "cdn.agentclientprotocol.com:443";
        let asked = proxy.asked_for("CONNECT", registry).await;
        asked.answer(Answer::new(403, "")).await;
        let finished = gateway.finish().await;
        assert_eq!(finished.code, Some(1), "{args:?}: {}", finished.stderr);
    }
}

#[tokio::test]
async fn refuses_an_agent_it_cannot_run() {
    let server = Server::start().await;
    let workspace = Workspace::with(json!({ "agentrq-workspace": entry(&server) }));
    let files = FileServer::start(Answer::new(200, &registry().to_string())).await;
    for (id, why) in [
        (
            "nobody",
            "No agent \"nobody\" in the ACP registry. Run --list-agents to see what it publishes.",
        ),
        (
            "elsewhere",
            "The ACP registry publishes no build of \"elsewhere\" for ",
        ),
        ("unchecked", "publishes no sha256 for \"unchecked\""),
    ] {
        let finished = run(&workspace, &["--agent", id, "--registry-url", &files.url]).await;
        assert_eq!(finished.code, Some(1), "{id}");
        assert!(finished.stderr.contains(why), "{id}: {}", finished.stderr);
    }
    let finished = run(
        &workspace,
        &[
            "--list-models",
            "--json",
            "--agent",
            "checked",
            "--registry-url",
            &files.url,
        ],
    )
    .await;
    assert_eq!(finished.code, Some(0));
    assert_eq!(
        finished.stdout,
        "{\"agent\":\"checked\",\"models\":[],\"installed\":false}\n"
    );

    let files = FileServer::start(Answer::new(200, "{}")).await;
    let finished = run(&workspace, &["--agent", "x", "--registry-url", &files.url]).await;
    assert!(
        finished
            .stderr
            .contains("did not return an ACP registry index."),
        "{}",
        finished.stderr
    );
}
