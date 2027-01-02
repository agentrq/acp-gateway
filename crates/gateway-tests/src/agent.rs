//! The test's end of a running fake agent.

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::net::tcp::OwnedWriteHalf;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

use crate::within;

/// A fake agent the gateway has started.
pub struct Agent {
    /// What it was started with, after the program's name.
    pub args: Vec<String>,
    /// The directory it was started in.
    pub cwd: String,
    env: Value,
    reports: UnboundedReceiver<String>,
    orders: OwnedWriteHalf,
}

impl Agent {
    pub(crate) async fn greet(socket: TcpStream) -> Self {
        let (read, orders) = socket.into_split();
        let mut reports = BufReader::new(read).lines();
        let hello = within("the agent's hello", reports.next_line()).await;
        let hello: Value = serde_json::from_str(&hello.unwrap().unwrap()).unwrap();
        let hello = &hello["hello"];
        // Taken at once, even while the test does not look: a socket that is
        // full one way may hold up the other way too.
        let (taken, reported) = unbounded_channel();
        tokio::spawn(async move {
            while let Ok(Some(report)) = reports.next_line().await {
                if taken.send(report).is_err() {
                    break;
                }
            }
        });
        Self {
            args: serde_json::from_value(hello["args"].clone()).unwrap(),
            cwd: hello["cwd"].as_str().unwrap().to_owned(),
            env: hello["env"].clone(),
            reports: reported,
            orders,
        }
    }

    /// A variable of its environment.
    pub fn env(&self, name: &str) -> Option<&str> {
        self.env[name].as_str()
    }

    async fn report(&mut self) -> Option<Value> {
        let line = self.reports.recv().await?;
        Some(serde_json::from_str(&line).unwrap())
    }

    /// The next line on its stdin, as it came.
    pub async fn line(&mut self) -> String {
        let report = within("a line on the agent's stdin", self.report()).await;
        let report = report.expect("the agent is still running");
        match report["stdin"].as_str() {
            Some(line) => line.to_owned(),
            None => panic!("expected a line on the agent's stdin, got {report}"),
        }
    }

    /// The next line on its stdin, as JSON.
    pub async fn message(&mut self) -> Value {
        let line = self.line().await;
        serde_json::from_str(&line).unwrap_or_else(|_| panic!("the agent was sent {line}"))
    }

    /// The next line on its stdin, which has to be a request or notification of `method`.
    pub async fn expect(&mut self, method: &str) -> Value {
        let message = self.message().await;
        assert_eq!(message["method"], method, "the agent was sent {message}");
        message
    }

    async fn order(&mut self, order: Value) {
        self.orders
            .write_all(format!("{order}\n").as_bytes())
            .await
            .unwrap();
    }

    /// Writes to its stdout, exactly this.
    pub async fn write(&mut self, text: &str) {
        self.order(json!({ "stdout": text })).await;
    }

    /// Writes one message to its stdout, on a line of its own.
    pub async fn say(&mut self, message: Value) {
        self.write(&format!("{message}\n")).await;
    }

    /// Answers a request with `result`.
    pub async fn answer(&mut self, request: &Value, result: Value) {
        self.say(json!({ "jsonrpc": "2.0", "id": request["id"], "result": result }))
            .await;
    }

    /// Writes one line to its stderr.
    pub async fn complain(&mut self, line: &str) {
        self.mutter(&format!("{line}\n")).await;
    }

    /// Writes to its stderr, exactly this.
    pub async fn mutter(&mut self, text: &str) {
        self.order(json!({ "stderr": text })).await;
    }

    /// Ends it with this code.
    pub async fn exit(&mut self, code: i32) {
        self.order(json!({ "exit": code })).await;
    }

    /// Waits for the process to end, whatever it still hears before that.
    pub async fn gone(&mut self) {
        self.last_lines().await;
    }

    /// The same, and returns the lines it still hears on its stdin.
    pub async fn last_lines(&mut self) -> Vec<String> {
        let mut lines = Vec::new();
        within("the agent to end", async {
            while let Some(report) = self.report().await {
                lines.extend(report["stdin"].as_str().map(str::to_owned));
            }
        })
        .await;
        lines
    }
}
