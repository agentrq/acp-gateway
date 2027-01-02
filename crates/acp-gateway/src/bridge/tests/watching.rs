//! What the person at the terminal is told.

use super::*;

fn open(bench: &mut Bench, id: u32) {
    bench.says(&request(id, "session/new", json!({})));
}

/// What AgentRQ's side is told as the agent's stderr.
fn reported(bench: &Bench) -> String {
    let lines = bench.controls("stderr").into_iter();
    lines.map(|frame| frame["lines"].to_string()).collect()
}

#[test]
fn a_task_and_how_it_ended() {
    let mut bench = bound();
    bench.says(&prompt_in("S1", 1, None));
    assert!(bench.take_said().ends_with("\n[task T1] go\n"));
    bench.agent([answer(1, json!({ "stopReason": "end_turn" }))]);
    assert_eq!(bench.take_said(), "[task T1] Finished: end_turn\n");
    for (error, said) in [
        (json!({ "code": 5, "message": "no credit" }), "no credit"),
        (json!({ "code": 5 }), "5"),
        (json!({}), "unknown"),
    ] {
        bench.says(&prompt_in("S1", 2, None));
        bench.take_said();
        bench.agent([failure(2, error)]);
        assert_eq!(
            bench.take_said(),
            format!("[task T1] Finished: error ({said})\n")
        );
    }
    // One that says nothing, and one that was taken back.
    bench.says(&prompt_in("S1", 3, None));
    bench.says(&prompt_in("S1", 4, None));
    bench.says(&notification("$/cancel_request", json!({ "requestId": 4 })));
    bench.take_said();
    bench.agent([
        answer(3, json!({})),
        answer(4, json!({ "stopReason": "cancelled" })),
    ]);
    assert_eq!(bench.take_said(), "");
    bench.says(&request(5, "session/prompt", json!({})));
    assert_eq!(bench.take_said(), "\n[task] \n");
}

#[test]
fn a_permission_and_its_verdict() {
    let mut bench = bound();
    bench.agent([
        update(
            "S1",
            "tool_call",
            json!({ "toolCallId": "c1", "title": "Old" }),
        ),
        update(
            "S1",
            "tool_call_update",
            json!({ "toolCallId": "c1", "title": "Run ls" }),
        ),
        update(
            "S1",
            "tool_call_update",
            json!({ "toolCallId": "c1", "title": "" }),
        ),
        update("S1", "tool_call_update", json!({ "toolCallId": "c1" })),
    ]);
    bench.take_said();
    let ask = |call: Value| request(1, "session/request_permission", json!({ "toolCall": call }));
    for (call, shown) in [
        (json!({ "toolCallId": "c1" }), "Run ls (ID: c1)"),
        (
            json!({ "toolCallId": "c1", "title": "Edit" }),
            "Edit (ID: c1)",
        ),
        (json!({ "name": "tool" }), "tool"),
        (json!(null), "Unknown Tool"),
    ] {
        bench.agent([ask(call)]);
        let said = bench.take_said();
        assert!(
            said.starts_with(&format!("🔐 ACP Permission requested: {shown}\n")),
            "{said}"
        );
    }
    for (outcome, said) in [
        (
            json!({ "outcome": "selected", "optionId": "allow" }),
            "✅ Permission verdict received: allow\n",
        ),
        (
            json!({ "outcome": "cancelled" }),
            "✅ Permission verdict received: cancelled\n",
        ),
        (json!({}), ""),
        (json!(null), ""),
    ] {
        bench.agent([ask(json!({}))]);
        bench.take_said();
        bench.says(&answer(1, json!({ "outcome": outcome })));
        assert_eq!(bench.take_said(), said);
    }
}

#[test]
fn only_the_latest_tool_calls_are_remembered() {
    let mut bench = bound();
    let call = |n: u32| json!({ "toolCallId": format!("c{n}"), "title": format!("T{n}") });
    bench.agent((0..1025).map(|n| update("S1", "tool_call", call(n))));
    bench.agent([asks(0), asks(1)]);
    assert!(bench.said.contains("requested: Unknown Tool (ID: c0)"));
    assert!(bench.said.contains("requested: T1 (ID: c1)"));
    // One with a new title counts as new.
    bench.agent([
        update("S1", "tool_call_update", call(1)),
        update("S1", "tool_call", call(1025)),
        asks(1),
        asks(2),
    ]);
    assert!(bench.said.contains("requested: Unknown Tool (ID: c2)"));
    assert!(!bench.said.contains("requested: Unknown Tool (ID: c1)"));
}

#[test]
fn a_question_of_the_agents() {
    let mut bench = bound();
    bench.agent([
        request(
            1,
            "elicitation/create",
            json!({ "mode": "url", "message": "Sign in" }),
        ),
        request(2, "elicitation/create", json!({})),
    ]);
    assert!(
        bench
            .said
            .contains("[acp] Elicitation requested (mode=url): Sign in\n")
    );
    assert!(
        bench
            .said
            .ends_with("[acp] Elicitation requested (mode=form): \n")
    );
}

#[test]
fn a_sign_in_and_what_the_agent_says_meanwhile() {
    let mut bench = bound();
    bench.take_said();
    bench.stderr("quiet\n");
    bench.says(&request(
        1,
        "authenticate",
        json!({ "methodId": "browser" }),
    ));
    bench.stderr("open http://x\n");
    bench.agent([answer(1, json!({}))]);
    bench.stderr("quiet\n");
    assert_eq!(
        bench.take_said(),
        "[auth] The agent requires authentication (browser); waiting for sign-in...\nopen http://x\n[auth] Logged in with \"browser\".\n"
    );
    bench.says(&request(2, "authenticate", json!({ "methodId": "" })));
    bench.agent([failure(2, json!({ "message": "no" }))]);
    assert!(
        bench
            .take_said()
            .ends_with("[auth] Authentication failed (default): no\n")
    );
    bench.says(&request(3, "authenticate", json!({})));
    bench.says(&notification("$/cancel_request", json!({ "requestId": 3 })));
    bench.take_said();
    bench.stderr("quiet\n");
    assert_eq!(bench.said, "");
}

#[test]
fn a_session_that_opens_fast_says_nothing() {
    let mut bench = bound();
    bench.take_said();
    open(&mut bench, 1);
    bench.stderr("noise\n");
    bench.agent([answer(1, json!({ "sessionId": "S1" }))]);
    bench.wait(20.0);
    assert_eq!(bench.take_said(), "");
}

#[test]
fn a_session_that_takes_long_is_mentioned_and_then_shown() {
    let mut bench = bound();
    bench.take_said();
    open(&mut bench, 1);
    open(&mut bench, 2);
    bench.wait(15.0);
    let hint = "session/new is still waiting on the agent after 15 s (no output on stderr;";
    assert_eq!(bench.take_said().matches(hint).count(), 2);
    assert!(reported(&bench).contains(hint));
    bench.stderr("trying\n");
    assert_eq!(bench.take_said(), "trying\n", "shown from now on");
    bench.agent([answer(1, json!({}))]);
    assert_eq!(
        bench.take_said(),
        "[acp-gateway] session/new completed after 15 s.\n"
    );
    bench.wait(5.0);
    bench.agent([answer(2, json!({}))]);
    assert_eq!(
        bench.take_said(),
        "[acp-gateway] session/new completed after 20 s.\n"
    );
    bench.stderr("quiet\n");
    assert_eq!(bench.take_said(), "");

    open(&mut bench, 3);
    bench.stderr("loading\n\n");
    bench.wait(15.0);
    assert_eq!(
        bench.take_said(),
        "loading\n\n[acp-gateway] session/new is still waiting on the agent after 15 s.\n"
    );
    assert!(reported(&bench).contains(r#"["loading"]"#));
}

#[test]
fn a_session_that_fails_shows_why() {
    let mut bench = bound();
    bench.take_said();
    open(&mut bench, 1);
    bench.stderr(&"x".repeat(9000));
    bench.stderr("no login");
    bench.agent([failure(1, json!({ "message": "refused" }))]);
    let said = bench.take_said();
    assert!(said.ends_with("xno login\n[acp-gateway] session/new failed: refused\n"));
    assert!(said.len() < 8400);
    assert!(reported(&bench).contains("session/new failed: refused"));

    open(&mut bench, 2);
    bench.stderr("\n");
    bench.says(&notification("$/cancel_request", json!({ "requestId": 2 })));
    assert_eq!(
        bench.take_said(),
        "\n[acp-gateway] session/new was cancelled while waiting on the agent.\n"
    );

    // The agent has its own name for a later connection's request.
    moves_to_older(&mut bench, "B");
    open(&mut bench, 3);
    bench.take_said();
    bench.says(&notification("$/cancel_request", json!({ "requestId": 3 })));
    bench.wait(20.0);
    assert_eq!(
        bench.take_said(),
        "[acp-gateway] session/new was cancelled while waiting on the agent.\n"
    );
}

#[test]
fn everything_is_shown_once_when_asked_for() {
    let mut bench = Bench::with(settings(), true);
    bench.answers_http(426, "");
    bench.welcomes("A");
    bench.take_said();
    open(&mut bench, 1);
    bench.stderr("said\n");
    bench.agent([failure(1, json!({ "code": 1 }))]);
    assert_eq!(bench.said, "said\n[acp-gateway] session/new failed: 1\n");
}

const PAGE: &str = "Open https://sign.in/?redirect_uri=http%3A%2F%2F127.0.0.1%3A9%2Fback&state=s";
const RELAY: &str = "relay http://127.0.0.1:9/back";

#[test]
fn a_browser_sign_in_is_helped_along() {
    let mut bench = Bench::at_terminal();
    bench.welcomes("A");
    bench.take_did();
    // Nobody is signing in, so this is about something else.
    bench.stderr(&format!("{PAGE}\n"));
    bench.says(&request(1, "authenticate", json!({ "methodId": "web" })));
    bench.stderr("\n");
    assert_eq!(bench.take_did(), "");
    let (start, end) = PAGE.split_at(40);
    bench.stderr(start);
    bench.stderr(end);
    assert_eq!(bench.take_did(), "", "the address may go on");
    bench.stderr("\n");
    assert_eq!(bench.take_did(), RELAY);
    bench.stderr(&format!("{PAGE}\n"));
    assert_eq!(bench.take_did(), "", "once is enough");
    assert_eq!(reported(&bench), "", "AgentRQ asked for it");
    bench.take_said();
    bench.agent([answer(1, json!({}))]);
    assert_eq!(bench.take_said(), "[auth] Logged in with \"web\".\n");
    assert_eq!(bench.take_did(), "stop relaying");

    // What was said before counts for nothing now.
    bench.says(&request(2, "authenticate", json!({})));
    bench.stderr("\n");
    assert_eq!(bench.take_did(), "");
    bench.stderr(&format!("{PAGE}\n"));
    assert_eq!(bench.take_did(), RELAY);
    bench.says(&notification("$/cancel_request", json!({ "requestId": 2 })));
    assert_eq!(bench.take_did(), "stop relaying");
}

#[test]
fn a_session_that_waits_for_a_browser_says_so() {
    let mut bench = Bench::at_terminal();
    bench.welcomes("A");
    open(&mut bench, 1);
    open(&mut bench, 2);
    bench.take_did();
    bench.take_said();
    bench.stderr(&format!("{PAGE}\n"));
    let hint =
        "[auth] The agent started browser sign-in during session setup; waiting for sign-in...";
    assert_eq!(bench.take_said(), format!("{PAGE}\n{hint}\n"));
    assert_eq!(
        reported(&bench),
        json!([PAGE]).to_string() + &json!([hint]).to_string()
    );
    assert_eq!(bench.take_did(), RELAY);
    bench.wait(15.0);
    assert!(
        bench
            .take_said()
            .contains("waiting on the agent after 15 s (waiting for browser sign-in).\n")
    );
    bench.agent([answer(1, json!({}))]);
    assert_eq!(bench.take_did(), "", "the other one still waits");
    bench.agent([answer(2, json!({}))]);
    assert_eq!(bench.take_did(), "stop relaying");

    // An agent that goes takes the question with it.
    for (gone, did) in [
        (Event::Exited(Some(1), None), "stop relaying, close"),
        (
            Event::Frame(json!({ "agentrqBridge": "restart" }).to_string().into()),
            "kill, stop relaying, start, close, connect",
        ),
    ] {
        let mut bench = Bench::at_terminal();
        bench.welcomes("A");
        open(&mut bench, 1);
        bench.stderr(&format!("{PAGE}\n"));
        bench.take_did();
        bench.on(gone);
        assert_eq!(bench.take_did(), did);
    }
}

#[test]
fn a_browser_sign_in_without_a_terminal_is_only_told_of() {
    let mut bench = bound();
    open(&mut bench, 1);
    bench.take_did();
    bench.take_said();
    bench.stderr(&format!("{PAGE}\n"));
    assert!(bench.take_said().ends_with(
        "no interactive terminal is attached; run `acp-gateway --login` to re-authenticate.\n"
    ));
    bench.agent([answer(1, json!({}))]);
    assert_eq!(bench.take_did(), "");
}

#[test]
fn nothing_is_waited_for_while_the_agent_is_signed_in_here() {
    let mut bench = Bench::at_terminal();
    bench.welcomes("A");
    open(&mut bench, 1);
    bench.stderr(&format!("{PAGE}\n"));
    bench.take_did();
    bench.says(&json!({ "agentrqBridge": "error", "code": "auth_required" }));
    bench.closes(4003, "");
    assert_eq!(bench.take_did(), "close, stop relaying, kill, sign in");
    bench.take_said();
    bench.wait(100.0);
    assert_eq!(bench.take_said(), "");
}

fn page(port: u16) -> String {
    format!("Open https://x/?redirect_uri=http%3A%2F%2F127.0.0.1%3A{port}%2Fback\n")
}

#[test]
fn the_latest_browser_sign_in_is_the_one_that_is_helped() {
    let mut bench = Bench::at_terminal();
    bench.welcomes("A");
    open(&mut bench, 1);
    bench.take_did();
    bench.take_said();
    // Much may follow it at once.
    bench.stderr(&format!("{}{}", page(1), "x\n".repeat(9000)));
    assert_eq!(bench.take_did(), "relay http://127.0.0.1:1/back");
    assert!(bench.take_said().starts_with(&page(1)), "it has to be seen");
    bench.says(&request(2, "authenticate", json!({})));
    bench.take_said();
    bench.stderr(&(page(2) + &page(3)));
    assert_eq!(bench.take_did(), "relay http://127.0.0.1:3/back");
    assert_eq!(
        bench.take_said(),
        page(2) + &page(3),
        "AgentRQ asked for it"
    );
    bench.stderr(&page(3));
    assert_eq!(bench.take_did(), "");
    bench.agent([answer(2, json!({}))]);
    assert_eq!(bench.take_did(), "stop relaying", "the agent is signed in");
}

#[test]
fn a_browser_sign_in_is_over_with_the_last_that_waits() {
    let mut bench = Bench::at_terminal();
    bench.welcomes("A");
    open(&mut bench, 1);
    bench.stderr(&page(1));
    bench.take_did();
    // These may wait for the same one, whose page the agent shows once.
    open(&mut bench, 2);
    bench.says(&request(3, "authenticate", json!({})));
    bench.says(&notification("$/cancel_request", json!({ "requestId": 1 })));
    bench.agent([failure(2, json!({ "message": "sign in" }))]);
    assert_eq!(bench.take_did(), "");
    bench.agent([failure(3, json!({ "message": "timed out" }))]);
    assert_eq!(bench.take_did(), "stop relaying");
}

#[test]
fn a_page_that_is_shown_again_is_asked_about_again() {
    let mut bench = Bench::at_terminal();
    bench.welcomes("A");
    bench.on(Event::Relayed);
    bench.says(&request(1, "authenticate", json!({})));
    bench.stderr(&page(1));
    bench.take_did();
    bench.on(Event::Relayed);
    assert_eq!(bench.take_did(), "");
    bench.stderr(&page(1));
    assert_eq!(bench.take_did(), "relay http://127.0.0.1:1/back");
    bench.on(Event::Relayed);
    bench.agent([answer(1, json!({}))]);
    assert_eq!(bench.take_did(), "", "nothing is asked any more");
}

#[test]
fn a_browser_sign_in_outlives_the_connection_it_came_on() {
    let mut bench = Bench::at_terminal();
    bench.welcomes("A");
    open(&mut bench, 1);
    bench.stderr(&page(1));
    bench.closes(4001, "");
    bench.wait(1.0);
    bench.welcomes("B");
    assert!(!bench.take_did().contains("stop"));
    bench.take_said();
    bench.stderr(&page(2));
    assert_eq!(bench.take_did(), "relay http://127.0.0.1:2/back");
    assert!(bench.take_said().starts_with(&page(2)));
    bench.stderr("quiet\n");
    assert_eq!(bench.take_said(), "");
    // A new page that goes back to the same place is shown, and asked about once.
    open(&mut bench, 2);
    bench.take_said();
    bench.stderr(&page(2));
    assert!(bench.take_said().ends_with(&format!(
        "{}[auth] The agent started browser sign-in during session setup; waiting for sign-in...\n",
        page(2)
    )));
    bench.stderr(&page(2));
    assert_eq!(bench.take_said(), page(2));
    assert_eq!(bench.take_did(), "");
    bench.agent([
        answer(1, json!({})),
        json!({ "jsonrpc": "2.0", "id": "1:2", "result": {} }),
    ]);
    assert_eq!(bench.take_did(), "stop relaying");
}
