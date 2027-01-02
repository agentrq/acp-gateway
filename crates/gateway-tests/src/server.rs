//! A fake AgentRQ: the preflight's answer and the WebSocket after it.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, WebSocketConfig};

use crate::http::{Answer, Head, peek, take};
use crate::within;

const CONTROL: &str = "{\"agentrqBridge\":";

struct Rules {
    /// Answers to plain requests, the last of which is given for ever.
    plain: VecDeque<Answer>,
    /// How many upgrades to refuse, and with what.
    refuse: VecDeque<Answer>,
    /// The subprotocol picked, if the gateway offers it.
    subprotocol: &'static str,
}

/// A fake AgentRQ.
pub struct Server {
    /// `host:port`.
    pub addr: String,
    rules: Arc<Mutex<Rules>>,
    connections: mpsc::UnboundedReceiver<Connection>,
    preflights: mpsc::UnboundedReceiver<Head>,
}

impl Server {
    /// An AgentRQ that can take a running turn over, as the released one does.
    pub async fn start() -> Self {
        Self::speaking("agentrq.bridge.2").await
    }

    /// An AgentRQ from before it could.
    pub async fn start_old() -> Self {
        Self::speaking("agentrq.bridge.1").await
    }

    async fn speaking(subprotocol: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let rules = Arc::new(Mutex::new(Rules {
            plain: VecDeque::from([Answer::new(426, "upgrade required")]),
            refuse: VecDeque::new(),
            subprotocol,
        }));
        let (connected, connections) = mpsc::unbounded_channel();
        let (asked, preflights) = mpsc::unbounded_channel();
        let served = Arc::clone(&rules);
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                // Or small frames wait for each other, and the gateway looks slow.
                let _ = socket.set_nodelay(true);
                tokio::spawn(serve(
                    socket,
                    Arc::clone(&served),
                    connected.clone(),
                    asked.clone(),
                ));
            }
        });
        Self {
            addr,
            rules,
            connections,
            preflights,
        }
    }

    /// Whether it can take a running turn over.
    pub fn takes_over(&self) -> bool {
        self.rules.lock().unwrap().subprotocol == "agentrq.bridge.2"
    }

    /// Answers plain requests with these, and with the last of them from then on.
    pub fn answer_plain(&self, answers: impl IntoIterator<Item = Answer>) {
        self.rules.lock().unwrap().plain = answers.into_iter().collect();
    }

    /// Refuses the next upgrades with these, one each.
    pub fn refuse_upgrades(&self, answers: impl IntoIterator<Item = Answer>) {
        self.rules.lock().unwrap().refuse = answers.into_iter().collect();
    }

    /// The next plain request.
    pub async fn preflight(&mut self) -> Head {
        within("a preflight request", self.preflights.recv())
            .await
            .unwrap()
    }

    /// The next WebSocket the gateway opens, not yet welcomed.
    pub async fn connection(&mut self) -> Connection {
        within("a connection from the gateway", self.connections.recv())
            .await
            .unwrap()
    }

    /// The next WebSocket, welcomed as a new connection named `id`.
    pub async fn welcome(&mut self, id: &str) -> Connection {
        let mut connection = self.connection().await;
        connection
            .control(json!({ "agentrqBridge": "welcome", "connectionId": id, "resumed": false }))
            .await;
        connection
    }
}

async fn serve(
    mut socket: TcpStream,
    rules: Arc<Mutex<Rules>>,
    connected: mpsc::UnboundedSender<Connection>,
    asked: mpsc::UnboundedSender<Head>,
) {
    let Some(head) = peek(&socket).await else {
        return;
    };
    if !head
        .headers
        .get("upgrade")
        .is_some_and(|u| u.eq_ignore_ascii_case("websocket"))
    {
        take(&mut socket).await;
        let answer = {
            let mut rules = rules.lock().unwrap();
            if rules.plain.len() > 1 {
                rules.plain.pop_front().unwrap()
            } else {
                rules.plain[0].clone()
            }
        };
        asked.send(head).ok();
        return answer.send(&mut socket).await;
    }
    let (refusal, subprotocol) = {
        let mut rules = rules.lock().unwrap();
        (rules.refuse.pop_front(), rules.subprotocol)
    };
    if let Some(answer) = refusal {
        take(&mut socket).await;
        return answer.send(&mut socket).await;
    }
    let pick = |request: &Request, mut response: Response| {
        let offered = request.headers().get("sec-websocket-protocol");
        if offered.is_some_and(|o| {
            o.to_str()
                .unwrap()
                .split(',')
                .any(|p| p.trim() == subprotocol)
        }) {
            response
                .headers_mut()
                .insert("sec-websocket-protocol", subprotocol.parse().unwrap());
        }
        Ok(response)
    };
    let mut config = WebSocketConfig::default();
    config.max_message_size = None;
    config.max_frame_size = None;
    let socket = tokio_tungstenite::accept_hdr_async_with_config(socket, pick, Some(config)).await;
    if let Ok(socket) = socket {
        connected.send(Connection { head, socket }).ok();
    }
}

/// One frame from the gateway.
#[derive(Debug, PartialEq, Eq)]
pub enum Frame {
    /// A control frame of the bridge's own.
    Control(Value),
    /// A line of the agent's, exactly as it arrived.
    Line(String),
    /// The socket's end, with its close code when there was one.
    Closed(Option<u16>),
}

/// One WebSocket of the gateway's.
pub struct Connection {
    head: Head,
    socket: WebSocketStream<TcpStream>,
}

impl Connection {
    /// A header of the upgrade request, by its lowercase name.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.head.headers.get(name).map(String::as_str)
    }

    /// The path the gateway connected to.
    pub fn path(&self) -> &str {
        &self.head.path
    }

    /// Sends a text frame, exactly this.
    pub async fn send(&mut self, frame: &str) {
        self.socket.send(Message::text(frame)).await.unwrap();
    }

    /// Sends a binary frame.
    pub async fn send_binary(&mut self, frame: &[u8]) {
        self.socket
            .send(Message::binary(frame.to_vec()))
            .await
            .unwrap();
    }

    /// Sends a control frame.
    pub async fn control(&mut self, control: Value) {
        self.send(&control.to_string()).await;
    }

    /// Sends a request.
    pub async fn request(&mut self, id: Value, method: &str, params: Value) {
        self.send(
            &json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }).to_string(),
        )
        .await;
    }

    /// The next frame of any kind.
    pub async fn frame(&mut self) -> Frame {
        within("a frame from the gateway", async {
            loop {
                match self.socket.next().await {
                    Some(Ok(Message::Text(text))) if text.starts_with(CONTROL) => {
                        return Frame::Control(serde_json::from_str(&text).unwrap());
                    }
                    Some(Ok(Message::Text(text))) => return Frame::Line(text.to_string()),
                    Some(Ok(Message::Close(close))) => {
                        return Frame::Closed(close.map(|c| c.code.into()));
                    }
                    Some(Ok(_)) => {}
                    Some(Err(_)) | None => return Frame::Closed(None),
                }
            }
        })
        .await
    }

    /// The next line of the agent's, past any control frame.
    pub async fn line(&mut self) -> String {
        loop {
            match self.frame().await {
                Frame::Line(line) => return line,
                Frame::Control(_) => {}
                Frame::Closed(code) => panic!("the gateway closed the socket ({code:?})"),
            }
        }
    }

    /// The next line of the agent's, as JSON.
    pub async fn message(&mut self) -> Value {
        serde_json::from_str(&self.line().await).unwrap()
    }

    /// The next control frame of `kind`, past any other and any line.
    pub async fn told(&mut self, kind: &str) -> Value {
        loop {
            match self.frame().await {
                Frame::Control(control) if control["agentrqBridge"] == kind => return control,
                Frame::Closed(code) => {
                    panic!("the gateway closed the socket ({code:?}) before a {kind}")
                }
                _ => {}
            }
        }
    }

    /// Waits until the gateway has closed it, and returns its close code.
    pub async fn closed(&mut self) -> Option<u16> {
        loop {
            if let Frame::Closed(code) = self.frame().await {
                return code;
            }
        }
    }

    /// Closes it with a code and a reason.
    pub async fn close(mut self, code: u16, reason: &str) {
        let frame = CloseFrame {
            code: code.into(),
            reason: reason.to_owned().into(),
        };
        self.socket.close(Some(frame)).await.ok();
        // Read on to the gateway's own close, so that it is not cut off.
        while let Some(Ok(_)) = self.socket.next().await {}
    }

    /// Cuts it off without a word, as a network does.
    pub fn cut(self) {
        drop(self.socket);
    }
}
