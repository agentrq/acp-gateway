//! The runtime with real processes and a real WebSocket server.

use futures_util::{SinkExt as _, StreamExt as _};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
use tokio_tungstenite::tungstenite::protocol::frame::CloseFrame;

use super::*;
use crate::control::TAKEOVER_SUBPROTOCOL;

type Accepted = WebSocketStream<TcpStream>;

/// Fails a test that waits for what never happens.
async fn soon<T>(what: impl Future<Output = T>) -> T {
    let soon = tokio::time::timeout(Duration::from_secs(20), what);
    soon.await.expect("it did not happen")
}

async fn listen() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/api/acp/v1", listener.local_addr().unwrap());
    (listener, url)
}

/// Takes the next connection as AgentRQ does.
async fn accept(listener: &TcpListener) -> Accepted {
    let (stream, _) = soon(listener.accept()).await.unwrap();
    let pick = |_: &Request, mut response: Response| {
        let protocol = TAKEOVER_SUBPROTOCOL.parse().unwrap();
        response
            .headers_mut()
            .insert("Sec-WebSocket-Protocol", protocol);
        Ok(response)
    };
    soon(tokio_tungstenite::accept_hdr_async(stream, pick))
        .await
        .unwrap()
}

/// Answers the next HTTP request with `status`.
async fn answer(listener: &TcpListener, status: &str) {
    let (mut stream, _) = soon(listener.accept()).await.unwrap();
    let _request = stream.read(&mut [0; 4096]).await.unwrap();
    let answer = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    stream.write_all(answer.as_bytes()).await.unwrap();
}

fn closing(code: u16, reason: &str) -> Message {
    Message::Close(Some(CloseFrame {
        code: code.into(),
        reason: reason.to_owned().into(),
    }))
}

mod socket {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;

    use super::super::socket::open;
    use super::*;
    use crate::http::Proxies;

    async fn connected() -> (Socket, Accepted, TcpListener) {
        let (listener, url) = listen().await;
        let mut socket = Socket::connect(&url, vec![("X-Test", "a".into())]).unwrap();
        let server = accept(&listener).await;
        let Event::Open(protocol) = soon(socket.next()).await else {
            panic!("not open")
        };
        assert_eq!(protocol, TAKEOVER_SUBPROTOCOL);
        (socket, server, listener)
    }

    async fn closed(socket: &mut Socket) -> (u16, String) {
        match soon(socket.next()).await {
            Event::Closed(code, reason) => (code, reason),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn messages_arrive_both_ways() {
        let (mut socket, mut server, _listener) = connected().await;
        socket.send("one".into());
        socket.send("two".into());
        for text in ["one", "two"] {
            assert_eq!(
                soon(server.next()).await.unwrap().unwrap(),
                Message::from(text)
            );
        }
        while socket.waiting() > 0 {
            tokio::task::yield_now().await;
        }
        for message in [
            Message::from("text"),
            Message::from(vec![1]),
            Message::Pong(vec![].into()),
            Message::Ping(vec![].into()),
            closing(4000, "again"),
        ] {
            server.send(message).await.unwrap();
        }
        assert!(matches!(soon(socket.next()).await, Event::Frame(text) if text == "text"));
        assert!(matches!(soon(socket.next()).await, Event::Binary));
        assert!(matches!(soon(socket.next()).await, Event::Ping));
        assert_eq!(closed(&mut socket).await, (4000, "again".into()));
        assert!(matches!(
            soon(server.next()).await,
            Some(Ok(Message::Pong(_)))
        ));
    }

    #[tokio::test]
    async fn a_close_without_a_code_and_an_end_without_a_close() {
        let (mut socket, mut server, _listener) = connected().await;
        server.send(Message::Close(None)).await.unwrap();
        assert_eq!(closed(&mut socket).await.0, 1005);
        let (mut socket, server, _listener) = connected().await;
        drop(server);
        assert_eq!(closed(&mut socket).await.0, 1006);
        assert_eq!(closed(&mut socket).await.0, 1006, "and stays so");
    }

    #[tokio::test]
    async fn it_closes_once_everything_is_sent() {
        let (socket, mut server, _listener) = connected().await;
        socket.send("bye".into());
        let closed = socket.close().unwrap();
        assert_eq!(
            soon(server.next()).await.unwrap().unwrap(),
            Message::from("bye")
        );
        let close = soon(server.next()).await.unwrap().unwrap();
        assert_eq!(close, closing(1000, ""));
        // AgentRQ may still have sent something.
        drop(server);
        soon(closed).await.unwrap();
    }

    #[tokio::test]
    async fn a_server_that_reads_nothing_is_not_waited_for_long() {
        let (socket, server, _listener) = connected().await;
        for _ in 0..40 {
            socket.send("x".repeat(1_000_000).into());
        }
        soon(socket.close().unwrap()).await.unwrap();
        drop(server);
    }

    #[tokio::test]
    async fn one_that_has_everything_but_says_nothing_is_waited_for_less() {
        let (socket, server, _listener) = connected().await;
        let began = std::time::Instant::now();
        // It goes out together with the close.
        socket.send("bye".into());
        soon(socket.close().unwrap()).await.unwrap();
        assert!(began.elapsed() < Duration::from_secs(4));
        drop(server);
    }

    #[tokio::test]
    async fn one_that_reads_slowly_still_gets_everything() {
        let (socket, mut server, _listener) = connected().await;
        for _ in 0..40 {
            socket.send("x".repeat(1_000_000).into());
        }
        let closed = socket.close().unwrap();
        tokio::time::sleep(Duration::from_millis(2500)).await;
        for _ in 0..40 {
            let message = soon(server.next()).await.unwrap().unwrap();
            assert_eq!(message.len(), 1_000_000);
        }
        let close = soon(server.next()).await.unwrap().unwrap();
        assert_eq!(close, closing(1000, ""));
        drop(server);
        soon(closed).await.unwrap();
    }

    fn through(proxy: &TcpListener) -> Proxies {
        let url = format!("http://me:secret@{}", proxy.local_addr().unwrap());
        Proxies::of(|name| match name {
            "NODE_USE_ENV_PROXY" => Some("1".into()),
            "http_proxy" => Some(url.clone()),
            _ => None,
        })
    }

    #[tokio::test]
    async fn a_proxy_connects_it() {
        let (proxy, _) = listen().await;
        let request = "ws://agentrq.invalid/api".into_client_request().unwrap();
        let proxies = through(&proxy);
        let agentrq = async {
            let (mut stream, _) = proxy.accept().await.unwrap();
            let mut asked = Vec::new();
            while !asked.ends_with(b"\r\n\r\n") {
                asked.push(stream.read_u8().await.unwrap());
            }
            let yes = b"HTTP/1.1 200 Connection established\r\nVia: p\r\n\r\n";
            stream.write_all(yes).await.unwrap();
            let server = tokio_tungstenite::accept_async(stream).await.unwrap();
            (String::from_utf8(asked).unwrap(), server)
        };
        let both = Box::pin(async { tokio::join!(open(request, &proxies), agentrq) });
        let (opened, (asked, _server)) = soon(both).await;
        assert_eq!(opened.unwrap().1, "");
        assert_eq!(
            asked,
            "CONNECT agentrq.invalid:80 HTTP/1.1\r\nHost: agentrq.invalid:80\r\nProxy-Authorization: Basic bWU6c2VjcmV0\r\n\r\n"
        );
    }

    #[tokio::test]
    async fn a_proxy_can_be_reached_over_tls() {
        let (proxy, _) = listen().await;
        let request = "ws://agentrq.invalid/api".into_client_request().unwrap();
        let url = format!("https://{}", proxy.local_addr().unwrap());
        let proxies = Proxies::of(|name| match name {
            "NODE_USE_ENV_PROXY" => Some("1".into()),
            "http_proxy" => Some(url.clone()),
            _ => None,
        });
        let first_byte = async {
            let (mut stream, _) = proxy.accept().await.unwrap();
            stream.read_u8().await.unwrap()
        };
        let both = Box::pin(async { tokio::join!(open(request, &proxies), first_byte) });
        let (opened, first_byte) = soon(both).await;
        assert!(opened.is_err());
        assert_eq!(first_byte, 22, "a TLS handshake starts");
    }

    #[tokio::test]
    async fn a_proxy_that_refuses_is_named() {
        let (proxy, _) = listen().await;
        let request = "ws://agentrq.invalid/api".into_client_request().unwrap();
        let proxies = through(&proxy);
        let refuses = answer(&proxy, "407 Proxy Authentication Required");
        let both = Box::pin(async { tokio::join!(open(request, &proxies), refuses) });
        let error = soon(both).await.0.err().unwrap();
        assert_eq!(
            error,
            "the proxy refused: HTTP/1.1 407 Proxy Authentication Required"
        );
    }

    #[tokio::test]
    async fn sending_to_a_server_that_is_gone_ends_it() {
        let (mut socket, server, _listener) = connected().await;
        drop(server);
        for _ in 0..100 {
            socket.send("x".repeat(100_000).into());
        }
        assert_eq!(closed(&mut socket).await.0, 1006);
    }

    #[tokio::test]
    async fn why_it_did_not_open_is_told() {
        let (listener, url) = listen().await;
        let mut refused = Socket::connect(&url, vec![]).unwrap();
        answer(&listener, "403 Forbidden").await;
        let (code, reason) = closed(&mut refused).await;
        assert!(code == 1006 && reason.contains("403"), "{reason}");
        // No TLS where there should be.
        let mut plain = Socket::connect(&url.replace("ws:", "wss:"), vec![]).unwrap();
        answer(&listener, "400 Bad Request").await;
        assert_ne!(closed(&mut plain).await.1, "");
    }

    #[tokio::test]
    async fn a_server_that_is_not_there_is_told() {
        // A port of its own is no use here: once free, another test may get it,
        // and macOS may answer nothing while it is held without listening.
        let url = "ws://127.0.0.1:1/";
        let mut gone = Socket::connect(url, vec![]).unwrap();
        let (_, reason) = closed(&mut gone).await;
        assert!(reason.to_lowercase().contains("refused"), "{reason}");
    }

    #[tokio::test]
    async fn a_name_without_an_address_is_told() {
        let mut nowhere = Socket::connect("ws://no-such-host.invalid/", vec![]).unwrap();
        assert_ne!(closed(&mut nowhere).await.1, "");
    }

    #[tokio::test]
    async fn what_can_never_work_fails_at_once() {
        assert!(Socket::connect("no url", vec![]).is_err());
        let header = vec![("Authorization", "a\nb".to_owned())];
        let error = Socket::connect("ws://h/", header).err();
        assert_eq!(error.unwrap(), "the Authorization header cannot be sent");
    }

    #[tokio::test]
    async fn one_that_is_not_open_is_just_dropped() {
        let (_listener, url) = listen().await;
        assert!(Socket::connect(&url, vec![]).unwrap().close().is_none());
    }

    #[tokio::test]
    async fn an_address_that_leads_nowhere_does_not_hold_it_up() {
        // Usually ::1 comes first, where nobody listens.
        let (listener, url) = listen().await;
        let url = url.replace("127.0.0.1", "localhost");
        let mut socket = Socket::connect(&url, vec![]).unwrap();
        let _server = accept(&listener).await;
        assert!(matches!(soon(socket.next()).await, Event::Open(_)));
    }
}

#[cfg(unix)]
fn launch(script: &str) -> Launch {
    Launch {
        command: ["sh", "-c", script].map(str::to_owned).to_vec(),
        folder: std::env::temp_dir(),
        ..Launch::default()
    }
}

#[cfg(unix)]
mod process {
    use std::time::Instant;

    use super::*;

    fn shell(script: &str) -> Process {
        Process::start(&launch(script)).unwrap()
    }

    /// Everything that happens until the process has exited.
    async fn all(process: &mut Process) -> Vec<String> {
        let mut events = Vec::new();
        loop {
            let event = soon(process.next(false)).await;
            let over = matches!(event, Event::Exited(..));
            events.push(match event {
                // It comes before or after its last words on stderr.
                Event::Silent => continue,
                Event::Stderr(bytes) => format!("Stderr {:?}", String::from_utf8(bytes).unwrap()),
                event => format!("{event:?}"),
            });
            if over {
                return events;
            }
        }
    }

    #[tokio::test]
    async fn what_it_said_last_comes_before_its_exit() {
        for _ in 0..20 {
            let mut process = shell("echo '{}'; echo why >&2; exit 3");
            let mut events = all(&mut process).await;
            assert_eq!(events.pop().unwrap(), "Exited(Some(3), None)");
            events.sort();
            assert_eq!(events, [r#"Line("{}")"#, r#"Stderr "why\n""#]);
        }
    }

    #[tokio::test]
    async fn a_process_it_left_behind_does_not_hide_its_exit() {
        let mut process = shell("sleep 20 & echo last");
        let started = Instant::now();
        assert_eq!(
            all(&mut process).await,
            [r#"Line("last")"#, "Exited(Some(0), None)"]
        );
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[tokio::test]
    async fn nor_does_one_that_never_stops_writing() {
        let mut process = shell("yes & yes >&2 & echo $! >&2; exit 3");
        let exit = async {
            loop {
                if let Event::Exited(code, _) = process.next(false).await {
                    return code;
                }
            }
        };
        assert_eq!(soon(exit).await, Some(3));
    }

    #[tokio::test]
    async fn it_is_told_lines() {
        let mut process = shell("read a; read b; echo \"$b $a\"");
        process.tell("one".into());
        process.tell("two".into());
        assert_eq!(all(&mut process).await[0], r#"Line("two one")"#);
        process.tell("nobody hears".into());
    }

    #[tokio::test]
    async fn one_that_does_not_listen_is_no_trouble() {
        let mut process = shell("exec <&-; echo deaf; sleep 0.2");
        assert!(matches!(soon(process.next(false)).await, Event::Line(_)));
        for _ in 0..3 {
            process.tell("x".repeat(200_000).into());
        }
        assert_eq!(all(&mut process).await, ["Exited(Some(0), None)"]);
    }

    #[tokio::test]
    async fn a_signal_is_named() {
        let mut process = shell("kill -9 $$");
        assert_eq!(
            all(&mut process).await,
            [r#"Exited(None, Some("SIGKILL"))"#]
        );
        assert_eq!(crate::process::signal_name(64), "SIG64");
    }

    #[tokio::test]
    async fn a_held_one_is_not_read() {
        let mut process = shell("echo held; read x");
        let held = tokio::time::timeout(Duration::from_millis(300), process.next(true));
        assert!(held.await.is_err());
        assert!(matches!(soon(process.next(false)).await, Event::Line(_)));
    }

    #[tokio::test]
    async fn a_line_too_long_is_told_of() {
        let mut process = shell("head -c 17000000 /dev/zero | tr '\\0' x; echo; echo on");
        let events = all(&mut process).await;
        assert_eq!(
            events,
            ["Oversize", r#"Line("on")"#, "Exited(Some(0), None)"]
        );
    }

    #[tokio::test]
    async fn it_is_asked_to_end_and_can_tidy_up() {
        let folder = tempfile::TempDir::new().unwrap();
        let mut launch = launch(
            "trap 'sleep 0.1; echo saving >&2; echo saving; echo bye > tidied; exit' TERM; echo up; while :; do sleep 0.05; done",
        );
        launch.folder = folder.path().to_owned();
        let mut process = Process::start(&launch).unwrap();
        assert!(matches!(soon(process.next(false)).await, Event::Line(_)));
        process.end();
        soon(async {
            while !folder.path().join("tidied").exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
    }
}

fn settings(endpoint: String) -> Settings {
    Settings {
        endpoint,
        introduction: crate::endpoint::Introduction {
            token: "t".into(),
            ..crate::endpoint::Introduction::default()
        },
        cwd: "/".into(),
        servers: Vec::new(),
        program: String::new(),
        bridging: true,
        agent: "agent".into(),
        interactive: || false,
    }
}

#[tokio::test]
async fn a_token_that_cannot_be_sent_ends_it() {
    let (_listener, url) = listen().await;
    let mut settings = settings(url);
    settings.introduction.token = "a\nb".into();
    assert_eq!(
        soon(run(
            settings,
            Launch::default(),
            Renewals::default(),
            Signals::new()
        ))
        .await,
        1
    );
}

#[tokio::test]
async fn an_answer_that_breaks_off_still_counts() {
    let (listener, url) = listen().await;
    let breaks_off = async {
        let (mut stream, _) = soon(listener.accept()).await.unwrap();
        let _request = stream.read(&mut [0; 4096]).await.unwrap();
        let answer = "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 100\r\n\r\nhalf";
        stream.write_all(answer.as_bytes()).await.unwrap();
    };
    let (answer, ()) = tokio::join!(soon(ask(url, "t".into())), breaks_off);
    assert_eq!(answer.unwrap().status, 503);
}

#[tokio::test]
async fn an_agent_that_cannot_start_is_tried_again() {
    let (listener, url) = listen().await;
    let launch = Launch {
        command: vec!["/no/such/agent".into()],
        ..Launch::default()
    };
    let agentrq = async {
        answer(&listener, "426 Upgrade Required").await;
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    tokio::select! {
        code = run(settings(url), launch, Renewals::default(), Signals::new()) => panic!("it gave up with {code}"),
        () = agentrq => {}
    }
}

#[cfg(unix)]
mod whole {
    use futures_util::stream::{SplitSink, SplitStream};

    use super::*;

    /// Lets a new connection in.
    async fn welcome(
        listener: &TcpListener,
    ) -> (SplitSink<Accepted, Message>, SplitStream<Accepted>) {
        let (mut to, from) = accept(listener).await.split();
        let welcome =
            r#"{"agentrqBridge":"welcome","connectionId":"A","resumed":false,"received":0}"#;
        to.send(Message::from(welcome)).await.unwrap();
        (to, from)
    }

    #[tokio::test]
    async fn a_bridge_runs_until_agentrq_refuses_it() {
        let (listener, url) = listen().await;
        let running = run(
            settings(url),
            launch("echo noise >&2; cat"),
            Renewals::default(),
            Signals::new(),
        );
        let agentrq = async {
            answer(&listener, "426 Upgrade Required").await;
            let (mut to, _from) = welcome(&listener).await;
            to.send(closing(1012, "")).await.unwrap();
            // A second later it is back.
            let (mut to, mut from) = welcome(&listener).await;
            to.send(Message::from(r#"{"echo":1}"#)).await.unwrap();
            soon(async {
                while from.next().await.unwrap().unwrap() != Message::from(r#"{"echo":1}"#) {}
            })
            .await;
            to.send(closing(1008, "enough")).await.unwrap();
        };
        assert_eq!(
            soon(Box::pin(async { tokio::join!(running, agentrq).0 })).await,
            1
        );
    }

    #[tokio::test]
    async fn an_agent_faster_than_agentrq_waits_and_loses_nothing() {
        const LINES: usize = 300;
        let (listener, url) = listen().await;
        let script = format!(
            "line=$(head -c 100000 /dev/zero | tr '\\0' x); i=0; while [ $i -lt {LINES} ]; do echo \"$i $line\"; i=$((i+1)); done; cat"
        );
        let running = run(
            settings(url),
            launch(&script),
            Renewals::default(),
            Signals::new(),
        );
        let agentrq = async {
            answer(&listener, "426 Upgrade Required").await;
            let (mut to, mut from) = welcome(&listener).await;
            tokio::time::sleep(Duration::from_millis(500)).await;
            let mut next = 0;
            while next < LINES {
                let message = soon(from.next()).await.unwrap().unwrap();
                let text = message.to_text().unwrap();
                if !text.starts_with('{') {
                    assert!(text.starts_with(&format!("{next} x")), "{}", &text[..20]);
                    next += 1;
                }
            }
            to.send(closing(1008, "")).await.unwrap();
        };
        assert_eq!(
            soon(Box::pin(async { tokio::join!(running, agentrq).0 })).await,
            1
        );
    }

    #[tokio::test]
    async fn what_the_agent_says_of_a_sign_in_is_shown_and_its_exit_reported() {
        let (listener, url) = listen().await;
        let running = run(
            settings(url),
            launch("read x; echo 'open this' >&2; exit 3"),
            Renewals::default(),
            Signals::new(),
        );
        let agentrq = async {
            answer(&listener, "426 Upgrade Required").await;
            let (mut to, mut from) = welcome(&listener).await;
            let sign_in = r#"{"id":1,"method":"authenticate","params":{"methodId":"web"}}"#;
            to.send(Message::from(sign_in)).await.unwrap();
            let mut said = Vec::new();
            while let Some(Ok(Message::Text(text))) = from.next().await {
                said.push(text.to_string());
            }
            said
        };
        let said = tokio::select! {
            code = Box::pin(running) => panic!("it gave up with {code}"),
            said = soon(agentrq) => said,
        };
        assert!(
            said.iter()
                .any(|line| line.contains(r#""lines":["open this"]"#)),
            "{said:?}"
        );
        assert!(said.last().unwrap().contains(r#""code":3"#), "{said:?}");
    }
}
