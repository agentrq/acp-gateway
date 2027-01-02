//! What the bridge's tests start from.
#![allow(dead_code, reason = "each test file uses what it needs")]

use std::sync::LazyLock;

use gateway_tests::{Agent, Connection, Gateway, Server, Workspace};
use serde_json::{Value, json};

/// The prompt of [`turn`]'s task.
pub static PROMPT: LazyLock<Value> =
    LazyLock::new(|| json!([{ "type": "text", "text": "[Task t1]\nDo it" }]));

/// A gateway connected to an AgentRQ that can take turns over, with its agent.
pub async fn bridged() -> (Server, Connection, Gateway, Agent) {
    connect(Server::start().await).await
}

/// The same, connected to `server`.
pub async fn connect(server: Server) -> (Server, Connection, Gateway, Agent) {
    connect_with(server, &[]).await
}

/// The same, started with `args`.
pub async fn connect_with(
    mut server: Server,
    args: &[&str],
) -> (Server, Connection, Gateway, Agent) {
    let mut gateway = Gateway::bridge(&Workspace::of(&server), args).await;
    let mut connection = server.welcome("c1").await;
    if connection.header("sec-websocket-protocol").is_some() {
        // Every new connection is told of the running turn, here that there is none.
        connection = told_of_no_turn(connection, &server).await;
    }
    let agent = gateway.agent().await;
    (server, connection, gateway, agent)
}

async fn told_of_no_turn(mut connection: Connection, server: &Server) -> Connection {
    if server.takes_over() {
        let offer = connection.told("turn").await;
        assert_eq!(offer, json!({ "agentrqBridge": "turn" }));
    }
    connection
}

/// A gateway whose agent has answered `initialize`.
pub async fn ready() -> (Server, Connection, Gateway, Agent) {
    let (server, mut connection, gateway, mut agent) = bridged().await;
    handshake(&mut connection, &mut agent, json!({})).await;
    (server, connection, gateway, agent)
}

/// AgentRQ's `initialize`, answered by an agent with these capabilities.
pub async fn handshake(connection: &mut Connection, agent: &mut Agent, capabilities: Value) {
    connection
        .request(json!(1), "initialize", json!({ "protocolVersion": 1 }))
        .await;
    let request = agent.expect("initialize").await;
    agent.answer(&request, initialized(&capabilities)).await;
    assert_eq!(
        connection.message().await["result"],
        initialized(&capabilities)
    );
}

/// What the agent says of itself.
pub fn initialized(capabilities: &Value) -> Value {
    json!({
        "protocolVersion": 1,
        "agentInfo": { "name": "fake", "title": "Fake Agent", "version": "1.2.3" },
        "agentCapabilities": capabilities,
    })
}

/// A `session/new` the agent answers with `session`.
pub async fn open_session(connection: &mut Connection, agent: &mut Agent, session: &str) {
    connection
        .request(json!(2), "session/new", json!({ "mcpServers": [] }))
        .await;
    let request = agent.expect("session/new").await;
    agent
        .answer(
            &request,
            json!({ "sessionId": session, "modes": { "currentModeId": "ask" } }),
        )
        .await;
    assert_eq!(connection.message().await["result"]["sessionId"], session);
}

/// The params of a prompt that starts a turn AgentRQ has a name for.
pub fn turn(task: &str, turn: &str, session: &str) -> Value {
    json!({
        "sessionId": session,
        "prompt": [{ "type": "text", "text": format!("[Task {task}]\nDo it") }],
        "_meta": { "agentrq.com/turn": { "taskId": task, "turn": turn } },
    })
}
