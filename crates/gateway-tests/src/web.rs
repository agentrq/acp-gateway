//! An HTTP server in the test's hands: each request comes to the test, which
//! says what it is answered with, and when.

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

use serde_json::Value;

use crate::http::{peek, take_head};
use crate::{Answer, Head, within};

/// The server.
pub struct Web {
    /// Where it is, without a slash at the end.
    pub url: String,
    asked: mpsc::UnboundedReceiver<Asked>,
}

impl Web {
    /// Starts listening.
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (to_test, asked) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let to_test = to_test.clone();
                tokio::spawn(async move {
                    let Some(head) = peek(&socket).await else {
                        return;
                    };
                    take_head(&mut socket).await;
                    let length = head.headers.get("content-length");
                    let length = length.map_or(0, |length| length.parse().unwrap());
                    let mut body = vec![0; length];
                    if socket.read_exact(&mut body).await.is_ok() {
                        let body = String::from_utf8(body).unwrap();
                        to_test.send(Asked { head, body, socket }).ok();
                    }
                });
            }
        });
        Self { url, asked }
    }

    /// The next request.
    pub async fn asked(&mut self) -> Asked {
        within("a request", self.asked.recv()).await.unwrap()
    }

    /// The next request, however long it takes.
    pub async fn next(&mut self) -> Option<Asked> {
        self.asked.recv().await
    }

    /// The next request, which has to be this one.
    pub async fn asked_for(&mut self, method: &str, path: &str) -> Asked {
        let asked = self.asked().await;
        assert_eq!(
            (asked.head.method.as_str(), asked.head.path.as_str()),
            (method, path),
            "{}",
            asked.body
        );
        asked
    }

    /// Whether nothing was asked that the test has not seen.
    pub fn is_quiet(&mut self) -> bool {
        self.asked.try_recv().is_err()
    }
}

/// A request that waits for its answer.
pub struct Asked {
    /// What it asks for.
    pub head: Head,
    /// What it brings.
    pub body: String,
    socket: TcpStream,
}

impl Asked {
    /// What it brings, as JSON.
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap()
    }

    /// One of its headers.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.head.headers.get(name).map(String::as_str)
    }

    /// Answers it.
    pub async fn answer(mut self, answer: Answer) {
        answer.send(&mut self.socket).await;
    }

    /// Answers it with this text, and hangs up.
    pub async fn send(mut self, text: &str) {
        self.socket.write_all(text.as_bytes()).await.ok();
        self.socket.shutdown().await.ok();
    }

    /// Answers it with JSON.
    pub async fn say(self, json: Value) {
        let answer = Answer::new(200, &json.to_string());
        self.answer(answer.header("Content-Type", "application/json"))
            .await;
    }

    /// Answers it with a stream of events, of which none came yet.
    pub async fn stream(mut self, headers: &[(&str, &str)]) -> Stream {
        use std::fmt::Write as _;
        let mut head = String::from(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n",
        );
        for (name, value) in headers {
            write!(head, "{name}: {value}\r\n").unwrap();
        }
        head.push_str("\r\n");
        self.socket.write_all(head.as_bytes()).await.ok();
        Stream(self.socket)
    }
}

/// A stream of events that is open.
pub struct Stream(TcpStream);

impl Stream {
    /// Sends this text.
    pub async fn send(&mut self, text: &str) {
        let chunk = format!("{:x}\r\n{text}\r\n", text.len());
        self.0.write_all(chunk.as_bytes()).await.ok();
    }

    /// Sends a message.
    pub async fn message(&mut self, json: Value) {
        self.send(&format!("event: message\ndata: {json}\n\n"))
            .await;
    }

    /// Ends it as it should end.
    pub async fn end(mut self) {
        self.0.write_all(b"0\r\n\r\n").await.ok();
        self.0.shutdown().await.ok();
    }

    /// Waits until whoever reads it is gone.
    pub async fn left(mut self) {
        let mut nothing = [0; 64];
        let gone = async { while matches!(self.0.read(&mut nothing).await, Ok(1..)) {} };
        within("the end of a stream", gone).await;
    }
}
