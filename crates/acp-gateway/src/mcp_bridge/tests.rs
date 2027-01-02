use super::*;

fn remote(variables: &[(&str, &str)]) -> Result<Remote, String> {
    Remote::of(|name| {
        let found = variables.iter().find(|(known, _)| *known == name);
        found.map(|(_, value)| (*value).to_owned())
    })
}

#[test]
fn the_server_is_read_from_the_environment() {
    let url = ("ACP_GATEWAY_BRIDGE_URL", "https://me:pw@h/mcp?token=s#x");
    let all = [
        url,
        ("ACP_GATEWAY_BRIDGE_TRANSPORT", "sse"),
        ("ACP_GATEWAY_BRIDGE_TOKENS", "/logins"),
        ("ACP_GATEWAY_BRIDGE_TOKEN_KEY", "k"),
    ];
    let read = remote(&all).unwrap();
    assert_eq!(read.transport, Transport::Sse);
    assert_eq!(read.shown(), "https://h");
    assert_eq!(read.login.unwrap().key, "k");
    let read = remote(&[url, all[2], ("ACP_GATEWAY_BRIDGE_HEADERS", "")]).unwrap();
    assert_eq!(read.transport, Transport::Http);
    assert_eq!(read.login.unwrap().key, url.1);
    assert!(read.headers.is_empty());
    let odd = remote(&[("ACP_GATEWAY_BRIDGE_URL", "odd")]).unwrap();
    assert_eq!(odd.shown(), "the server");
    for headers in ["{", "[]", r#"{"a b":"c"}"#] {
        let why = remote(&[url, ("ACP_GATEWAY_BRIDGE_HEADERS", headers)]).unwrap_err();
        assert!(
            why.starts_with("ACP_GATEWAY_BRIDGE_HEADERS is not"),
            "{why}"
        );
    }
}

#[test]
fn messages_stay_as_they_were_written() {
    let id = |id: &str| Some(id.to_owned());
    let big = r#"{"id":1,"result":12345678901234567890123}"#;
    assert_eq!(messages(&format!(" {big}\n")), [(big.to_owned(), id("1"))]);
    let both = "[{\"id\":\"a\",\r\n\"result\":1},{\"id\":2,\"method\":\"ask\"}]";
    assert_eq!(
        messages(both),
        [
            ("{\"id\":\"a\",  \"result\":1}".to_owned(), id("\"a\"")),
            (r#"{"id":2,"method":"ask"}"#.to_owned(), None),
        ]
    );
    for nothing in ["", "  ", "no json", "[]"] {
        assert_eq!(messages(nothing).len(), 0);
    }
}

#[test]
fn what_the_agent_asks_has_an_id_and_a_method() {
    let read = |line: &str| Said::read(line.into());
    assert!(read("{").is_none());
    let asks = |line: &str| read(line).unwrap().asks;
    assert_eq!(asks(r#"{"id":7,"method":"m"}"#), ["7"]);
    let batch = r#"[{"id":7,"method":"m"},{"id":8},{"method":"m"},{"id":"a","method":"m"},1]"#;
    assert_eq!(asks(batch), ["7", "\"a\""]);
    for line in [
        "[1]",
        "5",
        "null",
        r#"{"id":7}"#,
        r#"{"method":"m"}"#,
        r#"{"id":null,"method":"m"}"#,
    ] {
        assert_eq!(asks(line), [""; 0], "{line}");
    }
    let cancels = |line: &str| read(line).unwrap().cancels;
    let line = r#"{"method":"notifications/cancelled","params":{"requestId":"a"}}"#;
    assert_eq!(cancels(line).as_deref(), Some("\"a\""));
    assert_eq!(
        cancels(r#"{"method":"m","params":{"requestId":"a"}}"#),
        None
    );
}

#[tokio::test]
async fn the_bridge_ends_when_nobody_reads_it() {
    let (ours, theirs) = tokio::io::duplex(64);
    drop(ours);
    let (_open, input) = tokio::io::duplex(64);
    let (mut stdin, read) = tokio::io::duplex(1024);
    let remote = remote(&[("ACP_GATEWAY_BRIDGE_URL", "http://127.0.0.1:1/")]).unwrap();
    let line = b"{\"id\":1,\"method\":\"ping\"}\n";
    stdin.write_all(line).await.unwrap();
    drop(input);
    let running = run(remote, patient_client().unwrap(), read, theirs);
    let ended = tokio::time::timeout(Duration::from_secs(5), running).await;
    assert!(ended.is_ok(), "stdin is still open");
}

#[test]
fn the_token_that_is_newer_is_sent() {
    let folder = tempfile::TempDir::new().unwrap();
    let file = folder.path().join("logins.json");
    let sent = |given: &str| {
        let variables = [
            ("ACP_GATEWAY_BRIDGE_URL", "https://h"),
            ("ACP_GATEWAY_BRIDGE_TOKENS", file.to_str().unwrap()),
            ("ACP_GATEWAY_BRIDGE_HEADERS", given),
        ];
        let headers = remote(&variables).unwrap().headers();
        let token = headers.get(AUTHORIZATION);
        token.map(|token| token.to_str().unwrap().to_owned())
    };
    let given = r#"{"Authorization":"Bearer given"}"#;
    // The agent may keep the bridge from the file.
    assert_eq!(sent(given).as_deref(), Some("Bearer given"));
    let saved = |at: u64| json!({ "https://h": { "accessToken": "saved", "expiresAt": at } });
    for (text, token) in [
        ("{".into(), Some("Bearer given")),
        ("{}".into(), None),
        (saved(1).to_string(), Some("Bearer given")),
        (saved(now() + 60_000).to_string(), Some("Bearer saved")),
    ] {
        std::fs::write(&file, &text).unwrap();
        assert_eq!(sent(given).as_deref(), token, "{text}");
    }
    std::fs::write(&file, saved(1).to_string()).unwrap();
    assert_eq!(sent("{}").as_deref(), Some("Bearer saved"));
}

#[tokio::test]
async fn an_answer_is_not_asked_for_without_end() {
    let (out, _lines) = mpsc::unbounded_channel();
    let remote = remote(&[("ACP_GATEWAY_BRIDGE_URL", "http://127.0.0.1:1/")]).unwrap();
    let relay = Relay {
        nothing_new: Duration::ZERO,
        answer: Duration::ZERO,
        ..Relay::new(remote, patient_client().unwrap(), out)
    };
    let mut events = crate::sse::Events::default();
    events.push(b"id: 1\nretry: 1\n\n", |_| ());
    let mut asks = vec!["1".to_owned()];
    let (answered, _answer) = oneshot::channel();
    held(&relay.waiting).insert("1".into(), answered);
    let asking = relay.take_rest(&mut asks, events, Ok(()), |_, _| true);
    // It may ask once, as that takes no time at all.
    let why = asking.await;
    assert_eq!(asks, ["1"]);
    assert!(why.is_ok() || why.is_err_and(|why| why.contains("refused")));
    // Nor is it waited for when the server stays away.
    let (answered, answer) = oneshot::channel();
    held(&relay.waiting).insert("1".into(), answered);
    held(&relay.later).insert("1".into(), Instant::now());
    let relay = Arc::new(relay);
    relay.listen();
    let waited = tokio::time::timeout(Duration::from_secs(5), answer).await;
    assert!(waited.unwrap().is_err());
    relay.part().await;
}

#[tokio::test]
async fn an_answer_that_never_comes_is_given_up_on_in_time() {
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", server.local_addr().unwrap());
    // It has an open stream for whoever asks, and nothing in it.
    let serving = tokio::spawn(async move {
        loop {
            let (mut stream, _) = server.accept().await.unwrap();
            let mut asked = [0; 4096];
            let _length = stream.read(&mut asked).await.unwrap();
            let answer = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            stream.write_all(answer.as_bytes()).await.unwrap();
        }
    });
    let (out, _lines) = mpsc::unbounded_channel();
    let remote = remote(&[("ACP_GATEWAY_BRIDGE_URL", &url)]).unwrap();
    let relay = Relay {
        answer: Duration::from_millis(250),
        ..Relay::new(remote, patient_client().unwrap(), out)
    };
    let mut events = crate::sse::Events::default();
    events.push(b"id: 1\nretry: 1\n\n", |_| ());
    let mut asks = vec!["1".to_owned()];
    let (answered, _answer) = oneshot::channel();
    held(&relay.waiting).insert("1".into(), answered);
    let asking = relay.take_rest(&mut asks, events, Ok(()), |_, _| true);
    let over = tokio::time::timeout(Duration::from_secs(5), asking).await;
    assert_eq!(over.unwrap(), Ok(()));
    serving.abort();
}

#[tokio::test]
async fn the_last_answers_are_waited_for_so_long_and_no_longer() {
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", server.local_addr().unwrap());
    let remote = remote(&[("ACP_GATEWAY_BRIDGE_URL", &url)]).unwrap();
    let (mut stdin, read) = tokio::io::duplex(1024);
    let (_ours, theirs) = tokio::io::duplex(1024);
    let running = tokio::spawn(run(remote, patient_client().unwrap(), read, theirs));
    let line = b"{\"id\":1,\"method\":\"ping\"}\n";
    stdin.write_all(line).await.unwrap();
    let (mut socket, _) = server.accept().await.unwrap();
    let _asked = socket.read_u8().await.unwrap();
    // From here on the clock goes to the next time that someone waits for.
    tokio::time::pause();
    drop(stdin);
    let begun = Instant::now();
    let ended = tokio::time::timeout(LAST_ANSWERS * 2, running).await;
    ended.unwrap().unwrap();
    assert!(begun.elapsed() >= LAST_ANSWERS, "{:?}", begun.elapsed());
}

#[test]
fn ids_are_the_same_however_they_are_written() {
    for (written, id) in [
        ("1", "1"),
        ("1.0", "1"),
        ("1e2", "100"),
        ("-3", "-3"),
        ("1.5", "1.5"),
        ("12345678901234567890", "12345678901234567890"),
        (r#""a\/b""#, r#""a/b""#),
        (r#""\u0061""#, r#""a""#),
        ("null", "null"),
        ("{", "{"),
    ] {
        assert_eq!(plain(written), id);
    }
}

#[test]
fn messages_go_where_the_server_has_them_sent() {
    let own = "https://h:5/sse?a=b#c";
    for (configured, served, named, at, trusted) in [
        (own, own, "/m?s=1", "https://h:5/m?s=1", true),
        (own, own, "m", "https://h:5/m", true),
        (own, own, "http://h/m", "https://h:5/m", true),
        (own, own, "http://www.h/m", "https://www.h:5/m", true),
        (own, own, "https://h:8/m", "https://h:8/m", true),
        (own, own, "//other/m", "https://other/m", true),
        (own, own, "http://other/m", "http://other/m", false),
        (
            "http://h/sse",
            "http://h/sse",
            "http://other/m",
            "http://other/m",
            true,
        ),
        // It may have led to where it is now.
        ("http://h/sse", "https://h/sse", "/m", "https://h/m", true),
        (
            "http://h:8/sse",
            "https://h/sse",
            "http://h:8/m",
            "https://h/m",
            true,
        ),
        (
            "https://h/sse",
            "https://www.h/sse",
            "/m",
            "https://www.h/m",
            true,
        ),
        ("https://h/sse", "http://h/sse", "/m", "https://h/m", true),
        ("https://h/sse", "https://h/sse/", "m", "https://h/m", true),
        (
            "https://h/sse",
            "https://eu.h/sse",
            "/m",
            "https://h/m",
            true,
        ),
        (
            "https://h/sse",
            "https://other/sse",
            "https://other/m",
            "https://other/m",
            true,
        ),
        // A server on this machine has many names.
        (
            "http://localhost:8/",
            "http://localhost:8/",
            "http://0.0.0.0:8/m",
            "http://0.0.0.0:8/m",
            true,
        ),
        (
            "https://localhost:8/",
            "https://localhost:8/",
            "http://127.0.0.1:9/",
            "http://127.0.0.1:9/",
            true,
        ),
        (
            "http://[::1]:8/",
            "http://[::1]:8/",
            "http://127.0.1.1:9/",
            "http://127.0.1.1:9/",
            true,
        ),
    ] {
        let remote = remote(&[("ACP_GATEWAY_BRIDGE_URL", configured)]).unwrap();
        let served = if served.is_empty() {
            configured
        } else {
            served
        };
        let (to, may) = remote
            .endpoint(&Url::parse(served).unwrap(), named)
            .unwrap();
        assert_eq!(
            (to.as_str(), may),
            (at, trusted),
            "{configured} {served} {named}"
        );
    }
    let remote = remote(&[("ACP_GATEWAY_BRIDGE_URL", own)]).unwrap();
    assert!(
        remote
            .endpoint(&Url::parse(own).unwrap(), "https://")
            .is_none()
    );
}

#[tokio::test]
async fn messages_go_to_another_host_without_what_signs_in() {
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let remote = remote(&[
        ("ACP_GATEWAY_BRIDGE_URL", "https://h.invalid/sse"),
        ("ACP_GATEWAY_BRIDGE_TRANSPORT", "sse"),
        ("ACP_GATEWAY_BRIDGE_HEADERS", r#"{"X-Key":"secret"}"#),
    ]);
    let (out, _written) = mpsc::unbounded_channel();
    let relay = Relay::new(remote.unwrap(), patient_client().unwrap(), out);
    let data = format!("http://{}/m", server.local_addr().unwrap());
    let kind = "endpoint".into();
    let led_to = Url::parse("https://h.invalid/sse").unwrap();
    relay.take_event(&led_to, &crate::sse::Event { kind, data });
    let said = Said::read(r#"{"jsonrpc":"2.0","method":"hello"}"#.into()).unwrap();
    let asked = async {
        let (mut stream, _) = server.accept().await.unwrap();
        let mut asked = String::new();
        while !asked.ends_with('}') {
            let mut some = [0; 1024];
            let read = stream.read(&mut some).await.unwrap();
            assert!(read > 0, "{asked}");
            asked.push_str(std::str::from_utf8(&some[..read]).unwrap());
        }
        let answer = "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n\r\n";
        stream.write_all(answer.as_bytes()).await.unwrap();
        asked.to_lowercase()
    };
    let (on, _go_on) = oneshot::channel();
    let mut answers = Vec::new();
    let (done, asked) = tokio::join!(relay.relay_to_stream(&said, &mut answers, on), asked);
    assert!(done.is_ok());
    assert!(
        asked.starts_with("post /m ") && asked.contains("hello"),
        "{asked}"
    );
    assert!(asked.contains("content-type: application/json"), "{asked}");
    assert!(!asked.contains("secret"), "{asked}");
}

/// What the gateway says goes to the real stderr, so this is another process.
#[test]
fn whoever_configured_it_hears_what_stays_behind() {
    let another = "mcp_bridge::tests::messages_go_to_another_host_without_what_signs_in";
    let ran = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", another])
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&ran.stderr);
    assert!(ran.status.success(), "{said}");
    assert!(
        said.contains("they go there without what signs in"),
        "{said}"
    );
}
