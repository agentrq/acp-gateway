//! `--mcp-bridge`: an MCP server that is reached by HTTP, for an agent that
//! only starts its own.
#![allow(
    clippy::unwrap_used,
    clippy::needless_pass_by_value,
    reason = "a test's panic is its failure report, and it writes its JSON in place"
)]

use gateway_tests::{Answer, Asked, Gateway, Web, Workspace};
use serde_json::{Value, json};

const URL: &str = "ACP_GATEWAY_BRIDGE_URL";
const TRANSPORT: &str = "ACP_GATEWAY_BRIDGE_TRANSPORT";
const HEADERS: &str = "ACP_GATEWAY_BRIDGE_HEADERS";
const TOKENS: &str = "ACP_GATEWAY_BRIDGE_TOKENS";
const TOKEN_KEY: &str = "ACP_GATEWAY_BRIDGE_TOKEN_KEY";

fn call(id: impl Into<Value>, method: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id.into(), "method": method, "params": {} })
}

fn result(id: impl Into<Value>, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id.into(), "result": result })
}

fn opened() -> Value {
    json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })
}

fn session(id: &str) -> Answer {
    let answer = result(0, json!({ "protocolVersion": "2025-06-18" }));
    Answer::new(200, &answer.to_string())
        .header("Content-Type", "application/json")
        .header("Mcp-Session-Id", id)
}

/// A bridge with its server.
struct Bridge {
    web: Web,
    gateway: Gateway,
}

impl Bridge {
    async fn start(env: &[(&str, &str)]) -> Self {
        let web = Web::start().await;
        let url = format!("{}/mcp?key=secret", web.url);
        let env = [&[(URL, &*url)], env].concat();
        let gateway = Gateway::stdio(&Workspace::empty(), &env).await;
        Self { web, gateway }
    }

    /// One whose session `one` is open, with what the server would say on its
    /// own refused.
    async fn open() -> Self {
        let mut bridge = Self::start(&[]).await;
        bridge.tell(call(0, "initialize")).await;
        bridge
            .posted("initialize")
            .await
            .answer(session("one"))
            .await;
        assert_eq!(bridge.line().await["id"], 0);
        bridge.tell(opened()).await;
        let asked = bridge.posted("notifications/initialized").await;
        asked.answer(Answer::new(202, "")).await;
        bridge.refuse_listener().await;
        bridge
    }

    async fn refuse_listener(&mut self) {
        let listener = self.web.asked_for("GET", "/mcp?key=secret").await;
        listener.answer(Answer::new(405, "")).await;
    }

    async fn tell(&mut self, message: Value) {
        self.gateway.tell(&message.to_string()).await;
    }

    async fn posted(&mut self, method: &str) -> Asked {
        let asked = self.web.asked_for("POST", "/mcp?key=secret").await;
        assert_eq!(asked.json()["method"], method);
        asked
    }

    async fn line(&mut self) -> Value {
        serde_json::from_str(&self.gateway.line().await).unwrap()
    }

    /// Closes stdin, and lets the server hear that `session` is over.
    async fn end(mut self, session: &str) {
        self.gateway.hang_up();
        let over = self.web.asked_for("DELETE", "/mcp?key=secret").await;
        assert_eq!(over.header("mcp-session-id"), Some(session));
        over.answer(Answer::new(200, "")).await;
        let finished = self.gateway.finish().await;
        assert_eq!(finished.code, Some(0), "{}", finished.stderr);
    }

    /// Closes stdin. The server hears nothing of it, as it has no session.
    async fn end_unheard(mut self) {
        self.gateway.hang_up();
        let finished = self.gateway.finish().await;
        assert_eq!(finished.code, Some(0), "{}", finished.stderr);
        assert!(self.web.is_quiet());
    }

    /// Lets the server take the agent's handshake into session `id`.
    async fn renew(&mut self, id: &str) {
        self.posted("initialize").await.answer(session(id)).await;
        let asked = self.posted("notifications/initialized").await;
        assert_eq!(asked.header("mcp-session-id"), Some(id));
        asked.answer(Answer::new(202, "")).await;
    }

    /// Answers the next `count` calls in session `id`, and refuses its listener,
    /// in any order.
    async fn serve(&mut self, id: &str, count: usize) {
        for _ in 0..=count {
            let asked = self.web.asked().await;
            assert_eq!(asked.header("mcp-session-id"), Some(id));
            if asked.head.method == "GET" {
                asked.answer(Answer::new(405, "")).await;
            } else {
                let id = asked.json()["id"].clone();
                asked.say(result(id, json!("done"))).await;
            }
        }
    }
}

#[tokio::test]
async fn messages_go_both_ways_in_one_session() {
    let mut bridge = Bridge::start(&[(HEADERS, r#"{"X-Team":"a","X-Number":5}"#)]).await;
    bridge.tell(call(0, "initialize")).await;
    // Nothing is sent before the answer, which names the session.
    bridge.tell(opened()).await;
    let asked = bridge.posted("initialize").await;
    assert_eq!(asked.header("mcp-session-id"), None);
    assert_eq!(
        asked.header("accept"),
        Some("application/json, text/event-stream")
    );
    assert_eq!(asked.header("content-type"), Some("application/json"));
    assert!(bridge.web.is_quiet());
    asked.answer(session("one")).await;
    assert_eq!(
        bridge.line().await["result"]["protocolVersion"],
        "2025-06-18"
    );

    let asked = bridge.posted("notifications/initialized").await;
    for (name, value) in [
        ("mcp-session-id", "one"),
        ("mcp-protocol-version", "2025-06-18"),
        ("x-team", "a"),
        ("x-number", "5"),
    ] {
        assert_eq!(asked.header(name), Some(value), "{name}");
    }
    asked.answer(Answer::new(202, "")).await;
    let listener = bridge.web.asked_for("GET", "/mcp?key=secret").await;
    assert_eq!(listener.header("mcp-session-id"), Some("one"));
    assert_eq!(listener.header("accept"), Some("text/event-stream"));
    let mut listener = listener.stream(&[]).await;
    let news = json!({ "jsonrpc": "2.0", "method": "notifications/tools/list_changed" });
    listener.message(news.clone()).await;
    assert_eq!(bridge.line().await, news);

    bridge.tell(call("a", "tools/call")).await;
    let asked = bridge.posted("tools/call").await;
    assert_eq!(asked.json(), call("a", "tools/call"));
    let mut stream = asked.stream(&[]).await;
    let progress = json!({ "jsonrpc": "2.0", "method": "notifications/progress", "params": {} });
    stream.message(progress.clone()).await;
    assert_eq!(bridge.line().await, progress);
    stream.message(result("a", json!({ "text": "é\n" }))).await;
    stream.end().await;
    assert_eq!(bridge.line().await, result("a", json!({ "text": "é\n" })));
    bridge.end("one").await;
    listener.left().await;
}

#[tokio::test]
async fn calls_do_not_wait_for_each_other() {
    let mut bridge = Bridge::open().await;
    bridge.tell(call(1, "tools/call")).await;
    let slow = bridge.posted("tools/call").await;
    bridge.tell(call(2, "ping")).await;
    bridge.posted("ping").await.say(result(2, json!({}))).await;
    assert_eq!(bridge.line().await["id"], 2);
    // What is still under way is waited for when the agent says no more.
    bridge.gateway.hang_up();
    slow.say(result(1, json!({}))).await;
    assert_eq!(bridge.line().await["id"], 1);
    bridge.end("one").await;
}

#[tokio::test]
async fn several_answers_come_as_several_lines() {
    let mut bridge = Bridge::open().await;
    bridge.tell(call(1, "ping")).await;
    let asked = bridge.posted("ping").await;
    let news = json!({ "jsonrpc": "2.0", "method": "news" });
    let both = json!([news, result(1, json!({}))]);
    let both = serde_json::to_string_pretty(&both).unwrap();
    asked.answer(Answer::new(200, &both)).await;
    assert_eq!(bridge.line().await, news);
    assert_eq!(bridge.line().await, result(1, json!({})));
    bridge.end("one").await;
}

#[tokio::test]
async fn a_call_that_fails_is_answered_with_an_error() {
    let mut bridge = Bridge::open().await;
    let own = json!({ "jsonrpc": "2.0", "id": 1, "error": { "code": 7, "message": "own" } });
    bridge.tell(call(1, "ping")).await;
    let asked = bridge.posted("ping").await;
    asked.answer(Answer::new(400, &own.to_string())).await;
    assert_eq!(bridge.line().await, own);

    bridge.tell(call(2, "ping")).await;
    let asked = bridge.posted("ping").await;
    asked.answer(Answer::new(502, "the proxy\nis lost")).await;
    let error = bridge.line().await;
    assert_eq!(
        (&error["id"], &error["error"]["code"]),
        (&json!(2), &json!(-32603))
    );
    let message = error["error"]["message"].as_str().unwrap();
    assert!(
        message.ends_with("answered HTTP 502: the proxy\nis lost"),
        "{message}"
    );

    // One that breaks off still says that it is none.
    bridge.tell(call(3, "ping")).await;
    let asked = bridge.posted("ping").await;
    asked
        .send("HTTP/1.1 500 No\r\nContent-Length: 100\r\n\r\nhalf")
        .await;
    let error = bridge.line().await;
    assert_eq!(
        (&error["id"], &error["error"]["code"]),
        (&json!(3), &json!(-32603))
    );

    // Nobody waits for an answer to these.
    bridge.tell(opened()).await;
    let asked = bridge.posted("notifications/initialized").await;
    asked.answer(Answer::new(507, "")).await;
    bridge.gateway.says("answered HTTP 507").await;
    bridge.gateway.tell("no json").await;
    bridge.gateway.says("Dropped a line that is not JSON").await;
    bridge.end("one").await;
}

#[tokio::test]
async fn a_server_that_is_not_there_is_an_error_too() {
    let workspace = Workspace::empty();
    let server = (URL, "http://127.0.0.1:1");
    let mut older = Gateway::stdio(&workspace, &[server, (TRANSPORT, "sse")]).await;
    older.tell(&call(1, "initialize").to_string()).await;
    let error = older.line().await;
    assert!(
        error.contains("Could not reach http://127.0.0.1:1: "),
        "{error}"
    );
    older.hang_up();
    assert_eq!(older.finish().await.code, Some(0));
    let mut gateway = Gateway::stdio(&workspace, &[server]).await;
    gateway.tell(&call(1, "initialize").to_string()).await;
    let error: Value = serde_json::from_str(&gateway.line().await).unwrap();
    let message = error["error"]["message"].as_str().unwrap();
    assert!(
        message.starts_with("Could not reach http://127.0.0.1:1: "),
        "{message}"
    );
    gateway.hang_up();
    assert_eq!(gateway.finish().await.code, Some(0));
}

#[tokio::test]
async fn a_bridge_without_a_server_says_why() {
    for (env, why) in [
        (&[][..], "ACP_GATEWAY_BRIDGE_URL is not set"),
        (
            &[(URL, "http://h"), (HEADERS, "[1]")],
            "ACP_GATEWAY_BRIDGE_HEADERS is not a JSON object",
        ),
    ] {
        let finished = Gateway::stdio(&Workspace::empty(), env)
            .await
            .finish()
            .await;
        assert_eq!(finished.code, Some(1));
        assert!(finished.stderr.contains(why), "{}", finished.stderr);
        assert_eq!(finished.stdout, "");
    }
}

#[tokio::test]
async fn a_login_is_read_again_for_every_request() {
    for key in [None, Some("another")] {
        let workspace = Workspace::empty();
        let web = Web::start().await;
        let url = format!("{}/mcp?key=secret", web.url);
        let save = |token: &str| {
            let logins = json!({
                key.unwrap_or(&url): { "accessToken": token },
                "none of its business": { "accessToken": "x" },
            });
            workspace.write("logins.json", &logins.to_string())
        };
        let file = save("first");
        let file = file.to_str().unwrap();
        let own = r#"{"Authorization":"Bearer stale"}"#;
        let mut env = vec![(URL, &*url), (TOKENS, file), (HEADERS, own)];
        env.extend(key.map(|key| (TOKEN_KEY, key)));
        let gateway = Gateway::stdio(&workspace, &env).await;
        let mut bridge = Bridge { web, gateway };
        bridge.tell(call(0, "initialize")).await;
        let asked = bridge.posted("initialize").await;
        assert_eq!(asked.header("authorization"), Some("Bearer first"));
        asked.answer(session("one")).await;
        bridge.line().await;
        save("second");
        bridge.tell(call(1, "ping")).await;
        let asked = bridge.posted("ping").await;
        assert_eq!(asked.header("authorization"), Some("Bearer second"));
        asked.say(result(1, json!({}))).await;
        bridge.line().await;
        // A login by another name is not taken for it.
        let others = json!({ key.map_or("another", |_| &url): { "accessToken": "x" } });
        workspace.write("logins.json", &others.to_string());
        bridge.tell(call(2, "ping")).await;
        let asked = bridge.posted("ping").await;
        assert_eq!(asked.header("authorization"), None);
        asked.say(result(2, json!({}))).await;
        bridge.line().await;
        bridge.end("one").await;
    }
}

#[tokio::test]
async fn what_the_transport_needs_is_not_up_to_who_configures_it() {
    let own =
        r#"{"accept":"text/html","ACCEPT":"image/png","content-type":"text/plain","X-Own":"1"}"#;
    let mut bridge = Bridge::start(&[(HEADERS, own)]).await;
    bridge.tell(call(1, "ping")).await;
    let asked = bridge.posted("ping").await;
    for (name, value) in [
        ("accept", "application/json, text/event-stream"),
        ("content-type", "application/json"),
        ("x-own", "1"),
    ] {
        assert_eq!(asked.header(name), Some(value), "{name}");
        assert_eq!(asked.head.times(name), 1, "{name}");
    }
    asked.say(result(1, json!({}))).await;
    assert_eq!(bridge.line().await["id"], 1);
    bridge.end_unheard().await;
}

#[tokio::test]
async fn a_session_the_server_lost_is_replaced_unseen() {
    let mut bridge = Bridge::open().await;
    bridge.tell(call(1, "tools/call")).await;
    bridge.tell(call(2, "tools/call")).await;
    let first = bridge.posted("tools/call").await;
    let second = bridge.posted("tools/call").await;
    first.answer(Answer::new(404, "gone")).await;
    let asked = bridge.posted("initialize").await;
    assert_eq!(asked.header("mcp-session-id"), None);
    assert_eq!(asked.json(), call(0, "initialize"));
    bridge
        .gateway
        .says("The server no longer holds the session: starting a new one.")
        .await;
    second.answer(Answer::new(404, "gone")).await;
    asked.answer(session("two")).await;
    let asked = bridge.posted("notifications/initialized").await;
    assert_eq!(asked.header("mcp-session-id"), Some("two"));
    asked.answer(Answer::new(202, "")).await;
    // The listener and both calls, in any order.
    for _ in 0..3 {
        let asked = bridge.web.asked().await;
        assert_eq!(asked.header("mcp-session-id"), Some("two"));
        if asked.head.method == "GET" {
            asked.answer(Answer::new(405, "")).await;
        } else {
            let id = asked.json()["id"].clone();
            asked.say(result(id, json!("done"))).await;
        }
    }
    for _ in 0..2 {
        assert_eq!(bridge.line().await["result"], "done");
    }
    bridge.end("two").await;
}

#[tokio::test]
async fn a_lost_session_that_cannot_be_replaced_is_tried_again_with_the_next_call() {
    let mut bridge = Bridge::open().await;
    bridge.tell(call(1, "ping")).await;
    bridge
        .posted("ping")
        .await
        .answer(Answer::new(404, "gone"))
        .await;
    bridge
        .posted("initialize")
        .await
        .answer(Answer::new(503, ""))
        .await;
    let error = bridge.line().await;
    let message = error["error"]["message"].as_str().unwrap();
    assert!(message.ends_with("answered HTTP 404: gone"), "{message}");
    bridge.gateway.says("Could not start a new session: ").await;

    bridge.tell(call(2, "ping")).await;
    bridge
        .posted("ping")
        .await
        .answer(Answer::new(404, "gone"))
        .await;
    // One that does not hear the agent out is closed again.
    bridge
        .posted("initialize")
        .await
        .answer(session("two"))
        .await;
    let asked = bridge.posted("notifications/initialized").await;
    asked.answer(Answer::new(500, "")).await;
    let over = bridge.web.asked_for("DELETE", "/mcp?key=secret").await;
    assert_eq!(over.header("mcp-session-id"), Some("two"));
    over.answer(Answer::new(200, "")).await;
    assert_eq!(bridge.line().await["error"]["code"], -32603);

    bridge.tell(call(3, "ping")).await;
    bridge
        .posted("ping")
        .await
        .answer(Answer::new(404, "gone"))
        .await;
    bridge
        .posted("initialize")
        .await
        .answer(session("three"))
        .await;
    let asked = bridge.posted("notifications/initialized").await;
    asked.answer(Answer::new(202, "")).await;
    for _ in 0..2 {
        let asked = bridge.web.asked().await;
        if asked.head.method == "GET" {
            asked.answer(Answer::new(405, "")).await;
        } else {
            assert_eq!(asked.header("mcp-session-id"), Some("three"));
            asked.say(result(3, json!({}))).await;
        }
    }
    assert_eq!(bridge.line().await, result(3, json!({})));
    bridge.end("three").await;
}

#[tokio::test]
async fn a_call_that_finds_out_later_gets_a_try_of_its_own() {
    for opens in [false, true] {
        let mut bridge = Bridge::open().await;
        bridge.tell(call(1, "ping")).await;
        bridge.tell(call(2, "ping")).await;
        let (first, second) = (bridge.posted("ping").await, bridge.posted("ping").await);
        first.answer(Answer::new(404, "gone")).await;
        let asked = bridge.posted("initialize").await;
        if opens {
            // It makes a session, but does not let the agent in.
            asked.answer(session("closed")).await;
            let asked = bridge.posted("notifications/initialized").await;
            asked.answer(Answer::new(500, "")).await;
            let over = bridge.web.asked_for("DELETE", "/mcp?key=secret").await;
            assert_eq!(over.header("mcp-session-id"), Some("closed"));
            over.answer(Answer::new(200, "")).await;
        } else {
            asked.answer(Answer::new(503, "")).await;
        }
        assert_eq!(bridge.line().await["error"]["code"], -32603);

        // The server is back by the time it refuses the other one.
        second.answer(Answer::new(404, "gone")).await;
        bridge.renew("two").await;
        bridge.serve("two", 1).await;
        assert_eq!(bridge.line().await["result"], "done");
        bridge.end("two").await;
    }
}

#[tokio::test]
async fn what_is_said_while_a_session_is_replaced_goes_to_the_new_one() {
    let mut bridge = Bridge::open().await;
    bridge.tell(call(1, "ping")).await;
    let asked = bridge.posted("ping").await;
    asked.answer(Answer::new(404, "gone")).await;
    let opening = bridge.posted("initialize").await;
    // The new session takes nothing before the agent's whole handshake.
    bridge.tell(call(2, "ping")).await;
    let meanwhile = bridge.posted("ping").await;
    assert_eq!(meanwhile.header("mcp-session-id"), Some("one"));
    meanwhile.answer(Answer::new(404, "gone")).await;
    opening.answer(session("two")).await;
    let opened = bridge.posted("notifications/initialized").await;
    bridge.tell(call(3, "ping")).await;
    let meanwhile = bridge.posted("ping").await;
    assert_eq!(meanwhile.header("mcp-session-id"), Some("one"));
    meanwhile.answer(Answer::new(404, "gone")).await;
    opened.answer(Answer::new(202, "")).await;
    bridge.serve("two", 3).await;
    for _ in 0..3 {
        assert_eq!(bridge.line().await["result"], "done");
    }
    bridge.end("two").await;
}

#[tokio::test]
async fn a_late_answer_does_not_bring_a_replaced_session_back() {
    let mut bridge = Bridge::open().await;
    bridge.tell(call(1, "ping")).await;
    let late = bridge.posted("ping").await;
    bridge.tell(call(2, "ping")).await;
    let asked = bridge.posted("ping").await;
    asked.answer(Answer::new(404, "gone")).await;
    // This handshake names no version, so the one before holds.
    let asked = bridge.posted("initialize").await;
    let answer = Answer::new(200, &result(0, json!({})).to_string());
    asked.answer(answer.header("Mcp-Session-Id", "two")).await;
    let asked = bridge.posted("notifications/initialized").await;
    asked.answer(Answer::new(202, "")).await;
    bridge.serve("two", 1).await;
    assert_eq!(bridge.line().await["id"], 2);

    let answer = Answer::new(200, &result(1, json!({})).to_string());
    late.answer(answer.header("Mcp-Session-Id", "one")).await;
    assert_eq!(bridge.line().await["id"], 1);
    bridge.tell(call(3, "ping")).await;
    let asked = bridge.posted("ping").await;
    assert_eq!(asked.header("mcp-session-id"), Some("two"));
    assert_eq!(asked.header("mcp-protocol-version"), Some("2025-06-18"));
    asked.say(result(3, json!({}))).await;
    assert_eq!(bridge.line().await["id"], 3);
    bridge.end("two").await;
}

#[tokio::test]
async fn what_a_lost_session_was_to_bring_is_not_waited_for() {
    let mut bridge = Bridge::start(&[]).await;
    bridge.tell(call(0, "initialize")).await;
    bridge
        .posted("initialize")
        .await
        .answer(session("one"))
        .await;
    bridge.line().await;
    bridge.tell(opened()).await;
    let asked = bridge.posted("notifications/initialized").await;
    asked.answer(Answer::new(202, "")).await;
    let listener = bridge.web.asked_for("GET", "/mcp?key=secret").await;
    let _listener = listener.stream(&[]).await;
    // Its answer is to come with what the server says on its own.
    bridge.tell(call(1, "tools/call")).await;
    let asked = bridge.posted("tools/call").await;
    asked.answer(Answer::new(202, "")).await;
    // The bridge has that before the next comes.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    bridge.tell(call(2, "ping")).await;
    let asked = bridge.posted("ping").await;
    asked.answer(Answer::new(404, "gone")).await;
    bridge.renew("two").await;
    // The new session's stream stays open, and brings nothing of it.
    let mut listeners = Vec::new();
    for _ in 0..2 {
        let asked = bridge.web.asked().await;
        if asked.head.method == "GET" {
            listeners.push(asked.stream(&[]).await);
        } else {
            asked.say(result(2, json!("done"))).await;
        }
    }
    let mut lines = [bridge.line().await, bridge.line().await];
    lines.sort_by_key(|line| line["id"].as_i64());
    assert_eq!(lines[0]["error"]["code"], -32603);
    assert_eq!(lines[1], result(2, json!("done")));
    bridge.end("two").await;
}

#[tokio::test]
async fn the_agent_may_start_another_session_itself() {
    let mut bridge = Bridge::open().await;
    bridge.tell(call(1, "initialize")).await;
    let answer = result(1, json!({ "protocolVersion": "2025-11-25" }));
    let answer = Answer::new(200, &answer.to_string()).header("Mcp-Session-Id", "two");
    bridge.posted("initialize").await.answer(answer).await;
    assert_eq!(bridge.line().await["id"], 1);
    bridge.tell(call(2, "ping")).await;
    let asked = bridge.posted("ping").await;
    assert_eq!(asked.header("mcp-session-id"), Some("two"));
    assert_eq!(asked.header("mcp-protocol-version"), Some("2025-11-25"));
    asked.say(result(2, json!({}))).await;
    assert_eq!(bridge.line().await["id"], 2);
    bridge.end("two").await;
}

#[tokio::test]
async fn a_call_starts_one_session_at_most() {
    let mut bridge = Bridge::open().await;
    bridge.tell(call(1, "ping")).await;
    let asked = bridge.posted("ping").await;
    asked.answer(Answer::new(404, "gone")).await;
    bridge.renew("two").await;
    for _ in 0..2 {
        let asked = bridge.web.asked().await;
        let status = if asked.head.method == "GET" { 405 } else { 404 };
        asked.answer(Answer::new(status, "again")).await;
    }
    let error = bridge.line().await;
    let message = error["error"]["message"].as_str().unwrap();
    assert!(message.ends_with("answered HTTP 404: again"), "{message}");
    // Nor does the agent's own handshake start one.
    bridge.tell(call(2, "initialize")).await;
    let asked = bridge.posted("initialize").await;
    asked.answer(Answer::new(404, "")).await;
    assert_eq!(bridge.line().await["id"], 2);
    bridge.end("two").await;

    // Where there is no session none was lost.
    let mut bridge = Bridge::start(&[]).await;
    for (id, method) in [(0, "initialize"), (1, "ping"), (2, "initialize")] {
        bridge.tell(call(id, method)).await;
        let asked = bridge.posted(method).await;
        asked.answer(Answer::new(404, "")).await;
        assert_eq!(bridge.line().await["error"]["code"], -32603);
    }
    bridge.end_unheard().await;
}

#[tokio::test]
async fn a_handshake_is_read_however_it_is_answered() {
    let mut bridge = Bridge::start(&[]).await;
    bridge.tell(call(0, "initialize")).await;
    bridge
        .posted("initialize")
        .await
        .answer(session("one"))
        .await;
    bridge.line().await;
    bridge.tell(call(1, "ping")).await;
    let asked = bridge.posted("ping").await;
    asked.answer(Answer::new(404, "gone")).await;
    // Behind another message, and without saying that it is JSON.
    let news = json!({ "jsonrpc": "2.0", "method": "news" });
    let answer = json!([news, result(0, json!({ "protocolVersion": "2025-11-25" }))]);
    let answer = Answer::new(200, &answer.to_string()).header("Mcp-Session-Id", "two");
    bridge.posted("initialize").await.answer(answer).await;
    // The agent never said that it is ready, so the server is not told so.
    for _ in 0..2 {
        let asked = bridge.web.asked().await;
        if asked.head.method == "GET" {
            asked.answer(Answer::new(405, "")).await;
            continue;
        }
        assert_eq!(asked.json(), call(1, "ping"));
        assert_eq!(asked.header("mcp-session-id"), Some("two"));
        assert_eq!(asked.header("mcp-protocol-version"), Some("2025-11-25"));
        asked.say(result(1, json!({}))).await;
    }
    assert_eq!(bridge.line().await, result(1, json!({})));
    bridge.end("two").await;
}

#[tokio::test]
async fn a_server_that_does_not_hear_the_end_changes_nothing() {
    let mut bridge = Bridge::open().await;
    bridge.gateway.hang_up();
    // It hangs up without a word.
    drop(bridge.web.asked_for("DELETE", "/mcp?key=secret").await);
    let finished = bridge.gateway.finish().await;
    assert_eq!(finished.code, Some(0), "{}", finished.stderr);
    assert_eq!(finished.stdout.lines().count(), 1, "{}", finished.stdout);
}

#[tokio::test]
async fn a_server_without_sessions_hears_of_none() {
    let mut bridge = Bridge::start(&[]).await;
    bridge.tell(call(0, "initialize")).await;
    let asked = bridge.posted("initialize").await;
    asked.say(result(0, json!({}))).await;
    bridge.line().await;
    bridge.tell(call(1, "ping")).await;
    let asked = bridge.posted("ping").await;
    assert_eq!(asked.header("mcp-session-id"), None);
    asked.say(result(1, json!({}))).await;
    bridge.line().await;
    bridge.end_unheard().await;
}

#[tokio::test]
async fn the_older_transport_brings_answers_on_its_stream() {
    let mut bridge = Bridge::start(&[(TRANSPORT, "sse")]).await;
    bridge.tell(call(0, "initialize")).await;
    let stream = bridge.web.asked_for("GET", "/mcp?key=secret").await;
    assert_eq!(stream.header("accept"), Some("text/event-stream"));
    let mut stream = stream.stream(&[]).await;
    stream
        .send("event: endpoint\ndata: /messages?id=5\n\n")
        .await;
    let asked = bridge.web.asked_for("POST", "/messages?id=5").await;
    assert_eq!(asked.json(), call(0, "initialize"));
    asked.answer(Answer::new(202, "Accepted")).await;
    stream.message(result(0, json!({}))).await;
    assert_eq!(bridge.line().await, result(0, json!({})));

    bridge.tell(call(1, "ping")).await;
    let asked = bridge.web.asked_for("POST", "/messages?id=5").await;
    asked.answer(Answer::new(400, "no")).await;
    assert_eq!(bridge.line().await["error"]["code"], -32603);

    // An answer that comes late is still waited for.
    bridge.tell(call(2, "ping")).await;
    let asked = bridge.web.asked_for("POST", "/messages?id=5").await;
    bridge.gateway.hang_up();
    asked.answer(Answer::new(202, "")).await;
    stream.message(result(2, json!({}))).await;
    assert_eq!(bridge.line().await, result(2, json!({})));
    stream.left().await;
    assert_eq!(bridge.gateway.finish().await.code, Some(0));
    assert!(bridge.web.is_quiet(), "it has no session to end");
}

#[tokio::test]
async fn the_older_transport_answers_when_it_has_no_stream() {
    let elsewhere = "event: endpoint\ndata: http://\n\n";
    for answer in [
        Answer::new(500, ""),
        Answer::new(200, ""),
        Answer::new(200, elsewhere),
    ] {
        let answer = answer.header("Content-Type", "text/event-stream");
        let mut bridge = Bridge::start(&[(TRANSPORT, "sse")]).await;
        bridge.tell(call(0, "initialize")).await;
        let stream = bridge.web.asked_for("GET", "/mcp?key=secret").await;
        stream.answer(answer).await;
        let error = bridge.line().await;
        let message = error["error"]["message"].as_str().unwrap();
        assert!(message.contains("Could not reach "), "{message}");
        bridge.gateway.hang_up();
        assert_eq!(bridge.gateway.finish().await.code, Some(0));
    }
}

// What went wrong in the gateway that runs on Node.

#[tokio::test]
async fn an_error_that_names_no_call_still_answers_the_call() {
    let mut bridge = Bridge::open().await;
    bridge.tell(call(1, "ping")).await;
    let error = json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32000, "message": "Bad Request" } });
    let asked = bridge.posted("ping").await;
    asked.answer(Answer::new(400, &error.to_string())).await;
    let error = bridge.line().await;
    assert_eq!(error["id"], 1);
    let message = error["error"]["message"].as_str().unwrap();
    assert!(message.contains("Bad Request"), "{message}");
    bridge.end("one").await;
}

#[tokio::test]
async fn a_server_may_lose_the_session_before_it_is_ready() {
    let mut bridge = Bridge::open().await;
    bridge.tell(opened()).await;
    let asked = bridge.posted("notifications/initialized").await;
    asked.answer(Answer::new(404, "gone")).await;
    let asked = bridge.posted("initialize").await;
    let mut stream = asked.stream(&[("Mcp-Session-Id", "two")]).await;
    let answer = json!({ "protocolVersion": "2025-11-25" });
    stream.message(result(0, answer)).await;
    // The server may leave the stream open. The new session hears it once.
    let asked = bridge.posted("notifications/initialized").await;
    assert_eq!(asked.header("mcp-session-id"), Some("two"));
    assert_eq!(asked.header("mcp-protocol-version"), Some("2025-11-25"));
    asked.answer(Answer::new(202, "")).await;
    bridge.refuse_listener().await;
    stream.left().await;
    bridge.end("two").await;
}

#[tokio::test]
async fn an_answer_that_is_empty_is_an_error() {
    let mut bridge = Bridge::open().await;
    bridge.tell(call(1, "ping")).await;
    let asked = bridge.posted("ping").await;
    asked.answer(Answer::new(200, "")).await;
    let error = bridge.line().await;
    assert_eq!(
        (&error["id"], &error["error"]["code"]),
        (&json!(1), &json!(-32603))
    );
    bridge.end("one").await;
}

#[tokio::test]
async fn an_answer_that_was_put_off_and_is_lost_is_an_error() {
    let mut bridge = Bridge::open().await;
    bridge.tell(call(1, "tools/call")).await;
    let asked = bridge.posted("tools/call").await;
    let mut stream = asked.stream(&[]).await;
    stream.send("id: 1\nretry: 10\ndata:\n\n").await;
    stream.end().await;
    // It hangs up without a word at first.
    drop(bridge.web.asked_for("GET", "/mcp?key=secret").await);
    for status in [503, 404] {
        let asked = bridge.web.asked_for("GET", "/mcp?key=secret").await;
        assert_eq!(asked.header("last-event-id"), Some("1"));
        asked.answer(Answer::new(status, "")).await;
    }
    assert_eq!(bridge.line().await["error"]["code"], -32603);

    // One that stays away is asked five times.
    bridge.tell(call(2, "tools/call")).await;
    let mut stream = bridge.posted("tools/call").await.stream(&[]).await;
    stream.send("id: 1\nretry: 10\ndata:\n\n").await;
    stream.end().await;
    for _ in 0..5 {
        let asked = bridge.web.asked_for("GET", "/mcp?key=secret").await;
        asked.answer(Answer::new(500, "")).await;
    }
    assert_eq!(bridge.line().await["error"]["code"], -32603);
    bridge.end("one").await;
}

#[tokio::test]
async fn an_answer_that_breaks_off_is_an_error_and_the_bridge_goes_on() {
    let mut bridge = Bridge::open().await;
    bridge.tell(call(1, "tools/call")).await;
    let mut stream = bridge.posted("tools/call").await.stream(&[]).await;
    stream.send("data: {\"jsonrpc\"").await;
    drop(stream);
    assert_eq!(bridge.line().await["id"], 1);
    // The same when it ends as it should, but without the answer.
    bridge.tell(call(2, "tools/call")).await;
    let stream = bridge.posted("tools/call").await.stream(&[]).await;
    stream.end().await;
    let error = bridge.line().await;
    assert_eq!(
        (&error["id"], &error["error"]["code"]),
        (&json!(2), &json!(-32603))
    );
    bridge.tell(call(3, "ping")).await;
    bridge.posted("ping").await.say(result(3, json!({}))).await;
    assert_eq!(bridge.line().await, result(3, json!({})));
    bridge.end("one").await;
}

#[tokio::test]
async fn the_address_is_shown_without_what_signs_in() {
    let mut bridge = Bridge::start(&[]).await;
    bridge.tell(call(0, "initialize")).await;
    bridge
        .posted("initialize")
        .await
        .answer(Answer::new(500, ""))
        .await;
    let error = bridge.line().await.to_string();
    assert!(
        error.contains("answered HTTP 500") && !error.contains("/mcp"),
        "{error}"
    );
    bridge.gateway.hang_up();
    let finished = bridge.gateway.finish().await;
    assert!(!finished.stderr.contains("secret"), "{}", finished.stderr);
}

#[tokio::test]
async fn the_older_transports_stream_that_ends_answers_who_waits() {
    let mut bridge = Bridge::start(&[(TRANSPORT, "sse")]).await;
    bridge.tell(call(0, "initialize")).await;
    let stream = bridge.web.asked_for("GET", "/mcp?key=secret").await;
    let mut stream = stream.stream(&[]).await;
    stream.send("event: endpoint\ndata: /messages\n\n").await;
    let asked = bridge.web.asked_for("POST", "/messages").await;
    asked.answer(Answer::new(202, "")).await;
    stream.end().await;
    let error = bridge.line().await;
    assert_eq!(
        (&error["id"], &error["error"]["code"]),
        (&json!(0), &json!(-32603))
    );
    bridge.gateway.hang_up();
    assert_eq!(bridge.gateway.finish().await.code, Some(0));
}

#[tokio::test]
async fn the_older_transport_answers_each_call_once() {
    for answered in [true, false] {
        let mut bridge = Bridge::start(&[(TRANSPORT, "sse")]).await;
        bridge.tell(call(0, "initialize")).await;
        let stream = bridge.web.asked_for("GET", "/mcp?key=secret").await;
        let mut stream = stream.stream(&[]).await;
        stream.send("event: endpoint\ndata: /messages\n\n").await;
        let asked = bridge.web.asked_for("POST", "/messages").await;
        if answered {
            stream.message(result(0, json!({}))).await;
            assert_eq!(bridge.line().await, result(0, json!({})));
        }
        stream.end().await;
        asked.answer(Answer::new(500, "")).await;
        if !answered {
            assert_eq!(bridge.line().await["error"]["code"], -32603);
        }
        bridge.tell(call(1, "ping")).await;
        // With no stream there is no use in sending it.
        assert_eq!(bridge.line().await["id"], 1);
        bridge.gateway.hang_up();
        assert_eq!(bridge.gateway.finish().await.code, Some(0));
    }
}

#[tokio::test]
async fn the_older_transport_may_not_take_messages() {
    let mut bridge = Bridge::start(&[(TRANSPORT, "sse")]).await;
    bridge.tell(call(0, "initialize")).await;
    let stream = bridge.web.asked_for("GET", "/mcp?key=secret").await;
    let mut stream = stream.stream(&[]).await;
    stream
        .send("event: endpoint\ndata: /m?key=secret\n\n")
        .await;
    // It hangs up without a word.
    drop(bridge.web.asked_for("POST", "/m?key=secret").await);
    let error = bridge.line().await.to_string();
    assert!(
        error.contains("Could not reach ") && !error.contains("secret"),
        "{error}"
    );
    bridge.gateway.hang_up();
    assert_eq!(bridge.gateway.finish().await.code, Some(0));
}

#[tokio::test]
async fn a_server_may_know_itself_by_another_name() {
    let mut bridge = Bridge::start(&[(TRANSPORT, "sse"), (HEADERS, r#"{"X-Key":"k"}"#)]).await;
    bridge.tell(call(0, "initialize")).await;
    let asked = bridge.web.asked_for("GET", "/mcp?key=secret").await;
    let port = asked.header("host").unwrap().rsplit(':').next().unwrap();
    let endpoint = format!("event: endpoint\ndata: http://localhost:{port}/messages\n\n");
    let mut stream = asked.stream(&[]).await;
    stream.send(&endpoint).await;
    let asked = bridge.web.asked_for("POST", "/messages").await;
    assert_eq!(asked.header("x-key"), Some("k"));
    asked.answer(Answer::new(202, "")).await;
    stream.message(result(0, json!({}))).await;
    assert_eq!(bridge.line().await, result(0, json!({})));
    bridge.gateway.hang_up();
    assert_eq!(bridge.gateway.finish().await.code, Some(0));
}

#[tokio::test]
async fn an_answer_counts_however_its_id_is_written() {
    let mut bridge = Bridge::open().await;
    let odd = [
        (r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#, "1.0"),
        (
            r#"{"jsonrpc":"2.0","id":"a/b","method":"ping"}"#,
            r#""a\/b""#,
        ),
    ];
    for (asks, id) in odd {
        bridge.gateway.tell(asks).await;
        let answer = format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{{}}}}"#);
        bridge
            .posted("ping")
            .await
            .answer(Answer::new(200, &answer))
            .await;
        assert_eq!(bridge.line().await["result"], json!({}));
    }
    bridge.tell(call(3, "ping")).await;
    bridge.posted("ping").await.say(result(3, json!({}))).await;
    assert_eq!(bridge.line().await["id"], 3);
    bridge.end("one").await;
}

#[tokio::test]
async fn a_batch_that_is_refused_is_answered_call_by_call() {
    let mut bridge = Bridge::open().await;
    bridge
        .tell(json!([call(1, "ping"), call(2, "ping"), opened()]))
        .await;
    let asked = bridge.web.asked_for("POST", "/mcp?key=secret").await;
    let own = json!({ "jsonrpc": "2.0", "id": 2, "error": { "code": -1, "message": "no" } });
    asked
        .answer(Answer::new(400, &json!([own]).to_string()))
        .await;
    assert_eq!(bridge.line().await, own);
    let error = bridge.line().await;
    assert_eq!(
        (&error["id"], &error["error"]["code"]),
        (&json!(1), &json!(-32603))
    );
    bridge.end("one").await;
}

#[tokio::test]
async fn an_event_that_is_cut_off_comes_again() {
    let mut bridge = Bridge::open().await;
    bridge.tell(call(1, "tools/call")).await;
    let mut stream = bridge.posted("tools/call").await.stream(&[]).await;
    stream
        .send("id: 1\nretry: 10\ndata:\n\nid: 2\ndata: {\"jsonrpc\"")
        .await;
    stream.end().await;
    let asked = bridge.web.asked_for("GET", "/mcp?key=secret").await;
    assert_eq!(asked.header("last-event-id"), Some("1"));
    // The bridge does not wait for the end of a stream that has answered.
    let mut stream = asked.stream(&[]).await;
    stream.message(result(1, json!({}))).await;
    assert_eq!(bridge.line().await, result(1, json!({})));
    stream.left().await;
    bridge.end("one").await;
}

#[tokio::test]
async fn a_slow_answer_is_asked_for_until_it_is_there_or_not_wanted() {
    let mut bridge = Bridge::open().await;
    bridge.tell(call(1, "tools/call")).await;
    let mut stream = bridge.posted("tools/call").await.stream(&[]).await;
    stream.send("id: 1\nretry: 10\ndata:\n\n").await;
    stream.end().await;
    for count in 0..8 {
        let asked = bridge.web.asked_for("GET", "/mcp?key=secret").await;
        if count == 3 || count == 5 {
            // It is busy, or has not noticed that the stream before is over.
            let status = if count == 3 { 429 } else { 409 };
            asked.answer(Answer::new(status, "")).await;
        } else {
            asked.stream(&[]).await.end().await;
        }
    }
    let asked = bridge.web.asked_for("GET", "/mcp?key=secret").await;
    let mut stream = asked.stream(&[]).await;
    stream.message(result(1, json!({}))).await;
    assert_eq!(bridge.line().await, result(1, json!({})));

    bridge.tell(call(2, "tools/call")).await;
    let mut stream = bridge.posted("tools/call").await.stream(&[]).await;
    stream.send("id: 1\nretry: 10\ndata:\n\n").await;
    let cancelled = json!({ "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": 2 } });
    bridge.tell(cancelled).await;
    let asked = bridge.posted("notifications/cancelled").await;
    asked.answer(Answer::new(202, "")).await;
    stream.end().await;
    // Nobody asks for it, and nothing is said of it.
    bridge.tell(call(3, "ping")).await;
    bridge.posted("ping").await.say(result(3, json!({}))).await;
    assert_eq!(bridge.line().await["id"], 3);
    bridge.end("one").await;
}

#[tokio::test]
async fn a_message_that_was_cut_off_at_its_end_comes_once() {
    let mut bridge = Bridge::open().await;
    bridge.tell(call(1, "tools/call")).await;
    let mut stream = bridge.posted("tools/call").await.stream(&[]).await;
    let asks = json!({ "jsonrpc": "2.0", "id": 9, "method": "sampling/createMessage" });
    let event = format!("id: 2\ndata: {asks}\n");
    stream.send("id: 1\nretry: 10\ndata:\n\n").await;
    stream.send(&event).await;
    stream.end().await;
    let asked = bridge.web.asked_for("GET", "/mcp?key=secret").await;
    assert_eq!(asked.header("last-event-id"), Some("2"));
    let mut stream = asked.stream(&[]).await;
    stream.message(result(1, json!({}))).await;
    assert_eq!(bridge.line().await, asks);
    assert_eq!(bridge.line().await, result(1, json!({})));
    bridge.end("one").await;
}

#[tokio::test]
async fn an_answer_may_come_with_what_the_server_says_on_its_own() {
    for answers in [true, false] {
        let mut bridge = Bridge::start(&[]).await;
        bridge.tell(opened()).await;
        let asked = bridge.posted("notifications/initialized").await;
        asked.answer(Answer::new(202, "")).await;
        let listener = bridge.web.asked_for("GET", "/mcp?key=secret").await;
        bridge.tell(call(1, "tools/call")).await;
        let asked = bridge.posted("tools/call").await;
        asked.answer(Answer::new(202, "")).await;
        if answers {
            let mut stream = listener.stream(&[]).await;
            stream.message(result(1, json!({}))).await;
            assert_eq!(bridge.line().await, result(1, json!({})));
        } else {
            listener.answer(Answer::new(405, "")).await;
            assert_eq!(bridge.line().await["error"]["code"], -32603);
        }
        bridge.gateway.hang_up();
        let finished = bridge.gateway.finish().await;
        assert_eq!(
            (finished.code, finished.stdout.lines().count()),
            (Some(0), 1)
        );
    }
}

#[tokio::test]
async fn a_server_that_is_busy_or_wants_a_new_token_is_listened_to_again() {
    let mut bridge = Bridge::start(&[]).await;
    bridge.tell(opened()).await;
    let asked = bridge.posted("notifications/initialized").await;
    asked.answer(Answer::new(202, "")).await;
    let listener = bridge.web.asked_for("GET", "/mcp?key=secret").await;
    listener.answer(Answer::new(401, "")).await;
    let listener = bridge.web.asked_for("GET", "/mcp?key=secret").await;
    let mut stream = listener.stream(&[]).await;
    let news = json!({ "jsonrpc": "2.0", "method": "notifications/tools/list_changed" });
    stream.message(news.clone()).await;
    assert_eq!(bridge.line().await, news);
    bridge.gateway.hang_up();
    assert_eq!(bridge.gateway.finish().await.code, Some(0));
}

#[tokio::test]
async fn what_the_server_says_on_its_own_goes_on_after_a_break() {
    let mut bridge = Bridge::start(&[]).await;
    bridge.tell(call(0, "initialize")).await;
    bridge
        .posted("initialize")
        .await
        .answer(session("one"))
        .await;
    bridge.line().await;
    bridge.tell(opened()).await;
    let asked = bridge.posted("notifications/initialized").await;
    asked.answer(Answer::new(202, "")).await;
    let asked = bridge.web.asked_for("GET", "/mcp?key=secret").await;
    let mut stream = asked.stream(&[]).await;
    stream.send("id: 7\ndata: {\"method\":\"a\"}\n\n").await;
    assert_eq!(bridge.line().await["method"], "a");
    stream.end().await;
    let asked = bridge.web.asked_for("GET", "/mcp?key=secret").await;
    assert_eq!(asked.header("last-event-id"), Some("7"));
    let mut stream = asked.stream(&[]).await;
    stream.message(json!({ "method": "b" })).await;
    assert_eq!(bridge.line().await["method"], "b");
    bridge.end("one").await;
    stream.left().await;
}

#[tokio::test]
async fn an_answer_the_server_puts_off_is_asked_for() {
    let mut bridge = Bridge::open().await;
    bridge.tell(call(1, "tools/call")).await;
    let asked = bridge.posted("tools/call").await;
    let mut stream = asked.stream(&[]).await;
    stream.send("id: 1\nretry: 10\ndata:\n\n").await;
    stream.end().await;
    for (event, next) in [("1", "2"), ("2", "3")] {
        let asked = bridge.web.asked_for("GET", "/mcp?key=secret").await;
        assert_eq!(asked.header("last-event-id"), Some(event));
        assert_eq!(asked.header("mcp-session-id"), Some("one"));
        let mut stream = asked.stream(&[]).await;
        stream.send(&format!("id: {next}\ndata:\n\n")).await;
        if next == "3" {
            stream.message(result(1, json!("late"))).await;
        }
        stream.end().await;
    }
    assert_eq!(bridge.line().await, result(1, json!("late")));
    bridge.end("one").await;
}

#[tokio::test]
async fn where_a_server_leads_does_not_learn_what_signs_in() {
    let key = r#"{"X-Key":"k\n"}"#;
    let mut bridge = Bridge::start(&[(HEADERS, key)]).await;
    bridge.tell(call(1, "ping")).await;
    let asked = bridge.posted("ping").await;
    assert_eq!(asked.header("x-key"), Some("k"));
    asked
        .answer(Answer::new(307, "").header("Location", "/moved"))
        .await;
    let asked = bridge.web.asked_for("POST", "/moved").await;
    assert_eq!(asked.header("referer"), None);
    asked.say(result(1, json!({}))).await;
    assert_eq!(bridge.line().await, result(1, json!({})));
    bridge.gateway.hang_up();
    assert_eq!(bridge.gateway.finish().await.code, Some(0));
}

#[tokio::test]
async fn an_answer_may_start_with_a_mark() {
    let mut bridge = Bridge::open().await;
    bridge.tell(call(1, "ping")).await;
    let answer = format!("\u{feff}{}", result(1, json!({})));
    let answer = Answer::new(200, &answer).header("Content-Type", "application/json");
    bridge.posted("ping").await.answer(answer).await;
    assert_eq!(bridge.line().await, result(1, json!({})));
    bridge.tell(call(2, "ping")).await;
    let mut stream = bridge.posted("ping").await.stream(&[]).await;
    let answer = result(2, json!({}));
    stream.send(&format!("\u{feff}data: {answer}\n\n")).await;
    assert_eq!(bridge.line().await, answer);
    bridge.end("one").await;
}

#[tokio::test]
async fn an_answer_may_come_with_what_only_takes_the_call() {
    let mut bridge = Bridge::start(&[]).await;
    bridge.tell(opened()).await;
    let asked = bridge.posted("notifications/initialized").await;
    asked.answer(Answer::new(202, "")).await;
    let listener = bridge.web.asked_for("GET", "/mcp?key=secret").await;
    let _open = listener.stream(&[]).await;
    bridge.tell(call(1, "tools/call")).await;
    let answer = Answer::new(202, &result(1, json!({})).to_string());
    let answer = answer.header("Content-Type", "application/json");
    bridge.posted("tools/call").await.answer(answer).await;
    assert_eq!(bridge.line().await, result(1, json!({})));
    bridge.gateway.hang_up();
    assert_eq!(bridge.gateway.finish().await.code, Some(0));
}

#[tokio::test]
async fn calls_go_on_though_the_server_does_not_say_that_it_is_ready() {
    let mut bridge = Bridge::start(&[]).await;
    bridge.tell(opened()).await;
    let _unanswered = bridge.posted("notifications/initialized").await;
    bridge.tell(call(1, "ping")).await;
    let asked = bridge.posted("ping").await;
    asked.say(result(1, json!({}))).await;
    assert_eq!(bridge.line().await, result(1, json!({})));
}

#[tokio::test]
async fn the_older_transports_server_may_ask_before_it_answers() {
    let mut bridge = Bridge::start(&[(TRANSPORT, "sse")]).await;
    bridge.tell(call(0, "initialize")).await;
    let stream = bridge.web.asked_for("GET", "/mcp?key=secret").await;
    let mut stream = stream.stream(&[]).await;
    stream.send("event: endpoint\ndata: /messages\n\n").await;
    let asked = bridge.web.asked_for("POST", "/messages").await;
    asked.answer(Answer::new(202, "")).await;
    stream.message(call(9, "ping")).await;
    assert_eq!(bridge.line().await, call(9, "ping"));
    bridge.tell(result(9, json!({}))).await;
    let asked = bridge.web.asked_for("POST", "/messages").await;
    assert_eq!(asked.json(), result(9, json!({})));
    asked.answer(Answer::new(202, "")).await;
    stream.message(result(0, json!({}))).await;
    assert_eq!(bridge.line().await, result(0, json!({})));
    bridge.gateway.hang_up();
    assert_eq!(bridge.gateway.finish().await.code, Some(0));
}

#[tokio::test]
async fn an_answer_that_came_elsewhere_is_not_asked_for() {
    let mut bridge = Bridge::start(&[]).await;
    bridge.tell(opened()).await;
    let asked = bridge.posted("notifications/initialized").await;
    asked.answer(Answer::new(202, "")).await;
    let listener = bridge.web.asked_for("GET", "/mcp?key=secret").await;
    let mut listener = listener.stream(&[]).await;
    bridge.tell(call(1, "tools/call")).await;
    let mut stream = bridge.posted("tools/call").await.stream(&[]).await;
    stream.send("id: 1\nretry: 500\ndata:\n\n").await;
    stream.end().await;
    listener.message(result(1, json!({}))).await;
    assert_eq!(bridge.line().await, result(1, json!({})));
    // One may be on its way already.
    for _ in 0..2 {
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        if bridge.web.is_quiet() {
            break;
        }
    }
    assert!(bridge.web.is_quiet());
    bridge.gateway.hang_up();
    assert_eq!(bridge.gateway.finish().await.code, Some(0));
}

#[tokio::test]
async fn an_answer_may_wait_for_the_stream_that_is_not_open_yet() {
    for opens in [true, false] {
        let mut bridge = Bridge::start(&[]).await;
        bridge.tell(opened()).await;
        let ready = bridge.posted("notifications/initialized").await;
        bridge.tell(call(1, "tools/list")).await;
        let asked = bridge.posted("tools/list").await;
        asked.answer(Answer::new(202, "")).await;
        // The gateway has that before the next comes.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        if opens {
            ready.answer(Answer::new(202, "")).await;
            let listener = bridge.web.asked_for("GET", "/mcp?key=secret").await;
            let mut stream = listener.stream(&[]).await;
            stream.message(result(1, json!({}))).await;
            assert_eq!(bridge.line().await, result(1, json!({})));
        } else {
            ready.answer(Answer::new(500, "")).await;
            assert_eq!(bridge.line().await["error"]["code"], -32603);
        }
        bridge.gateway.hang_up();
        let finished = bridge.gateway.finish().await;
        let lines = finished.stdout.lines().count();
        assert_eq!((finished.code, lines), (Some(0), 1));
    }
}
