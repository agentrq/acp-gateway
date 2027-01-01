//! As much of HTTP as the tests need: an answer to a plain GET.

use std::collections::HashMap;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// What a plain request is answered with.
#[derive(Clone, Debug)]
pub struct Answer {
    /// The status code.
    pub status: u16,
    /// Headers besides the ones every answer has.
    pub headers: Vec<(String, String)>,
    /// The body.
    pub body: String,
}

impl Answer {
    /// An answer with a body and no headers of its own.
    pub fn new(status: u16, body: &str) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: body.to_owned(),
        }
    }

    /// The same answer with a header.
    #[must_use]
    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_owned(), value.to_owned()));
        self
    }

    pub(crate) async fn send(&self, socket: &mut TcpStream) {
        use std::fmt::Write as _;
        let mut head = format!(
            "HTTP/1.1 {} Status\r\nContent-Length: {}\r\nConnection: close\r\n",
            self.status,
            self.body.len()
        );
        for (name, value) in &self.headers {
            write!(head, "{name}: {value}\r\n").unwrap();
        }
        // A client that hung up has seen enough.
        socket
            .write_all(format!("{head}\r\n{}", self.body).as_bytes())
            .await
            .ok();
        socket.shutdown().await.ok();
    }
}

/// A request's first line and its headers, by their lowercase names.
#[derive(Clone, Debug, Default)]
pub struct Head {
    /// The path asked for, with its query.
    pub path: String,
    /// The headers.
    pub headers: HashMap<String, String>,
}

/// Reads a request's head without taking it from the socket, so that a
/// WebSocket handshake can still read it itself.
pub(crate) async fn peek(socket: &TcpStream) -> Option<Head> {
    let mut seen = vec![0; 64 * 1024];
    loop {
        let n = socket.peek(&mut seen).await.ok()?;
        if n == 0 {
            return None;
        }
        let text = String::from_utf8_lossy(&seen[..n]).into_owned();
        if let Some(end) = text.find("\r\n\r\n") {
            let mut lines = text[..end].split("\r\n");
            let path = lines.next()?.split(' ').nth(1)?.to_owned();
            let headers = lines
                .filter_map(|line| line.split_once(':'))
                .map(|(name, value)| (name.to_ascii_lowercase(), value.trim().to_owned()))
                .collect();
            return Some(Head { path, headers });
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
}

/// Takes the head from the socket after all, when it was a plain request.
pub(crate) async fn take(socket: &mut TcpStream) {
    let mut taken = vec![0; 64 * 1024];
    // The whole head is there already, so one read takes it.
    let _length = socket.read(&mut taken).await;
}

/// Serves one body at every path: an agent registry, say.
pub struct FileServer {
    /// Where it is.
    pub url: String,
}

impl FileServer {
    /// Starts serving `answer`.
    pub async fn start(answer: Answer) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/registry.json", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                if peek(&socket).await.is_some() {
                    take(&mut socket).await;
                    answer.send(&mut socket).await;
                }
            }
        });
        Self { url }
    }
}
