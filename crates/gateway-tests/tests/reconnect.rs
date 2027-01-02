//! What survives a lost connection, a new one, and an agent that dies.

mod common;

use common::{bridged, connect, handshake, open_session, ready, turn};
#[cfg(unix)]
use gateway_tests::stubborn_agent;
use gateway_tests::{Agent, Connection, Frame, Gateway, Server, Workspace, fake_agent};
use serde_json::{Value, json};

/// Starts a turn of task `t1` in session `s1`, and returns the prompt as the agent got it.
async fn start_turn(connection: &mut Connection, agent: &mut Agent) -> Value {
    open_session(connection, agent, "s1").await;
    connection
        .request(json!(3), "session/prompt", turn("t1", "turn-1", "s1"))
        .await;
    agent.expect("session/prompt").await
}

/// Gives the gateway time to read what the agent wrote: that has no order with
/// what the agent writes to its other output, or with what AgentRQ says.
async fn settle() {
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
}

/// The turn a new connection is offered, before anything else is sent there.
async fn offered(connection: &mut Connection) -> Value {
    match connection.frame().await {
        Frame::Control(offer) if offer["agentrqBridge"] == "turn" => offer,
        other => panic!("expected the running turn first, got {other:?}"),
    }
}

fn chunk(session: &str, text: &str) -> Value {
    let update = json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": text } });
    json!({ "jsonrpc": "2.0", "method": "session/update", "params": { "sessionId": session, "update": update } })
}

fn permission(id: &str, session: &str) -> Value {
    let params = json!({ "sessionId": session, "toolCall": { "toolCallId": "c1", "title": "ls" }, "options": [] });
    json!({ "jsonrpc": "2.0", "id": id, "method": "session/request_permission", "params": params })
}

#[tokio::test]
async fn a_lost_connection_resumes_where_it_was() {
    let (mut server, mut connection, _gateway, mut agent) = bridged().await;
    let instance = connection
        .header("x-agentrq-agent-instance")
        .unwrap()
        .to_owned();
    for n in 1..=3 {
        agent.write(&format!("{{\"n\":{n}}}\n")).await;
        connection.line().await;
    }
    connection.send("{\"a\":1}").await;
    connection.send("{\"a\":2}").await;
    agent.line().await;
    agent.line().await;
    connection.cut();

    let mut connection = server.connection().await;
    assert_eq!(connection.header("x-agentrq-resume"), Some("c1:2"));
    assert_eq!(
        connection.header("x-agentrq-agent-instance"),
        Some(&*instance)
    );
    agent.write("{\"n\":4}\n").await;
    connection.control(json!({ "agentrqBridge": "welcome", "connectionId": "c1", "resumed": true, "received": 1 })).await;
    for n in 2..=4 {
        assert_eq!(connection.line().await, format!("{{\"n\":{n}}}"));
    }
}

#[tokio::test]
async fn what_was_acknowledged_cannot_be_asked_for_again() {
    let (mut server, mut connection, mut gateway, mut agent) = bridged().await;
    for n in 1..=3 {
        agent.write(&format!("{{\"n\":{n}}}\n")).await;
        connection.line().await;
    }
    connection
        .control(json!({ "agentrqBridge": "ack", "received": 3 }))
        .await;
    connection.send("{}").await;
    agent.line().await;
    connection.cut();
    let mut connection = server.connection().await;
    connection.control(json!({ "agentrqBridge": "welcome", "connectionId": "c1", "resumed": true, "received": 1 })).await;
    gateway
        .says("can no longer be replayed; reconnecting.")
        .await;
    assert_eq!(server.connection().await.header("x-agentrq-resume"), None);
}

#[tokio::test]
async fn more_than_1024_waiting_lines_start_a_new_connection() {
    let (mut server, mut connection, _gateway, mut agent) = bridged().await;
    connection.send("{}").await;
    agent.line().await;
    connection.cut();
    agent.write(&"{\"x\":1}\n".repeat(1025)).await;
    // The line after them is read by the time it connects again, a second later.
    assert_eq!(server.connection().await.header("x-agentrq-resume"), None);
}

#[tokio::test]
async fn a_new_connection_keeps_the_agent_and_closes_what_the_old_one_left_open() {
    let (mut server, mut connection, mut gateway, mut agent) =
        connect(Server::start_old().await).await;
    let instance = connection
        .header("x-agentrq-agent-instance")
        .unwrap()
        .to_owned();
    handshake(&mut connection, &mut agent, json!({ "x": 1 })).await;
    let prompt = start_turn(&mut connection, &mut agent).await;
    agent.say(permission("p1", "s1")).await;
    agent
        .say(json!({ "jsonrpc": "2.0", "id": "e1", "method": "elicitation/create", "params": {} }))
        .await;
    agent
        .say(json!({ "jsonrpc": "2.0", "id": "f1", "method": "fs/read_text_file", "params": {} }))
        .await;
    for _ in 0..3 {
        connection.message().await;
    }
    connection.close(4001, "unknown connection").await;

    let mut connection = server.connection().await;
    assert_eq!(connection.header("x-agentrq-resume"), None);
    assert_eq!(
        connection.header("x-agentrq-agent-instance"),
        Some(&*instance)
    );
    connection
        .control(json!({ "agentrqBridge": "welcome", "connectionId": "c2", "resumed": false }))
        .await;
    gateway
        .says("AgentRQ started a new connection; keeping the agent and its sessions.")
        .await;
    let cancelled = json!({ "outcome": { "outcome": "cancelled" } });
    assert_eq!(
        agent.message().await,
        json!({ "jsonrpc": "2.0", "id": "p1", "result": cancelled })
    );
    assert_eq!(
        agent.message().await,
        json!({ "jsonrpc": "2.0", "id": "e1", "result": { "action": "cancel" } })
    );
    let error = json!({ "code": -32603, "message": "AgentRQ reconnected before answering" });
    assert_eq!(
        agent.message().await,
        json!({ "jsonrpc": "2.0", "id": "f1", "error": error })
    );
    assert_eq!(
        agent.expect("session/cancel").await["params"],
        json!({ "sessionId": "s1" })
    );

    // The agent is not initialized twice, and its late answer reaches nobody.
    agent
        .answer(&prompt, json!({ "stopReason": "cancelled" }))
        .await;
    connection.request(json!(1), "initialize", json!({})).await;
    let answer = connection.message().await;
    assert_eq!(
        answer,
        json!({ "jsonrpc": "2.0", "id": 1, "result": common::initialized(&json!({ "x": 1 })) })
    );

    // Its requests carry ids the agent has not seen, and are answered under their own.
    connection.request(json!(2), "session/new", json!({})).await;
    let request = agent.expect("session/new").await;
    assert_eq!(request["id"], "1:2");
    agent
        .say(json!({ "jsonrpc": "2.0", "method": "x", "params": { "requestId": "1:2" } }))
        .await;
    assert_eq!(connection.message().await["params"]["requestId"], 2);
    connection
        .send(r#"{"jsonrpc":"2.0","method":"$/cancel_request","params":{"requestId":2}}"#)
        .await;
    assert_eq!(
        agent.expect("$/cancel_request").await["params"]["requestId"],
        "1:2"
    );
    agent.answer(&request, json!({ "sessionId": "s2" })).await;
    assert_eq!(
        connection.message().await,
        json!({ "jsonrpc": "2.0", "id": 2, "result": { "sessionId": "s2" } })
    );
}

#[tokio::test]
async fn a_task_carries_on_in_its_session_whatever_the_new_connection_calls_it() {
    let (mut server, mut connection, _gateway, mut agent) =
        connect(Server::start_old().await).await;
    handshake(&mut connection, &mut agent, json!({})).await;
    let prompt = start_turn(&mut connection, &mut agent).await;
    agent
        .answer(&prompt, json!({ "stopReason": "end_turn" }))
        .await;
    connection.message().await;
    connection.close(4001, "").await;
    let mut connection = server.welcome("c2").await;
    agent.expect("session/cancel").await;

    open_session(&mut connection, &mut agent, "s2").await;
    connection
        .request(json!(5), "session/prompt", turn("t1", "turn-2", "s2"))
        .await;
    let prompt = agent.expect("session/prompt").await;
    assert_eq!(prompt["params"]["sessionId"], "s1");
    agent.say(chunk("s1", "hello")).await;
    assert_eq!(connection.message().await, chunk("s2", "hello"));
    connection
        .send(r#"{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"s2"}}"#)
        .await;
    assert_eq!(
        agent.expect("session/cancel").await["params"]["sessionId"],
        "s1"
    );
    agent
        .answer(&prompt, json!({ "stopReason": "end_turn" }))
        .await;
    assert_eq!(connection.message().await["id"], 5);

    // Closed, the session is the task's no longer.
    connection
        .request(json!(6), "session/close", json!({ "sessionId": "s2" }))
        .await;
    let close = agent.expect("session/close").await;
    assert_eq!(close["params"]["sessionId"], "s1");
    agent.answer(&close, json!({})).await;
    connection.message().await;
    connection
        .request(json!(7), "session/prompt", turn("t1", "turn-3", "s3"))
        .await;
    assert_eq!(
        agent.expect("session/prompt").await["params"]["sessionId"],
        "s3"
    );
}

/// A prompt for `task` in `session`, answered; returns the session the agent was given.
async fn prompted(
    connection: &mut Connection,
    agent: &mut Agent,
    task: &str,
    session: &str,
) -> Value {
    connection
        .request(json!("p"), "session/prompt", turn(task, "turn", session))
        .await;
    let prompt = agent.expect("session/prompt").await;
    let end = json!({ "stopReason": "end_turn" });
    agent.answer(&prompt, end).await;
    assert_eq!(connection.message().await["id"], "p");
    prompt["params"]["sessionId"].clone()
}

/// A new connection in place of `connection`, and the sessions that are
/// cancelled as it comes.
async fn replace(
    server: &mut Server,
    connection: Connection,
    agent: &mut Agent,
) -> (Connection, Vec<Value>) {
    connection.close(4001, "").await;
    let mut connection = server.welcome("next").await;
    connection.send(r#"{"jsonrpc":"2.0","method":"now"}"#).await;
    let mut cancelled = Vec::new();
    loop {
        let message = agent.message().await;
        if message["method"] == "now" {
            return (connection, cancelled);
        }
        assert_eq!(message["method"], "session/cancel", "{message}");
        cancelled.push(message["params"]["sessionId"].clone());
    }
}

#[tokio::test]
async fn a_session_is_its_tasks_alone_until_it_is_closed() {
    for closes in ["session/close", "session/delete"] {
        let (mut server, mut connection, _gateway, mut agent) =
            connect(Server::start_old().await).await;
        prompted(&mut connection, &mut agent, "t1", "s1").await;
        let (mut connection, cancelled) = replace(&mut server, connection, &mut agent).await;
        assert_eq!(cancelled, ["s1"]);
        for (task, session, agents) in [("t1", "s2", "s1"), ("t2", "s3", "s3")] {
            let given = prompted(&mut connection, &mut agent, task, session).await;
            assert_eq!(given, agents);
        }
        let plain = json!({ "sessionId": "s4", "prompt": [] });
        connection
            .request(json!(1), "session/prompt", plain.clone())
            .await;
        let prompt = agent.expect("session/prompt").await;
        assert_eq!(prompt["params"], plain, "this one is for no task");
        agent.answer(&prompt, json!({})).await;
        connection.message().await;

        connection
            .request(json!(2), closes, json!({ "sessionId": "s2" }))
            .await;
        let request = agent.expect(closes).await;
        assert_eq!(request["params"]["sessionId"], "s1");
        agent.say(chunk("s1", "last words")).await;
        assert_eq!(connection.message().await, chunk("s2", "last words"));
        agent.answer(&request, json!({})).await;
        assert_eq!(connection.message().await["id"], 2);
        let given = prompted(&mut connection, &mut agent, "t1", "s5").await;
        assert_eq!(given, "s5");
        let (_connection, cancelled) = replace(&mut server, connection, &mut agent).await;
        assert_eq!(cancelled, ["s3", "s4", "s5"], "there is no s1 any more");
    }
}

#[tokio::test]
async fn a_session_goes_by_the_names_of_this_connection() {
    let (mut server, mut connection, _gateway, mut agent) =
        connect(Server::start_old().await).await;
    prompted(&mut connection, &mut agent, "t1", "s1").await;
    let (mut connection, _) = replace(&mut server, connection, &mut agent).await;
    for name in ["s2", "s3"] {
        let given = prompted(&mut connection, &mut agent, "t1", name).await;
        assert_eq!(given, "s1");
    }
    let (mut connection, _) = replace(&mut server, connection, &mut agent).await;
    let given = prompted(&mut connection, &mut agent, "t1", "s2").await;
    assert_eq!(given, "s1");
    agent.say(chunk("s1", "hello")).await;
    assert_eq!(connection.message().await, chunk("s2", "hello"));
}

#[tokio::test]
async fn an_initialize_that_fails_later_is_told_and_can_be_tried_again() {
    let (mut server, mut connection, _gateway, mut agent) =
        connect(Server::start_old().await).await;
    connection.request(json!(1), "initialize", json!({})).await;
    let mut asked = agent.expect("initialize").await;
    for (waits, again, agents) in [(3, 4, "1:4"), (5, 6, "2:6")] {
        (connection, _) = replace(&mut server, connection, &mut agent).await;
        // The agent is not asked twice at once: this waits for the same answer.
        connection
            .request(json!(waits), "initialize", json!({}))
            .await;
        let error = json!({ "code": -32603, "message": "not yet" });
        // Nothing has an order with what the agent says, so the request is
        // surely there only once another after it has come through.
        connection.send(r#"{"jsonrpc":"2.0","method":"now"}"#).await;
        agent.expect("now").await;
        agent
            .say(json!({ "jsonrpc": "2.0", "id": asked["id"], "error": error }))
            .await;
        let told = json!({ "jsonrpc": "2.0", "id": waits, "error": error });
        assert_eq!(connection.message().await, told);
        connection
            .request(json!(again), "initialize", json!({}))
            .await;
        asked = agent.expect("initialize").await;
        assert_eq!(asked["id"], agents);
    }
    agent.answer(&asked, json!({ "protocolVersion": 1 })).await;
    assert_eq!(connection.message().await["id"], 6);
}

#[tokio::test]
async fn hands_the_running_turn_to_a_new_connection() {
    let (mut server, mut connection, mut gateway, mut agent) = ready().await;
    let prompt = start_turn(&mut connection, &mut agent).await;
    agent.say(chunk("s1", "one")).await;
    agent.say(permission("answered", "s1")).await;
    connection.message().await;
    connection.message().await;
    connection.send(r#"{"jsonrpc":"2.0","id":"answered","result":{"outcome":{"outcome":"selected","optionId":"yes"}}}"#).await;
    agent.message().await;
    agent.say(permission("open", "s1")).await;
    connection.message().await;
    connection.cut();

    // What it says meanwhile is part of the turn too.
    let mut connection = server.connection().await;
    agent.say(chunk("s1", "two")).await;
    agent
        .say(json!({ "jsonrpc": "2.0", "method": "session/update", "params": { "sessionId": "s1", "update": { "sessionUpdate": "current_mode_update", "currentModeId": "code" } } }))
        .await;
    agent.say(chunk("s1", "three")).await;
    settle().await;
    connection
        .control(json!({ "agentrqBridge": "welcome", "connectionId": "c2", "resumed": false }))
        .await;
    let offer = offered(&mut connection).await;
    assert_eq!(offer["connectionId"], "c1");
    assert_eq!(
        (&offer["taskId"], &offer["turn"], &offer["sessionId"]),
        (&json!("t1"), &json!("turn-1"), &json!("s1"))
    );
    assert_eq!(offer["session"]["modes"]["currentModeId"], "code");

    connection
        .control(json!({ "agentrqBridge": "turn", "accepted": true }))
        .await;
    gateway
        .says("AgentRQ took the running turn over; the agent carries on.")
        .await;
    let mut replayed = Vec::new();
    loop {
        let message = connection.message().await;
        if message["method"] == "agentrq/caughtUp" {
            break;
        }
        replayed.push(message);
    }
    assert_eq!(
        replayed,
        [
            chunk("s1", "one"),
            permission("open", "s1"),
            chunk("s1", "two"),
            chunk("s1", "three")
        ]
    );

    agent.say(chunk("s1", "four")).await;
    assert_eq!(connection.message().await, chunk("s1", "four"));
    connection
        .send(r#"{"jsonrpc":"2.0","id":"open","result":{}}"#)
        .await;
    assert_eq!(agent.message().await["id"], "open");
    agent
        .answer(&prompt, json!({ "stopReason": "end_turn" }))
        .await;
    assert_eq!(
        connection.message().await,
        json!({ "jsonrpc": "2.0", "id": 0, "result": { "stopReason": "end_turn" } })
    );
}

#[tokio::test]
async fn a_turn_of_over_16_mib_is_not_handed_over_but_cancelled() {
    let (mut server, mut connection, _gateway, mut agent) = ready().await;
    start_turn(&mut connection, &mut agent).await;
    let long = chunk("s1", &"x".repeat(1024 * 1024));
    for _ in 0..17 {
        agent.say(long.clone()).await;
        assert_eq!(connection.message().await, long);
    }
    connection.cut();
    let mut connection = server.connection().await;
    connection
        .control(json!({ "agentrqBridge": "welcome", "connectionId": "c2", "resumed": false }))
        .await;
    assert_eq!(
        connection.told("turn").await,
        json!({ "agentrqBridge": "turn", "connectionId": "c1" }),
        "it names no turn"
    );
    assert_eq!(
        agent.expect("session/cancel").await["params"]["sessionId"],
        "s1"
    );
    // What comes next is not disturbed by it.
    connection
        .request(json!(9), "session/new", json!({ "mcpServers": [] }))
        .await;
    agent.expect("session/new").await;
}

#[tokio::test]
async fn a_turn_that_ended_meanwhile_is_handed_over_with_its_answer() {
    let (mut server, mut connection, _gateway, mut agent) = ready().await;
    let prompt = start_turn(&mut connection, &mut agent).await;
    connection.cut();
    let mut connection = server.connection().await;
    agent.say(chunk("s1", "done")).await;
    agent
        .answer(&prompt, json!({ "stopReason": "end_turn" }))
        .await;
    settle().await;
    connection
        .control(json!({ "agentrqBridge": "welcome", "connectionId": "c2", "resumed": false }))
        .await;
    assert_eq!(offered(&mut connection).await["turn"], "turn-1");
    connection
        .control(json!({ "agentrqBridge": "turn", "accepted": true }))
        .await;
    assert_eq!(connection.message().await, chunk("s1", "done"));
    assert_eq!(connection.message().await["method"], "agentrq/caughtUp");
    assert_eq!(connection.message().await["id"], 0);
}

#[tokio::test]
async fn a_taken_turn_can_still_be_cancelled() {
    let (mut server, mut connection, _gateway, mut agent) = ready().await;
    let prompt = start_turn(&mut connection, &mut agent).await;
    connection.cut();
    let mut connection = server.welcome("c2").await;
    offered(&mut connection).await;
    connection
        .control(json!({ "agentrqBridge": "turn", "accepted": true }))
        .await;
    connection.line().await;
    connection
        .send(r#"{"jsonrpc":"2.0","method":"$/cancel_request","params":{"requestId":0}}"#)
        .await;
    assert_eq!(
        agent.expect("$/cancel_request").await["params"]["requestId"],
        prompt["id"]
    );
}

#[tokio::test]
async fn a_turn_nobody_takes_is_cancelled() {
    let (mut server, mut connection, mut gateway, mut agent) = ready().await;
    start_turn(&mut connection, &mut agent).await;
    agent.say(permission("open", "s1")).await;
    connection.message().await;
    connection.cut();
    let mut connection = server.welcome("c2").await;
    offered(&mut connection).await;
    connection
        .control(json!({ "agentrqBridge": "turn", "accepted": false }))
        .await;
    gateway
        .says("AgentRQ did not take the running turn over; cancelling it.")
        .await;
    assert_eq!(
        agent.message().await["result"]["outcome"]["outcome"],
        "cancelled"
    );
    agent.expect("session/cancel").await;
}

#[tokio::test]
async fn starts_the_agent_again_when_asked_to() {
    let (mut server, mut connection, mut gateway, mut agent) = bridged().await;
    let first = connection
        .header("x-agentrq-agent-instance")
        .unwrap()
        .to_owned();
    connection
        .control(json!({ "agentrqBridge": "restart", "reason": "new settings" }))
        .await;
    gateway.says("Restarting the agent: new settings").await;
    // The connection is the old agent's, and so is what still comes on it.
    connection.send("{\"late\":1}").await;
    agent.gone().await;
    let mut agent = gateway.agent().await;
    let mut connection = server.welcome("c2").await;
    assert_eq!(connection.header("x-agentrq-resume"), None);
    connection.send("{\"new\":1}").await;
    assert_eq!(agent.line().await, "{\"new\":1}");
    let second = connection
        .header("x-agentrq-agent-instance")
        .unwrap()
        .to_owned();
    assert_ne!(first, second);

    connection.close(4000, "once more").await;
    gateway.says("Restarting the agent: once more").await;
    let _third = gateway.agent().await;
    let mut connection = server.welcome("c3").await;
    assert_eq!(connection.header("x-agentrq-resume"), None);
    assert_ne!(
        connection.header("x-agentrq-agent-instance"),
        Some(&*second)
    );
    connection
        .control(json!({ "agentrqBridge": "restart" }))
        .await;
    gateway
        .says("Restarting the agent: AgentRQ asked for it")
        .await;
}

#[cfg(unix)]
#[tokio::test]
async fn what_a_replaced_agent_still_says_goes_nowhere() {
    let mut server = Server::start_old().await;
    let agent = stubborn_agent();
    let [shell, c, script, fake] = agent.each_ref().map(String::as_str);
    let args = ["--", shell, c, script, fake];
    let mut gateway = Gateway::start(&Workspace::of(&server), &args).await;
    let mut connection = server.welcome("c1").await;
    let mut replaced = gateway.agent().await;
    connection
        .control(json!({ "agentrqBridge": "restart" }))
        .await;
    let mut agent = gateway.agent().await;
    let mut connection = server.welcome("c2").await;

    // While a session opens, a page to sign in at would be shown.
    connection.request(json!(1), "session/new", json!({})).await;
    let request = agent.expect("session/new").await;
    let page = "Open https://sign.in/?redirect_uri=http%3A%2F%2F127.0.0.1%3A1%2Fback";
    replaced.complain(page).await;
    replaced.write("{\"late\":1}\n").await;
    settle().await;
    agent.answer(&request, json!({ "sessionId": "s1" })).await;
    assert_eq!(connection.message().await["id"], 1);
    assert!(!gateway.said().contains("sign"), "{}", gateway.said());
}

#[tokio::test]
async fn reports_an_agent_that_died_and_starts_it_again() {
    let (mut server, mut connection, mut gateway, mut agent) = bridged().await;
    for n in 0..50 {
        agent.complain(&format!("line {n}")).await;
    }
    agent.write("{\"last\":1}\n").await;
    connection.line().await;
    agent.exit(3).await;
    let tail = connection.told("stderr").await;
    let lines: Vec<_> = (10..50).map(|n| format!("line {n}")).collect();
    assert_eq!(tail["lines"], json!(lines));
    let exit = connection.told("exit").await;
    assert_eq!((&exit["code"], &exit["signal"]), (&json!(3), &Value::Null));
    connection.closed().await;
    gateway
        .says("The agent exited (code=3, signal=null).")
        .await;
    gateway.says("Starting it again in 2 s.").await;
    let _second = gateway.agent().await;
    assert_eq!(server.connection().await.header("x-agentrq-resume"), None);
}

#[tokio::test]
async fn names_what_went_wrong_as_a_session_opens() {
    let (_server, mut connection, mut gateway, mut agent) = ready().await;
    connection.request(json!(2), "session/new", json!({})).await;
    agent.expect("session/new").await;
    agent.complain("cannot open the database").await;
    settle().await;
    agent.say(json!({ "jsonrpc": "2.0", "id": 2, "error": { "code": -32000, "message": "no session" } })).await;
    assert_eq!(
        connection.told("stderr").await["lines"],
        json!(["cannot open the database"])
    );
    assert_eq!(
        connection.told("stderr").await["lines"],
        json!(["[acp-gateway] session/new failed: no session"])
    );
    assert_eq!(connection.message().await["error"]["message"], "no session");
    gateway.says("cannot open the database").await;
}

#[tokio::test]
async fn shows_what_the_agent_says_while_it_signs_in() {
    let (_server, mut connection, mut gateway, mut agent) = ready().await;
    agent.complain("not for the terminal").await;
    settle().await;
    connection
        .request(json!(2), "authenticate", json!({ "methodId": "browser" }))
        .await;
    let request = agent.expect("authenticate").await;
    gateway
        .says("[auth] The agent requires authentication (browser); waiting for sign-in...")
        .await;
    agent.complain("Open https://sign.in/here").await;
    gateway.says("Open https://sign.in/here").await;
    agent.answer(&request, json!({})).await;
    let said = gateway.says("[auth] Logged in with \"browser\".").await;
    assert!(!said.contains("not for the terminal"), "{said}");
}

#[tokio::test]
async fn an_agent_that_cannot_start_ends_the_gateway_before_it_connects() {
    let server = Server::start().await;
    let gateway = Gateway::start(&Workspace::of(&server), &["--", "no-such-agent"]).await;
    let finished = gateway.finish().await;
    assert_eq!(finished.code, Some(1));
    assert!(
        finished
            .stderr
            .contains("Agent command \"no-such-agent\" was not found."),
        "{}",
        finished.stderr
    );
    assert!(std::path::Path::new(&fake_agent()).exists());
}
