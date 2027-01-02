//! Signing an agent in with someone at the terminal.
#![cfg(unix)]
#![allow(clippy::unwrap_used, reason = "a test's panic is its failure report")]

use gateway_tests::{
    Agent, At, Connection, Finished, Gateway, Server, Workspace, fake_agent, within,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};

const PROMPT: &str = "[auth] Press Enter once you have finished signing in: ";
const PASTE: &str = "[auth] Address the browser ended up on: ";

/// Starts `args` at a terminal with an agent that knows these ways to sign in.
async fn start(args: &[&str], methods: Value) -> (Gateway, Agent) {
    let mut gateway = Gateway::at_terminal(&Workspace::empty(), args).await;
    let agent = greet(&mut gateway, methods).await;
    (gateway, agent)
}

/// Takes the gateway's next agent as far as its first request.
async fn greet(gateway: &mut Gateway, methods: Value) -> Agent {
    let mut agent = gateway.agent().await;
    let request = agent.expect("initialize").await;
    let said = &request["params"]["clientCapabilities"];
    assert_eq!(said["auth"], json!({ "terminal": true }));
    let answer = json!({ "protocolVersion": 1, "authMethods": methods });
    agent.answer(&request, answer).await;
    agent
}

/// The check at the end of every sign-in: a new agent that accepts a session.
async fn accept(mut gateway: Gateway) -> Finished {
    let mut agent = greet(&mut gateway, json!([])).await;
    let request = agent.expect("session/new").await;
    agent.answer(&request, json!({ "sessionId": "s" })).await;
    agent.gone().await;
    let finished = gateway.finish().await;
    assert_eq!(finished.code, Some(0), "{}", finished.stderr);
    finished
}

async fn refuse(agent: &mut Agent, request: &Value, message: &str) {
    let error = json!({ "code": -32000, "message": message });
    agent
        .say(json!({ "jsonrpc": "2.0", "id": request["id"], "error": error }))
        .await;
}

fn browser() -> Value {
    json!([{ "id": "browser", "name": "Browser" }])
}

#[tokio::test]
async fn a_terminal_sign_in_is_chosen_and_has_the_terminal() {
    let methods = json!([
        { "id": "browser", "name": "Browser" },
        { "id": "tty", "name": "Terminal", "type": "terminal", "args": ["--sign-in"], "env": { "HOW": "here" } },
    ]);
    let (mut gateway, mut agent) = start(&["--login"], methods).await;
    gateway.says("  2. Terminal (tty) [terminal login]").await;
    gateway
        .says("[auth] Choose a method [1-2, default 1]: ")
        .await;
    gateway.type_("3\r");
    gateway
        .says("[auth] \"3\" is not one of the listed methods.\n[auth] Choose")
        .await;
    gateway.type_("2\r");
    let mut login = gateway.agent().await;
    assert_eq!(login.args, ["--sign-in"]);
    assert_eq!(login.env("HOW"), Some("here"));
    gateway.type_("my name\n");
    assert_eq!(login.line().await, "my name");
    login.complain("Welcome").await;
    gateway.says("Welcome").await;
    login.exit(0).await;
    agent.gone().await;
    let finished = accept(gateway).await;
    let said = "[auth] Logged in with \"Terminal\" (tty): the agent accepts a session.";
    assert!(finished.stderr.contains(said), "{}", finished.stderr);
}

#[tokio::test]
async fn a_terminal_sign_in_that_fails_says_so() {
    let methods = json!([{ "id": "tty", "name": "Terminal", "type": "terminal" }]);
    let (gateway, mut agent) = start(&["--login"], methods).await;
    let mut gateway = gateway;
    gateway.agent().await.exit(3).await;
    agent.gone().await;
    let finished = gateway.finish().await;
    assert_eq!(finished.code, Some(1));
    for said in [
        "Terminal login \"tty\" failed (",
        "run the same --login again",
    ] {
        assert!(finished.stderr.contains(said), "{}", finished.stderr);
    }
}

#[tokio::test]
async fn giving_up_the_choice_ends_it() {
    let methods = json!([{ "id": "a", "name": "A" }, { "id": "b", "name": "B" }]);
    let (mut gateway, mut agent) = start(&["--login"], methods).await;
    gateway.says("Choose a method").await;
    for answer in ["c", "0"] {
        gateway.type_(&format!("{answer}\r"));
        let refused = format!("\"{answer}\" is not one of the listed methods.\n[auth] Choose");
        gateway.says(&refused).await;
    }
    gateway.type_("3\r");
    agent.gone().await;
    let finished = gateway.finish().await;
    assert_eq!(finished.code, Some(1));
    assert!(
        finished.stderr.contains("No usable authentication method."),
        "{}",
        finished.stderr
    );
}

#[tokio::test]
async fn an_empty_answer_takes_the_first_and_an_id_its_own() {
    for (keys, id) in [("\r", "a"), ("b\r", "b")] {
        let methods = json!([{ "id": "a", "name": "A" }, { "id": "b", "name": "B" }]);
        let (mut gateway, mut agent) = start(&["--login"], methods).await;
        gateway.says("default 1]: ").await;
        gateway.type_(keys);
        let request = agent.expect("authenticate").await;
        assert_eq!(request["params"]["methodId"], id);
        agent.answer(&request, json!({})).await;
        agent.gone().await;
        accept(gateway).await;
    }
}

/// Someone who cannot see a question, or cannot answer it, is not asked.
#[tokio::test]
async fn half_a_terminal_is_none() {
    for place in [At::Stdin, At::Stderr] {
        let mut gateway = Gateway::at(place, &Workspace::empty(), &["--login"]).await;
        let mut agent = gateway.agent().await;
        let request = agent.expect("initialize").await;
        let said = &request["params"]["clientCapabilities"]["auth"];
        assert_eq!(said, &json!({ "terminal": false }), "{place:?}");
        let methods = json!([
            { "id": "tty", "name": "Terminal", "type": "terminal" }, { "id": "browser", "name": "Browser" },
        ]);
        let answer = json!({ "protocolVersion": 1, "authMethods": methods });
        agent.answer(&request, answer).await;
        let request = agent.expect("authenticate").await;
        assert_eq!(request["params"]["methodId"], "browser", "{place:?}");
        refuse(&mut agent, &request, "no").await;
        agent.gone().await;
        assert_eq!(gateway.finish().await.code, Some(1), "{place:?}");
    }
}

#[tokio::test]
async fn a_sign_in_program_that_is_not_there_says_so() {
    let workspace = Workspace::empty();
    let program = workspace.dir.join("agent");
    std::os::unix::fs::symlink(fake_agent(), &program).unwrap();
    // The fake agent that comes after this is only an argument of it.
    let args = ["--login", "--", "./agent"];
    let mut gateway = Gateway::at_terminal(&workspace, &args).await;
    let mut agent = gateway.agent().await;
    std::fs::remove_file(&program).unwrap();
    let request = agent.expect("initialize").await;
    let methods = json!([{ "id": "tty", "name": "Terminal", "type": "terminal" }]);
    let answer = json!({ "protocolVersion": 1, "authMethods": methods });
    agent.answer(&request, answer).await;
    agent.gone().await;
    let finished = gateway.finish().await;
    assert_eq!(finished.code, Some(1));
    let said = "[acp-gateway] Terminal login \"tty\" failed to start: ";
    assert!(finished.stderr.contains(said), "{}", finished.stderr);
}

/// A server on this machine for a browser to come back to, and the line an
/// agent shows that names it.
async fn redirect() -> (TcpListener, String, String) {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = server.local_addr().unwrap().to_string();
    let line = format!(
        "Open https://sign.in/?client=x&redirect_uri=http%3A%2F%2F{}%2Fback&state=s",
        address.replace(':', "%3A")
    );
    (server, address, line)
}

/// The next request to that server, and the connection to answer it on.
async fn take_request(server: &TcpListener) -> (TcpStream, String) {
    let (mut browser, _) = within("the redirect", server.accept()).await.unwrap();
    let mut asked = Vec::new();
    while !asked.ends_with(b"\r\n\r\n") {
        asked.push(within("the request", browser.read_u8()).await.unwrap());
    }
    (browser, String::from_utf8(asked).unwrap())
}

/// Waits until the terminal takes whole lines, or keys.
async fn takes_lines(gateway: &Gateway, lines: bool) {
    within("the terminal", async {
        while gateway.takes_lines() != lines {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await;
}

/// Waits until it has said `text` so often.
async fn says_times(gateway: &Gateway, text: &str, times: usize) {
    within(text, async {
        while gateway.said().matches(text).count() < times {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await;
}

#[tokio::test]
async fn a_browser_elsewhere_is_carried_back() {
    let (server, address, line) = redirect().await;
    let (mut gateway, mut agent) = start(&["--login"], browser()).await;
    let request = agent.expect("authenticate").await;
    agent.complain(&line).await;
    gateway.says(PASTE).await;
    gateway.type_("http://elsewhere.example/back?code=1\r");
    gateway
        .says(&format!(
            "[auth] That is not an address on {address}/back with a code in it.\n{PASTE}"
        ))
        .await;
    // Longer than a terminal takes as one line.
    let code = "c".repeat(6000);
    gateway.type_(&format!("http://{address}/back?code={code}&state=s\r"));
    let (mut browser, asked) = take_request(&server).await;
    assert!(
        asked.starts_with(&format!("GET /back?code={code}&state=s HTTP/1.1\r\n")),
        "{asked}"
    );
    let elsewhere =
        "HTTP/1.1 302 Found\r\nlocation: http://127.0.0.1:1/\r\ncontent-length: 0\r\n\r\n";
    browser.write_all(elsewhere.as_bytes()).await.unwrap();
    gateway
        .says("[auth] Handed the sign-in to the agent; waiting for it to finish.")
        .await;
    agent.answer(&request, json!({})).await;
    agent.gone().await;
    accept(gateway).await;
}

#[tokio::test]
async fn an_address_is_read_whole_and_asked_for_three_times() {
    let (_server, address, line) = redirect().await;
    let (mut gateway, mut agent) = start(&["--login"], browser()).await;
    let request = agent.expect("authenticate").await;
    // Half of it names a port too, but another one.
    let (half, rest) = line.split_at(line.find("%2Fback").unwrap() - 1);
    agent.mutter(half).await;
    gateway.says(half).await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(!gateway.said().contains("another computer"));
    agent.complain(rest).await;
    gateway
        .says(&format!("Its last page, on {address}, "))
        .await;
    let wrong = format!("[auth] That is not an address on {address}/back with a code in it.\n");
    for refused in 1..=3 {
        says_times(&gateway, PASTE, refused).await;
        gateway.type_("nowhere\r");
        says_times(&gateway, &wrong, refused).await;
    }
    takes_lines(&gateway, true).await;
    agent.answer(&request, json!({})).await;
    agent.gone().await;
    let finished = accept(gateway).await;
    assert_eq!(finished.stderr.matches(PASTE).count(), 3);
}

#[tokio::test]
async fn a_browser_here_needs_no_help() {
    let (server, address, line) = redirect().await;
    let (mut gateway, mut agent) = start(&["--login"], browser()).await;
    let request = agent.expect("authenticate").await;
    agent.complain(&line).await;
    gateway.says(PASTE).await;
    agent.answer(&request, json!({})).await;
    agent.gone().await;
    accept(gateway).await;

    // Whoever does not want to paste can go on without.
    let (mut gateway, mut agent) = start(&["--login"], browser()).await;
    let request = agent.expect("authenticate").await;
    agent.complain(&line).await;
    gateway.says(PASTE).await;
    gateway.type_("\x03");
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    agent.answer(&request, json!({})).await;
    agent.gone().await;
    accept(gateway).await;

    // One that hangs up at once.
    tokio::spawn(async move { while server.accept().await.is_ok() {} });
    let (mut gateway, mut agent) = start(&["--login"], browser()).await;
    let request = agent.expect("authenticate").await;
    agent.complain(&line).await;
    gateway.says(PASTE).await;
    gateway.type_(&format!("http://{address}/back?code=secret\r"));
    gateway
        .says(&format!("[auth] Could not reach the agent at {address} ("))
        .await;
    agent.answer(&request, json!({})).await;
    agent.gone().await;
    let finished = accept(gateway).await;
    let after = finished.stderr.split("Could not reach").nth(1).unwrap();
    assert!(!after.contains("secret"), "{after}");
}

#[tokio::test]
async fn a_page_to_sign_in_at_is_waited_for() {
    let (mut gateway, mut agent) = start(&["--login"], browser()).await;
    let request = agent.expect("authenticate").await;
    for (id, keys, action) in [
        ("a", "\r", "accept"),
        ("b", "\x03", "cancel"),
        ("c", "", "accept"),
    ] {
        let url = format!("https://sign.in/{id}");
        let params = json!({ "mode": "url", "message": "Code 12-34", "url": url, "elicitationId": id, "requestId": request["id"] });
        agent
            .say(json!({ "jsonrpc": "2.0", "id": id, "method": "elicitation/create", "params": params }))
            .await;
        let said = gateway.says(&format!("    {url}\n\n{PROMPT}")).await;
        assert!(
            said.contains("[auth] Code 12-34\n[auth] Open this URL to continue:"),
            "{said}"
        );
        if keys.is_empty() {
            // One nobody waits for changes nothing.
            for id in ["other", id] {
                let params = json!({ "elicitationId": id });
                agent
                    .say(json!({ "jsonrpc": "2.0", "method": "elicitation/complete", "params": params }))
                    .await;
            }
            gateway
                .says("[auth] The agent reports this login as finished.")
                .await;
        }
        gateway.type_(keys);
        let answer = agent.message().await;
        assert_eq!(
            (&answer["id"], &answer["result"]),
            (&json!(id), &json!({ "action": action }))
        );
    }
    agent.answer(&request, json!({})).await;
    agent.gone().await;
    accept(gateway).await;
}

#[tokio::test]
async fn the_command_a_method_names_runs_first() {
    let methods = json!([{ "id": "cli", "name": "CLI", "description": "Run `fake-agent login` in the terminal" }]);
    let (mut gateway, mut agent) = start(&["--login", "cli"], methods).await;
    let mut login = gateway.agent().await;
    assert_eq!(login.args, ["login"]);
    login.exit(0).await;
    let request = agent.expect("authenticate").await;
    agent.answer(&request, json!({})).await;
    agent.gone().await;
    accept(gateway).await;
}

#[tokio::test]
async fn the_command_a_refusal_names_runs_once() {
    for accepted in [true, false] {
        let (mut gateway, mut agent) = start(&["--login"], browser()).await;
        let request = agent.expect("authenticate").await;
        agent.answer(&request, json!({})).await;
        agent.gone().await;
        let mut second = greet(&mut gateway, json!([])).await;
        let request = second.expect("session/new").await;
        let refusal = "Authentication required: run `fake-agent login`";
        refuse(&mut second, &request, refusal).await;
        second.gone().await;
        gateway.agent().await.exit(0).await;
        if accepted {
            accept(gateway).await;
            continue;
        }
        let mut third = greet(&mut gateway, json!([])).await;
        let request = third.expect("session/new").await;
        refuse(&mut third, &request, refusal).await;
        third.gone().await;
        let finished = gateway.finish().await;
        assert_eq!(finished.code, Some(1));
        let said = format!("The agent still refuses to start a session after the login: {refusal}");
        assert!(finished.stderr.contains(&said), "{}", finished.stderr);
    }
}

#[tokio::test]
async fn listing_models_says_why_it_still_cannot() {
    let (gateway, mut agent) = start(&["--list-models"], browser()).await;
    let request = agent.expect("session/new").await;
    refuse(&mut agent, &request, "Authentication required").await;
    let request = agent.expect("authenticate").await;
    agent.answer(&request, json!({})).await;
    let request = agent.expect("session/new").await;
    refuse(&mut agent, &request, "Auth again").await;
    agent.gone().await;
    let finished = gateway.finish().await;
    assert_eq!((finished.code, &*finished.stdout), (Some(1), ""));
    assert!(
        finished.stderr.contains("[acp-gateway] Auth again"),
        "{}",
        finished.stderr
    );
}

#[tokio::test]
async fn listing_models_signs_in_where_that_is_needed() {
    for named in [false, true] {
        let (mut gateway, mut agent) = start(&["--list-models"], browser()).await;
        let request = agent.expect("session/new").await;
        refuse(&mut agent, &request, "Authentication required").await;
        let request = agent.expect("authenticate").await;
        agent.answer(&request, json!({})).await;
        let mut request = agent.expect("session/new").await;
        if named {
            refuse(&mut agent, &request, "Auth needed, run 'fake-agent login'").await;
            gateway.agent().await.exit(0).await;
            request = agent.expect("session/new").await;
        }
        agent.answer(&request, json!({ "sessionId": "s" })).await;
        agent.gone().await;
        let finished = gateway.finish().await;
        assert_eq!(finished.code, Some(0), "{}", finished.stderr);
        assert!(
            finished
                .stdout
                .starts_with("No configurable models advertised by")
        );
        let said = "[auth] Logged in with \"Browser\" (browser): the agent accepts a session.";
        assert!(finished.stderr.contains(said), "{}", finished.stderr);
    }
}

#[tokio::test]
async fn being_stopped_at_a_question_gives_the_terminal_back() {
    let (mut gateway, mut agent) = start(&["--login"], browser()).await;
    let request = agent.expect("authenticate").await;
    let params = json!({ "mode": "url", "message": "m", "url": "https://sign.in", "elicitationId": "e", "requestId": request["id"] });
    agent
        .say(json!({ "jsonrpc": "2.0", "id": 1, "method": "elicitation/create", "params": params }))
        .await;
    gateway.says(PROMPT).await;
    within("the question", async {
        while gateway.takes_lines() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await;
    gateway.terminate().await;
    agent.gone().await;
    within("the terminal", async {
        while !gateway.takes_lines() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await;
    // By the signal itself, or a shell script would go on with what comes next.
    assert_eq!(gateway.finish().await.code, None);
}

#[tokio::test]
async fn an_agent_that_goes_takes_its_question_with_it() {
    let (mut gateway, mut agent) = start(&["--login"], browser()).await;
    let request = agent.expect("authenticate").await;
    let params = json!({ "mode": "url", "message": "m", "url": "https://sign.in", "elicitationId": "e", "requestId": request["id"] });
    agent
        .say(json!({ "jsonrpc": "2.0", "id": 1, "method": "elicitation/create", "params": params }))
        .await;
    gateway.says(PROMPT).await;
    takes_lines(&gateway, false).await;
    agent.exit(0).await;
    takes_lines(&gateway, true).await;
    let finished = gateway.finish().await;
    assert_eq!(finished.code, Some(1));
    assert!(
        finished
            .stderr
            .contains("[acp-gateway] ACP connection closed"),
        "{}",
        finished.stderr
    );
}

#[tokio::test]
async fn a_sign_in_program_ends_with_the_gateway() {
    let methods = json!([{ "id": "tty", "name": "Terminal", "type": "terminal" }]);
    let (mut gateway, mut agent) = start(&["--login"], methods).await;
    let mut login = gateway.agent().await;
    gateway.take_keys();
    gateway.terminate().await;
    login.gone().await;
    agent.gone().await;
    takes_lines(&gateway, true).await;
    assert_eq!(gateway.finish().await.code, None);
}

/// A gateway at a terminal that is connected to AgentRQ.
async fn bridged() -> (Server, Connection, Gateway, Agent) {
    let mut server = Server::start_old().await;
    let mut gateway = Gateway::at_terminal(&Workspace::of(&server), &[]).await;
    let connection = server.welcome("c1").await;
    let agent = gateway.agent().await;
    (server, connection, gateway, agent)
}

async fn needs_sign_in(mut connection: Connection) {
    let error = json!({ "agentrqBridge": "error", "code": "auth_required", "message": "Sign in." });
    connection.control(error).await;
    connection.close(4003, "sign in").await;
}

#[tokio::test]
async fn a_connected_agent_is_signed_in_at_the_terminal() {
    let (mut server, connection, mut gateway, mut agent) = bridged().await;
    needs_sign_in(connection).await;
    gateway
        .says("[acp-gateway] The agent needs a login AgentRQ cannot run; logging it in at this terminal.")
        .await;
    assert!(!gateway.said().contains("Sign in."), "it is done here");
    agent.gone().await;

    let methods =
        json!([{ "id": "tty", "name": "Terminal", "type": "terminal", "args": ["--sign-in"] }]);
    let mut agent = greet(&mut gateway, methods).await;
    let mut login = gateway.agent().await;
    assert_eq!(login.args, ["--sign-in"]);
    gateway.type_("my name\n");
    assert_eq!(login.line().await, "my name");
    login.exit(0).await;
    agent.gone().await;
    let mut agent = greet(&mut gateway, json!([])).await;
    let request = agent.expect("session/new").await;
    agent.answer(&request, json!({ "sessionId": "s" })).await;
    agent.gone().await;

    // It goes on with an agent of its own, and does not ask twice.
    let connection = server.welcome("c2").await;
    let mut agent = gateway.agent().await;
    needs_sign_in(connection).await;
    agent.gone().await;
    let finished = gateway.finish().await;
    assert_eq!(finished.code, Some(1));
    assert!(
        finished.stderr.contains("[acp-gateway] Sign in."),
        "{}",
        finished.stderr
    );
}

#[tokio::test]
async fn a_sign_in_that_fails_ends_the_bridge() {
    let (_server, connection, mut gateway, mut agent) = bridged().await;
    needs_sign_in(connection).await;
    agent.gone().await;
    let mut agent = greet(&mut gateway, browser()).await;
    let request = agent.expect("authenticate").await;
    refuse(&mut agent, &request, "no such user").await;
    agent.gone().await;
    let finished = gateway.finish().await;
    assert_eq!(finished.code, Some(1));
    let said = finished.stderr.split("The login did not work: ").nth(1);
    assert!(
        said.unwrap().contains("no such user"),
        "{}",
        finished.stderr
    );
}

#[tokio::test]
async fn a_bridge_told_to_end_ends_its_sign_in() {
    let (_server, connection, mut gateway, mut agent) = bridged().await;
    needs_sign_in(connection).await;
    agent.gone().await;
    let methods = json!([{ "id": "tty", "name": "Terminal", "type": "terminal" }]);
    let mut agent = greet(&mut gateway, methods).await;
    let mut login = gateway.agent().await;
    gateway.take_keys();
    gateway.terminate().await;
    login.gone().await;
    agent.gone().await;
    takes_lines(&gateway, true).await;
    assert_eq!(gateway.finish().await.code, Some(0));
}

#[tokio::test]
async fn a_connected_agents_browser_is_carried_back() {
    let (server, address, line) = redirect().await;
    let (_agentrq, mut connection, mut gateway, mut agent) = bridged().await;
    connection
        .request(json!(1), "authenticate", json!({ "methodId": "web" }))
        .await;
    let request = agent.expect("authenticate").await;
    agent.complain(&line).await;
    gateway.says(PASTE).await;
    gateway.type_(&format!("http://{address}/back?code=1\r"));
    let (mut browser, asked) = take_request(&server).await;
    assert!(
        asked.starts_with("GET /back?code=1 HTTP/1.1\r\n"),
        "{asked}"
    );
    let ok = "HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n";
    browser.write_all(ok.as_bytes()).await.unwrap();
    gateway.says("[auth] Handed the sign-in to the agent").await;
    agent.answer(&request, json!({})).await;
    gateway.says("[auth] Logged in with \"web\".").await;
    connection.message().await;

    // One that the browser here finishes takes the question back.
    connection
        .request(
            json!(2),
            "session/new",
            json!({ "cwd": "/", "mcpServers": [] }),
        )
        .await;
    let request = agent.expect("session/new").await;
    agent.complain(&line).await;
    gateway
        .says(
            "[auth] The agent started browser sign-in during session setup; waiting for sign-in...",
        )
        .await;
    gateway.says(PASTE).await;
    takes_lines(&gateway, false).await;
    agent.answer(&request, json!({ "sessionId": "s" })).await;
    takes_lines(&gateway, true).await;
    gateway.terminate().await;
    agent.gone().await;
    assert_eq!(gateway.finish().await.code, Some(0));
}

#[tokio::test]
async fn a_sign_in_at_the_terminal_ends_the_question_for_a_browser() {
    let (_, _, line) = redirect().await;
    let (_server, mut connection, mut gateway, mut agent) = bridged().await;
    connection.request(json!(1), "session/new", json!({})).await;
    agent.expect("session/new").await;
    agent.complain(&line).await;
    gateway.says(PASTE).await;
    takes_lines(&gateway, false).await;
    needs_sign_in(connection).await;
    agent.gone().await;
    let methods = json!([{ "id": "a", "name": "A" }, { "id": "b", "name": "B" }]);
    let mut agent = greet(&mut gateway, methods).await;
    gateway.says("default 1]: ").await;
    takes_lines(&gateway, false).await;
    gateway.type_("2\r");
    let request = agent.expect("authenticate").await;
    assert_eq!(request["params"]["methodId"], "b");
}

#[tokio::test]
async fn a_sign_in_gives_the_agent_before_it_time_to_go() {
    for told_to_end in [false, true] {
        let mut server = Server::start_old().await;
        let workspace = Workspace::of(&server);
        let mut gateway = Gateway::at_terminal_with_stubborn_agent(&workspace).await;
        let connection = server.welcome("c1").await;
        let _agent = gateway.agent().await;
        needs_sign_in(connection).await;
        gateway.says("logging it in at this terminal.").await;
        let soon = std::time::Duration::from_millis(800);
        let early = tokio::time::timeout(soon, gateway.agent()).await;
        assert!(early.is_err(), "the last agent may hold what it needs");
        if told_to_end {
            gateway.terminate().await;
            assert_eq!(gateway.finish().await.code, Some(0));
        } else {
            greet(&mut gateway, json!([])).await;
        }
    }
}

/// Such a gateway would be suspended, bridge and all, if it asked anything.
#[tokio::test]
async fn nobody_is_asked_while_it_runs_in_the_background() {
    let mut server = Server::start_old().await;
    let mut gateway = Gateway::at(At::Background, &Workspace::of(&server), &[]).await;
    let mut connection = server.welcome("c1").await;
    let mut agent = gateway.agent().await;
    connection.request(json!(1), "session/new", json!({})).await;
    agent.expect("session/new").await;
    let (_, _, line) = redirect().await;
    agent.complain(&line).await;
    gateway
        .says("no interactive terminal is attached; run `acp-gateway --login` to re-authenticate.")
        .await;
    needs_sign_in(connection).await;
    agent.gone().await;
    let finished = gateway.finish().await;
    assert_eq!(finished.code, Some(1));
    assert!(
        finished.stderr.contains("[acp-gateway] Sign in."),
        "{}",
        finished.stderr
    );
    assert!(!finished.stderr.contains(PASTE), "{}", finished.stderr);
}

#[tokio::test]
async fn what_was_typed_before_answers_nothing() {
    let (_server, connection, mut gateway, mut agent) = bridged().await;
    gateway.type_("\n");
    needs_sign_in(connection).await;
    agent.gone().await;
    let methods = json!([{ "id": "a", "name": "A" }, { "id": "b", "name": "B" }]);
    let mut agent = greet(&mut gateway, methods).await;
    gateway.says("default 1]: ").await;
    takes_lines(&gateway, false).await;
    gateway.type_("2\r");
    let request = agent.expect("authenticate").await;
    assert_eq!(request["params"]["methodId"], "b");
    agent.exit(1).await;
    assert_eq!(gateway.finish().await.code, Some(1));
}
