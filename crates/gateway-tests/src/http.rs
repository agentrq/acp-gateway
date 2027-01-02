//! As much of HTTP as the tests need: an answer to a plain GET.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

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
    pub body: Vec<u8>,
}

impl Answer {
    /// An answer with a body and no headers of its own.
    pub fn new(status: u16, body: &str) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: body.into(),
        }
    }

    /// An answer that is a file.
    pub fn file(body: Vec<u8>) -> Self {
        Self {
            body,
            ..Self::new(200, "")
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
        let all = [format!("{head}\r\n").as_bytes(), &self.body].concat();
        socket.write_all(&all).await.ok();
        socket.shutdown().await.ok();
    }
}

/// A request's first line and its headers, by their lowercase names.
#[derive(Clone, Debug, Default)]
pub struct Head {
    /// What is done, such as `GET`.
    pub method: String,
    /// The path asked for, with its query.
    pub path: String,
    /// The headers.
    pub headers: HashMap<String, String>,
    /// The name of each header as it came, in lowercase.
    names: Vec<String>,
}

impl Head {
    /// How often this header is there.
    pub fn times(&self, name: &str) -> usize {
        self.names.iter().filter(|known| *known == name).count()
    }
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
            let mut first = lines.next()?.split(' ').map(str::to_owned);
            let (method, path) = (first.next()?, first.next()?);
            let headers: Vec<_> = lines
                .filter_map(|line| line.split_once(':'))
                .map(|(name, value)| (name.to_ascii_lowercase(), value.trim().to_owned()))
                .collect();
            return Some(Head {
                method,
                path,
                names: headers.iter().map(|(name, _)| name.clone()).collect(),
                headers: headers.into_iter().collect(),
            });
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

/// The same where a body may follow, which stays.
pub(crate) async fn take_head(socket: &mut TcpStream) {
    let mut end = 0;
    while end < 4 {
        let Ok(byte) = socket.read_u8().await else {
            return;
        };
        end = match (end, byte) {
            (0 | 2, b'\r') | (1 | 3, b'\n') => end + 1,
            (_, b'\r') => 1,
            _ => 0,
        };
    }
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

/// Serves files by their paths, and counts how often each was asked for.
pub struct Files {
    /// Where they are, without a slash at the end.
    pub url: String,
    files: Arc<Mutex<HashMap<String, (Answer, usize)>>>,
}

impl Files {
    /// Starts serving nothing.
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let files = Arc::new(Mutex::new(HashMap::new()));
        let served: Arc<Mutex<HashMap<String, (Answer, usize)>>> = Arc::clone(&files);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let served = Arc::clone(&served);
                tokio::spawn(async move {
                    let Some(head) = peek(&socket).await else {
                        return;
                    };
                    take(&mut socket).await;
                    let answer = served.lock().unwrap().get_mut(&head.path).map(|file| {
                        file.1 += 1;
                        file.0.clone()
                    });
                    let missing = || Answer::new(404, "");
                    answer.unwrap_or_else(missing).send(&mut socket).await;
                });
            }
        });
        Self { url, files }
    }

    /// Serves `answer` at `path`, and returns its address.
    pub fn serve(&self, path: &str, answer: Answer) -> String {
        let mut files = self.files.lock().unwrap();
        files.insert(path.to_owned(), (answer, 0));
        format!("{}{path}", self.url)
    }

    /// How often `path` was asked for.
    pub fn asked(&self, path: &str) -> usize {
        self.files.lock().unwrap()[path].1
    }
}
