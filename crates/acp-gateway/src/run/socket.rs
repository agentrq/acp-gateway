//! The WebSocket to AgentRQ, as the events it causes.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use futures_util::stream::{FuturesUnordered, SplitSink, SplitStream};
use futures_util::{SinkExt as _, StreamExt as _};
use hyper_util::client::proxy::matcher::Intercept;
use rustls::pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::net::TcpStream;
use tokio::sync::mpsc::{Receiver, Sender, UnboundedReceiver, UnboundedSender};
use tokio::sync::mpsc::{channel, unbounded_channel};
use tokio::task::JoinHandle;
use tokio_rustls::TlsConnector;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::handshake::client::Request;
use tokio_tungstenite::tungstenite::http::{HeaderName, HeaderValue};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::protocol::frame::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::{Message, Utf8Bytes};
use tokio_tungstenite::{Connector, MaybeTlsStream, WebSocketStream};

use crate::bridge::Event;
use crate::control::SUBPROTOCOLS;
use crate::http::{self, Proxies};
use crate::names;

/// How long an address may take to answer before the next one is tried beside it.
const NEXT_ADDRESS: Duration = Duration::from_millis(250);
/// How long AgentRQ may take to close a connection that is over. Someone who
/// ends the gateway while AgentRQ is away waits for this.
const GOODBYE: Duration = Duration::from_secs(2);
/// How much longer it may take while there is still something to send.
const LAST_WORDS: Duration = Duration::from_secs(3);
/// A frame AgentRQ may send: what fits in a line, and room for more.
const MAX_MESSAGE: usize = 64 * 1024 * 1024;
/// What a proxy may answer before it connects.
const MAX_PROXY_ANSWER: usize = 16 * 1024;
/// Closed without a reason, and closed without a close.
const NO_CODE: u16 = 1005;
const ABNORMAL: u16 = 1006;

/// A connection to AgentRQ, or to the proxy that leads there.
pub(super) trait Pipe: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Pipe for T {}

type Stream = WebSocketStream<MaybeTlsStream<Box<dyn Pipe>>>;

/// A connection, from the first try to reach AgentRQ.
pub(super) struct Socket {
    events: Receiver<Event>,
    outgoing: UnboundedSender<Message>,
    /// How many bytes wait to be sent.
    waiting: Arc<AtomicUsize>,
    task: JoinHandle<()>,
    open: bool,
}

impl Socket {
    /// Starts to connect; fails at once when that can never work.
    pub(super) fn connect(
        endpoint: &str,
        headers: Vec<(&'static str, String)>,
    ) -> Result<Self, String> {
        let request = request(endpoint, headers)?;
        let (sender, events) = channel(16);
        let (outgoing, messages) = unbounded_channel();
        let waiting = Arc::new(AtomicUsize::new(0));
        let task = tokio::spawn(converse(request, sender, messages, Arc::clone(&waiting)));
        Ok(Self {
            events,
            outgoing,
            waiting,
            task,
            open: false,
        })
    }

    /// What happens next. Nothing is lost when this is dropped before it is done.
    pub(super) async fn next(&mut self) -> Event {
        let event = self.events.recv().await;
        self.open |= matches!(event, Some(Event::Open(_)));
        event.unwrap_or_else(|| Event::Closed(ABNORMAL, String::new()))
    }

    pub(super) fn send(&self, frame: Utf8Bytes) {
        self.waiting.fetch_add(frame.len(), Ordering::Relaxed);
        // Without a receiver the connection is over, which an event tells.
        let _over = self.outgoing.send(Message::Text(frame));
    }

    pub(super) fn waiting(&self) -> usize {
        self.waiting.load(Ordering::Relaxed)
    }

    /// Closes the connection once everything is sent, which the task returned
    /// does on its own. AgentRQ may be gone, and is not waited for long.
    pub(super) fn close(self) -> Option<JoinHandle<()>> {
        if !self.open {
            self.task.abort();
            return None;
        }
        let normal = CloseFrame {
            code: CloseCode::Normal,
            reason: Utf8Bytes::default(),
        };
        let _over = self.outgoing.send(Message::Close(Some(normal)));
        let (mut task, waiting) = (self.task, self.waiting);
        Some(tokio::spawn(async move {
            for patience in [GOODBYE, LAST_WORDS] {
                let over = tokio::time::timeout(patience, &mut task).await.is_ok();
                if over || waiting.load(Ordering::Relaxed) == 0 {
                    break;
                }
            }
            task.abort();
        }))
    }
}

fn request(endpoint: &str, headers: Vec<(&'static str, String)>) -> Result<Request, String> {
    let request = endpoint.into_client_request();
    let mut request = request.map_err(|error| http::because(&error))?;
    let protocols = ("Sec-WebSocket-Protocol", SUBPROTOCOLS.join(", "));
    for (name, value) in headers.into_iter().chain([protocols]) {
        let read = HeaderValue::from_str(&value);
        let value = read.map_err(|_| format!("the {name} header cannot be sent"))?;
        let name = HeaderName::from_bytes(name.as_bytes()).map_err(|error| error.to_string())?;
        request.headers_mut().insert(name, value);
    }
    Ok(request)
}

/// Connects, and passes messages both ways until the connection is over.
async fn converse(
    request: Request,
    events: Sender<Event>,
    outgoing: UnboundedReceiver<Message>,
    waiting: Arc<AtomicUsize>,
) {
    let (stream, protocol) = match open(request, &Proxies::of_environment()).await {
        Ok(opened) => opened,
        Err(reason) => {
            let _nobody = events.send(Event::Closed(ABNORMAL, reason)).await;
            return;
        }
    };
    let _nobody = events.send(Event::Open(protocol)).await;
    let (sink, stream) = stream.split();
    let mut read = std::pin::pin!(read(stream, events));
    tokio::select! {
        () = &mut read => {}
        // Everything is said: AgentRQ's own close is next.
        () = write(sink, outgoing, &waiting) => read.await,
    }
}

pub(super) async fn open(request: Request, proxies: &Proxies) -> Result<(Stream, String), String> {
    let uri = request.uri();
    let secure = uri.scheme_str() == Some("wss");
    let host = uri.host().unwrap_or_default();
    let port = uri.port_u16().unwrap_or(if secure { 443 } else { 80 });
    let tcp = match proxies.proxy(secure, host, port)? {
        Some(proxy) => through(&proxy, host, port).await,
        None => reach(host, port).await.map(|tcp| Box::new(tcp) as _),
    };
    let tcp = tcp.map_err(|error| error.to_string())?;
    let connector = if secure {
        Connector::Rustls(http::tls()?)
    } else {
        Connector::Plain
    };
    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE))
        .max_frame_size(Some(MAX_MESSAGE));
    let opened = tokio_tungstenite::client_async_tls_with_config(
        request,
        tcp,
        Some(config),
        Some(connector),
    );
    let (stream, response) = opened.await.map_err(|error| http::because(&error))?;
    let protocol = response.headers().get("Sec-WebSocket-Protocol");
    let protocol = protocol.and_then(|value| value.to_str().ok());
    Ok((stream, protocol.unwrap_or_default().to_owned()))
}

/// Has a proxy connect to `host`.
async fn through(proxy: &Intercept, host: &str, port: u16) -> std::io::Result<Box<dyn Pipe>> {
    let to = proxy.uri();
    let name = to.host().unwrap_or_default();
    let secure = to.scheme_str() == Some("https");
    let at = to.port_u16().unwrap_or(if secure { 443 } else { 80 });
    let tcp = reach(name, at).await?;
    let mut stream: Box<dyn Pipe> = if secure {
        let tls = TlsConnector::from(http::tls().map_err(std::io::Error::other)?);
        let name = ServerName::try_from(http::bare(name).to_owned());
        Box::new(
            tls.connect(name.map_err(std::io::Error::other)?, tcp)
                .await?,
        )
    } else {
        Box::new(tcp)
    };
    let mut request =
        format!("CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\n").into_bytes();
    if let Some(who) = proxy.basic_auth() {
        request.extend([b"Proxy-Authorization: ", who.as_bytes(), b"\r\n"].concat());
    }
    request.extend(b"\r\n");
    stream.write_all(&request).await?;
    // Byte by byte, as what follows the answer is not the proxy's.
    let mut answer = Vec::new();
    while !answer.ends_with(b"\r\n\r\n") && answer.len() < MAX_PROXY_ANSWER {
        answer.push(stream.read_u8().await?);
    }
    let answer = String::from_utf8_lossy(&answer);
    let status = answer.lines().next().unwrap_or_default();
    if status
        .split(' ')
        .nth(1)
        .is_some_and(|code| code.starts_with('2'))
    {
        return Ok(stream);
    }
    Err(std::io::Error::other(format!(
        "the proxy refused: {status}"
    )))
}

/// Connects to the first address of `host` that answers. They are tried one
/// after the other, a little apart, so that one that leads nowhere, as IPv6
/// often does, does not hold the others up.
async fn reach(host: &str, port: u16) -> std::io::Result<TcpStream> {
    let host = http::bare(host);
    let found: Vec<SocketAddr> = names::look_up(host, port).await?;
    // By turns, as all of one kind may lead nowhere.
    let first_is_v6 = found.first().is_some_and(SocketAddr::is_ipv6);
    let (first, second): (Vec<SocketAddr>, Vec<SocketAddr>) = found
        .iter()
        .partition(|address| address.is_ipv6() == first_is_v6);
    let by_turns = (0..found.len()).flat_map(|index| [first.get(index), second.get(index)]);
    let addresses: Vec<SocketAddr> = by_turns.flatten().copied().collect();
    let mut addresses = addresses.into_iter();
    let mut attempts = FuturesUnordered::new();
    let mut failed = std::io::Error::new(
        std::io::ErrorKind::NotFound,
        format!("{host} has no address"),
    );
    loop {
        match addresses.next() {
            Some(address) => attempts.push(TcpStream::connect(address)),
            None => {
                if attempts.is_empty() {
                    return Err(failed);
                }
            }
        }
        let more = addresses.len() > 0;
        tokio::select! {
            Some(outcome) = attempts.next() => match outcome {
                Ok(stream) => {
                    let _slower = stream.set_nodelay(true);
                    return Ok(stream);
                }
                Err(error) => failed = error,
            },
            () = tokio::time::sleep(NEXT_ADDRESS), if more => {}
        }
    }
}

/// Reports what AgentRQ sends, and at last that the connection is over.
async fn read(mut stream: SplitStream<Stream>, events: Sender<Event>) {
    let mut over = None;
    while let Some(message) = stream.next().await {
        let event = match message {
            Ok(Message::Text(text)) => Event::Frame(text),
            Ok(Message::Binary(_)) => Event::Binary,
            Ok(Message::Ping(_)) => Event::Ping,
            Ok(Message::Close(frame)) => {
                let (code, reason) = frame.map_or((NO_CODE, String::new()), |frame| {
                    (frame.code.into(), frame.reason.to_string())
                });
                Event::Closed(code, reason)
            }
            Ok(Message::Pong(_) | Message::Frame(_)) => continue,
            Err(error) => {
                over.get_or_insert_with(|| http::because(&error));
                break;
            }
        };
        // Nobody listens once this side has closed, but AgentRQ's close is
        // still waited for.
        let _nobody = events.send(event).await;
    }
    let over = Event::Closed(ABNORMAL, over.unwrap_or_default());
    let _nobody = events.send(over).await;
}

/// Sends what comes, as much as there is at once, until a close or an error.
async fn write(
    mut sink: SplitSink<Stream, Message>,
    mut outgoing: UnboundedReceiver<Message>,
    waiting: &AtomicUsize,
) {
    while let Some(message) = outgoing.recv().await {
        let mut next = Some(message);
        let mut bytes = 0;
        while let Some(message) = next {
            let last = message.is_close();
            if !last {
                bytes += message.len();
            }
            if sink.feed(message).await.is_err() {
                return;
            }
            if last {
                if sink.flush().await.is_ok() {
                    waiting.fetch_sub(bytes, Ordering::Relaxed);
                }
                return;
            }
            next = outgoing.try_recv().ok();
        }
        if sink.flush().await.is_err() {
            return;
        }
        waiting.fetch_sub(bytes, Ordering::Relaxed);
    }
}
