use super::*;

use std::path::Path;

use tokio::io::{AsyncBufReadExt as _, BufReader};

/// Answers each request by its path, and returns where.
async fn serve(answer: impl Fn(&str) -> (&'static str, String) + Send + 'static) -> String {
    serve_by_body(move |path, _| answer(path)).await
}

/// The same, by what is sent too.
async fn serve_by_body(
    answer: impl Fn(&str, &str) -> (&'static str, String) + Send + 'static,
) -> String {
    serve_at("127.0.0.1".parse().unwrap(), answer).await
}

async fn serve_at(
    ip: std::net::IpAddr,
    answer: impl Fn(&str, &str) -> (&'static str, String) + Send + 'static,
) -> String {
    let listener = TcpListener::bind((ip, 0)).await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut head = BufReader::new(&mut socket).lines();
            let first = head.next_line().await.unwrap().unwrap();
            let mut length = 0;
            while let Some(line) = head.next_line().await.unwrap() {
                if let Some(value) = line.to_lowercase().strip_prefix("content-length: ") {
                    length = value.parse().unwrap();
                }
                if line.is_empty() {
                    break;
                }
            }
            let mut read = vec![0; length];
            head.into_inner().read_exact(&mut read).await.unwrap();
            let sent = String::from_utf8(read).unwrap();
            let (status, body) = answer(first.split(' ').nth(1).unwrap(), &sent);
            let answer = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(answer.as_bytes()).await.unwrap();
        }
    });
    url
}

/// The same answer everywhere.
async fn always(status: &'static str, body: &str) -> String {
    let body = body.to_owned();
    serve(move |_| (status, body.clone())).await
}

fn login(endpoint: &str) -> Login {
    Login {
        client_id: "me".into(),
        token_endpoint: endpoint.into(),
        access_token: "old".into(),
        refresh_token: Some("r".into()),
        expires_at: Some(0),
        ..Login::default()
    }
}

fn web(url: &str) -> McpServer {
    McpServer {
        name: "web".into(),
        url: Some(url.into()),
        ..McpServer::default()
    }
}

fn kept(file: &Path, url: &str) -> Place {
    Place {
        file: file.join("logins.json"),
        key: url.into(),
    }
}

#[tokio::test]
async fn nobody_signs_in_in_time() {
    let folder = tempfile::TempDir::new().unwrap();
    // Nothing but the challenge and a way to register.
    let url = serve(|path| match path {
        "/mcp" => ("401 No", String::new()),
        "/register" => ("200 OK", json!({ "client_id": "me" }).to_string()),
        _ => ("404 No", String::new()),
    });
    let server = web(&format!("{}/mcp#part", url.await));
    let time = Duration::from_millis(20);
    let done = sign_in_within(&server, &kept(folder.path(), "x"), false, time).await;
    let why = done.unwrap_err();
    assert!(why.starts_with("No sign-in arrived within "), "{why}");
}

#[tokio::test]
async fn whether_a_login_can_be_renewed_later_is_told_apart() {
    for (status, body, later) in [
        ("503 Away", "", true),
        ("429 Slowly", "", true),
        ("408 Late", "", true),
        ("401 No", r#"{"error":"invalid_client"}"#, false),
        ("200 OK", r#"{"error":"invalid_grant"}"#, false),
        // From a Wi-Fi that wants a sign-in first, and from a proxy.
        ("200 OK", "<html>", true),
        ("403 No", "<html>", true),
    ] {
        let url = always(status, body).await;
        let failed = exchange(&login(&url)).await.unwrap_err();
        assert_eq!(matches!(failed, NoToken::NotNow(_)), later, "{failed:?}");
    }
    let gone = exchange(&login("http://127.0.0.1:1/")).await.unwrap_err();
    assert!(matches!(gone, NoToken::NotNow(_)), "{gone:?}");
    let wrong = exchange(&login("no url")).await.unwrap_err();
    assert!(matches!(wrong, NoToken::Refused(_)), "{wrong:?}");
}

#[tokio::test]
async fn a_login_is_renewed_for_all() {
    let folder = tempfile::TempDir::new().unwrap();
    let new = json!({ "access_token": "new", "expires_in": 5 }).to_string();
    let url = always("200 OK", &new).await;
    let place = kept(folder.path(), "x");
    // Signed out.
    assert_eq!(refresh(&place, &login(&url), &mut None).await, Ok(None));
    place.save(&login(&url)).await.unwrap();
    let new = refresh(&place, &login(&url), &mut None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (&*new.access_token, new.refresh_token.as_deref()),
        ("new", Some("r"))
    );
    assert_eq!(place.login(), Some(new.clone()));
    // Another gateway did it meanwhile.
    let fresh = Login {
        expires_at: Some(u64::MAX),
        ..new
    };
    place.save(&fresh).await.unwrap();
    assert_eq!(
        refresh(&place, &login(&url), &mut None).await,
        Ok(Some(fresh))
    );
}

#[tokio::test]
async fn a_server_is_sent_a_token_that_runs_out_soon() {
    let folder = tempfile::TempDir::new().unwrap();
    let new = json!({ "access_token": "new", "expires_in": 5 }).to_string();
    let url = always("200 OK", &new).await;
    let place = kept(folder.path(), "https://m");
    place.save(&login(&url)).await.unwrap();
    let mut local = web("https://m");
    local.transport = Transport::Stdio;
    let mut own = web("https://m");
    own.headers = vec![("authorization".into(), "mine".into())];
    let mut workspace = web("https://m");
    workspace.name = "workspace".into();
    let mut servers = [
        web("https://m"),
        local.clone(),
        own.clone(),
        workspace.clone(),
    ];
    let renewals = authorize_from(&mut servers, "workspace", &place.file).await;
    let token = ("Authorization".to_owned(), "Bearer new".to_owned());
    assert_eq!(servers[0].headers, [token]);
    assert_eq!(servers[0].login, Some(place));
    assert_eq!(servers[1..], [local, own, workspace]);
    assert!(format!("{renewals:?}").contains("len: 1"), "{renewals:?}");
}

#[tokio::test]
async fn a_server_that_cannot_be_asked_is_no_reason_to_stop() {
    let client = Err("no certificates".to_owned());
    let place = kept(Path::new("/none"), "x");
    ask_for_login(&web("x"), &place, client.as_ref()).await;
    let client = crate::http::client();
    ask_for_login(&web("no url"), &place, client.as_ref()).await;
    // Nor is one that wants a login, or none.
    let url = always("401 No", "").await;
    let mut server = web(&url);
    server.transport = Transport::Sse;
    ask_for_login(&server, &place, client.as_ref()).await;
    let asked = wants_login(&server, client.as_ref().unwrap()).await;
    assert_eq!(asked, Ok(Some(String::new())));
    let open = web(&always("405 No", "").await);
    ask_for_login(&open, &place, client.as_ref()).await;
    let asked = wants_login(&open, client.as_ref().unwrap()).await;
    assert_eq!(asked, Ok(None));
}

#[tokio::test]
async fn a_server_that_says_nothing_is_not_waited_for() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = web(&format!("http://{}/", listener.local_addr().unwrap()));
    let asking = tokio::spawn(async move {
        let client = crate::http::client().unwrap();
        wants_login(&server, &client).await
    });
    let (mut socket, _) = listener.accept().await.unwrap();
    let _asked = socket.read_u8().await.unwrap();
    // From here on the clock goes to the next time that someone waits for.
    tokio::time::pause();
    let answer = tokio::time::timeout(ASKING * 2, asking).await;
    assert!(answer.unwrap().unwrap().is_err());
}

#[test]
fn a_header_that_cannot_be_sent_is_named_without_its_value() {
    let pair = |name: &str, value: &str| vec![(name.to_owned(), value.to_owned())];
    assert_eq!(
        headers(&pair("a b", "x")),
        Err("\"a b\" cannot be the name of a header".into())
    );
    let why = headers(&pair("a", "sec\nret")).unwrap_err();
    assert!(why.contains("the header a ") && !why.contains("ret"));
    let twice = [pair("A", "1"), pair("a", "2")].concat();
    assert_eq!(headers(&twice).unwrap()["a"], "2");
}

/// A keeper of this login, and what it sends.
fn keeper(place: &Place, login: Login) -> (Keeper, mpsc::UnboundedReceiver<Renewed>) {
    let (new, renewed) = mpsc::unbounded_channel();
    let given = login.access_token.clone();
    let keeper = Keeper {
        server: 3,
        name: "web".into(),
        place: place.clone(),
        login,
        unsaved: None,
        again: None,
        gone: false,
        refused: None,
        given: Some(given),
        new,
    };
    (keeper, renewed)
}

#[tokio::test]
async fn a_login_is_kept_through_an_outage_and_by_others() {
    let folder = tempfile::TempDir::new().unwrap();
    let place = kept(folder.path(), "x");
    let away = std::sync::atomic::AtomicBool::new(true);
    let url = serve(move |_| {
        if away.swap(false, std::sync::atomic::Ordering::Relaxed) {
            return ("503 Away", String::new());
        }
        (
            "200 OK",
            json!({ "access_token": "new", "expires_in": 3600 }).to_string(),
        )
    });
    let old = login(&url.await);
    place.save(&old).await.unwrap();
    let (kept_up, mut renewed) = keeper(&place, old.clone());
    let running = tokio::spawn(kept_up.keep(Some(Duration::ZERO)));
    let new = |token: &str| Renewed {
        server: 3,
        token: Some(token.into()),
    };
    assert_eq!(renewed.recv().await, Some(new("new")));
    running.abort();
    // Another gateway, or a new sign-in, was faster.
    let theirs = Login {
        access_token: "theirs".into(),
        expires_at: Some(u64::MAX),
        ..old.clone()
    };
    place.save(&theirs).await.unwrap();
    let (kept_up, mut renewed) = keeper(&place, old);
    let running = tokio::spawn(kept_up.keep(Some(Duration::ZERO)));
    assert_eq!(renewed.recv().await, Some(new("theirs")));
    running.abort();
}

#[tokio::test]
async fn a_login_that_is_over_waits_for_the_next() {
    let folder = tempfile::TempDir::new().unwrap();
    let place = kept(folder.path(), "x");
    let refused = login(&always("400 No", r#"{"error":"invalid_grant"}"#).await);
    let without = Login {
        refresh_token: None,
        ..refused.clone()
    };
    for login in [refused.clone(), without] {
        place.save(&login).await.unwrap();
        let (mut kept_up, mut renewed) = keeper(&place, login.clone());
        assert_eq!((kept_up.renew().await, kept_up.token()), (LOOK, None));
        kept_up.given = None;
        // It is not asked for again.
        kept_up.login.token_endpoint = "https://none".into();
        let running = tokio::spawn(kept_up.keep(Some(Duration::ZERO)));
        let told = tokio::time::timeout(Duration::from_millis(50), renewed.recv()).await;
        assert!(told.is_err(), "{told:?}");
        running.abort();
        // Someone signs in again.
        let (mut kept_up, mut renewed) = keeper(&place, login.clone());
        kept_up.over();
        kept_up.given = None;
        let next = Login {
            access_token: "next".into(),
            expires_at: None,
            ..login
        };
        place.save(&next).await.unwrap();
        let running = tokio::spawn(kept_up.keep(Some(Duration::ZERO)));
        let token = renewed.recv().await.unwrap().token;
        assert_eq!(token.as_deref(), Some("next"));
        running.abort();
    }
    // Someone signed out, and the token ran out after that.
    place.forget(None).await.unwrap();
    let (mut kept_up, _renewed) = keeper(&place, refused);
    assert_eq!((kept_up.renew().await, kept_up.token()), (LOOK, None));
}

#[tokio::test]
async fn a_login_changed_meanwhile_stays_as_it_is() {
    let folder = tempfile::TempDir::new().unwrap();
    let place = kept(folder.path(), "x");
    let file = place.file.clone();
    let url = serve(move |_| {
        let other = json!({ "x": { "accessToken": "other" } });
        std::fs::write(&file, other.to_string()).unwrap();
        ("200 OK", json!({ "access_token": "new" }).to_string())
    });
    let old = login(&url.await);
    place.save(&old).await.unwrap();
    let login = refresh(&place, &old, &mut None).await.unwrap().unwrap();
    assert_eq!(login.access_token, "other");
    assert_eq!(place.login(), Some(login));
}

#[tokio::test]
async fn a_login_that_cannot_be_saved_is_not_lost() {
    let folder = tempfile::TempDir::new().unwrap();
    let place = kept(folder.path(), "x");
    let asked = std::sync::atomic::AtomicUsize::new(0);
    let (used, mut sent) = mpsc::unbounded_channel();
    let url = serve_by_body(move |_, body| {
        used.send(body.to_owned()).unwrap();
        let count = asked.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let new = json!({ "access_token": format!("new{count}"), "refresh_token": format!("r{count}"), "expires_in": 3600 });
        ("200 OK", new.to_string())
    });
    let old = login(&url.await);
    place.save(&old).await.unwrap();
    // What the first refresh got is only here: the next goes on from that.
    let here = Login {
        access_token: "here".into(),
        refresh_token: Some("unused".into()),
        ..old.clone()
    };
    let mut unsaved = Some(old.clone());
    let new = refresh(&place, &here, &mut unsaved).await.unwrap().unwrap();
    assert_eq!((&*new.access_token, unsaved), ("new0", None));
    // The one in the file is used up, and may end the login if it comes again.
    let sent = sent.recv().await.unwrap();
    assert!(sent.contains("refresh_token=unused"), "{sent}");
    assert_eq!(place.login(), Some(new.clone()));
    // It is saved as soon as that works.
    place.save(&old).await.unwrap();
    let (mut kept_up, _renewed) = keeper(&place, new.clone());
    kept_up.unsaved = Some(old);
    let running = tokio::spawn(kept_up.keep(Some(Duration::ZERO)));
    while place.login().as_ref() != Some(&new) {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    running.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn a_login_is_kept_here_while_its_folder_cannot_be_written_to() {
    use std::os::unix::fs::PermissionsExt as _;
    let folder = tempfile::TempDir::new().unwrap();
    let place = kept(&folder.path().join("logins"), "x");
    let at = place.file.parent().unwrap().to_owned();
    let allow = move |mode| {
        std::fs::set_permissions(&at, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    let forbid = allow.clone();
    let url = serve(move |_| {
        forbid(0o500);
        let new = json!({ "access_token": "new", "expires_in": 3600 });
        ("200 OK", new.to_string())
    });
    let old = login(&url.await);
    place.save(&old).await.unwrap();
    let mut unsaved = None;
    let new = refresh(&place, &old, &mut unsaved).await.unwrap().unwrap();
    allow(0o700);
    assert_eq!(new.access_token, "new");
    assert_eq!((unsaved, place.login()), (Some(old.clone()), Some(old)));
}

#[tokio::test]
async fn who_signs_out_is_out_until_the_next_sign_in() {
    let folder = tempfile::TempDir::new().unwrap();
    let place = kept(folder.path(), "x");
    let lasting = Login {
        expires_at: None,
        ..login("https://none")
    };
    place.save(&lasting).await.unwrap();
    // Someone is editing the file: that is no sign-out.
    std::fs::write(&place.file, "{").unwrap();
    assert_eq!(place.login(), None);
    assert!(place.replace(&lasting, &lasting).await.is_err());
    let later = refresh(&place, &lasting, &mut None).await;
    assert!(matches!(later, Err(NoToken::NotNow(_))), "{later:?}");
    for (text, token) in [("{", None), ("{}", Some(None))] {
        std::fs::write(&place.file, text).unwrap();
        let (kept_up, mut renewed) = keeper(&place, lasting.clone());
        let running = tokio::spawn(kept_up.keep(Some(Duration::ZERO)));
        let told = tokio::time::timeout(Duration::from_millis(100), renewed.recv()).await;
        let told = told.ok().flatten().map(|renewed| renewed.token);
        assert_eq!(told, token);
        running.abort();
    }
    place.save(&lasting).await.unwrap();
    let (mut kept_up, mut renewed) = keeper(&place, lasting);
    (kept_up.gone, kept_up.given) = (true, None);
    let running = tokio::spawn(kept_up.keep(Some(Duration::ZERO)));
    assert_eq!(renewed.recv().await.unwrap().token.as_deref(), Some("old"));
    running.abort();
}

#[tokio::test]
async fn the_browser_may_ask_for_more_at_the_same_time() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = listener.local_addr().unwrap();
    let redirect = Url::parse(&format!("http://{at}{CALLBACK}")).unwrap();
    // All of them are there before the gateway looks.
    let mut open = Vec::new();
    for path in ["/favicon.ico", "/callback?code=c&state=s", "/favicon.ico"] {
        let mut socket = TcpStream::connect(at).await.unwrap();
        let request = format!("GET {path} HTTP/1.1\r\n\r\n");
        socket.write_all(request.as_bytes()).await.unwrap();
        open.push(socket);
    }
    let answer = tokio::time::timeout(Duration::from_secs(5), browser(&listener, &redirect));
    assert_eq!(part(&answer.await.unwrap(), "code").as_deref(), Some("c"));
}

#[tokio::test]
async fn a_sign_in_the_sdk_does_not_go_to_is_explained() {
    let folder = tempfile::TempDir::new().unwrap();
    let at = Arc::new(std::sync::OnceLock::new());
    let known = Arc::clone(&at);
    let url = serve(move |path| match path {
        "/mcp" => ("401 No", String::new()),
        "/.well-known/oauth-protected-resource/mcp" => {
            let at: &String = known.get().unwrap();
            let elsewhere = ["http://10.0.0.1"];
            let said = json!({ "resource": at, "authorization_servers": elsewhere });
            ("200 OK", said.to_string())
        }
        _ => ("404 No", String::new()),
    });
    let server = web(&format!("{}/mcp", url.await));
    at.set(server.url.clone().unwrap()).unwrap();
    let time = Duration::from_secs(5);
    let done = sign_in_within(&server, &kept(folder.path(), "x"), false, time).await;
    let why = done.unwrap_err();
    let expected = "Could not find out how to sign in to \"web\": ";
    assert!(
        why.starts_with(expected) && why.contains("10.0.0.1"),
        "{why}"
    );
}

/// The address of this machine in its network, if that is a private one.
fn private_address() -> Option<std::net::IpAddr> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    // Nothing is sent: it only chooses the way there.
    socket.connect("192.0.2.1:9").ok()?;
    let ip = socket.local_addr().ok()?.ip();
    matches!(ip, std::net::IpAddr::V4(ip) if ip.is_private()).then_some(ip)
}

#[tokio::test]
async fn a_server_in_the_local_network_signs_in_at_its_neighbour() {
    let Some(ip) = private_address() else {
        return;
    };
    let name = Arc::new(std::sync::OnceLock::new());
    let named = Arc::clone(&name);
    let authorization = serve_at(ip, move |path, _| match path {
        "/.well-known/oauth-authorization-server/a" => {
            let said = json!({
                "issuer": named.get().unwrap(),
                "authorization_endpoint": "http://h/authorize",
                "token_endpoint": "http://h/token",
                "response_types_supported": ["code"],
            });
            ("200 OK", said.to_string())
        }
        _ => ("404 No", String::new()),
    });
    let authorization = format!("{}/a/", authorization.await);
    name.set(authorization.clone()).unwrap();
    // The first says nothing of itself, which is no reason to guess.
    let silent = serve_at(ip, |_, _| ("404 No", String::new())).await;
    let at = Arc::new(std::sync::OnceLock::new());
    let known = Arc::clone(&at);
    let url = serve_at(ip, move |path, _| match path {
        "/mcp" => ("401 No", String::new()),
        "/.well-known/oauth-protected-resource/mcp" => {
            let at: &String = known.get().unwrap();
            let said = json!({ "resource": at, "authorization_servers": [silent, authorization] });
            ("200 OK", said.to_string())
        }
        _ => ("404 No", String::new()),
    });
    let server = web(&format!("{}/mcp", url.await));
    at.set(server.url.clone().unwrap()).unwrap();
    let folder = tempfile::TempDir::new().unwrap();
    let time = Duration::from_secs(5);
    let done = sign_in_within(&server, &kept(folder.path(), "x"), false, time).await;
    // It was found and asked: what it lacks is what stops the sign-in.
    let why = done.unwrap_err();
    assert!(why.contains("no registration_endpoint"), "{why}");
}

#[test]
fn only_a_server_in_the_local_network_has_neighbours() {
    let named = |servers: &[&str]| AuthError::AuthorizationServersUnavailable {
        resource_metadata_url: Url::parse("http://h/").unwrap(),
        authorization_servers: servers.iter().map(ToString::to_string).collect(),
    };
    let found =
        |server: &str, named: &AuthError| neighbours(&Url::parse(server).unwrap(), named).join(" ");
    let servers = named(&[
        "no url",
        "ftp://10.0.0.1/",
        "http://127.0.0.1/",
        "http://localhost/",
        "http://metadata.google.internal/",
        "http://169.254.169.254/",
        "https://w.example/",
        "http://10.0.0.2:9/a/",
        "http://[fd00::1]/",
    ]);
    for server in ["http://10.0.0.1/mcp", "https://[fd00::2]/mcp"] {
        assert_eq!(
            found(server, &servers),
            "http://10.0.0.2:9/a/ http://[fd00::1]/"
        );
    }
    for server in [
        "https://w.example/mcp",
        "https://93.184.216.34/mcp",
        "http://localhost/mcp",
    ] {
        assert_eq!(found(server, &servers), "");
    }
    assert_eq!(
        found("http://10.0.0.1/", &AuthError::NoAuthorizationSupport),
        ""
    );
}

#[tokio::test]
async fn a_neighbour_goes_by_its_own_name() {
    let courier = Courier::new(None).unwrap();
    for (issuer, known) in [
        (Value::Null, true),
        (json!("http://other"), false),
        (json!(5), false),
    ] {
        let said = json!({ "issuer": issuer, "authorization_endpoint": "http://h/a", "token_endpoint": "http://h/t" });
        let server = always("200 OK", &said.to_string()).await;
        assert_eq!(said_by(&server, &courier).await.is_some(), known, "{said}");
    }
    assert!(said_by("no url", &courier).await.is_none());
}

#[test]
fn what_signs_in_is_not_in_what_went_wrong() {
    let without = |why: &str, url: &str| without_secrets(why, &Url::parse(url).unwrap());
    for (why, url, expected) in [
        ("no https://h/a?k=s!", "https://h/a?k=s", "no https://h/a!"),
        ("no https://u:p@h/x", "https://u:p@h/a", "no https://h/x"),
        ("no https://u@h/x", "https://u@h/a", "no https://h/x"),
        ("no me@h", "https://h/a", "no me@h"),
    ] {
        assert_eq!(without(why, url), expected);
    }
}

#[tokio::test]
async fn the_next_sign_in_counts_also_when_it_cannot_be_renewed_yet() {
    let folder = tempfile::TempDir::new().unwrap();
    let place = kept(folder.path(), "x");
    let away = std::sync::atomic::AtomicBool::new(true);
    let (used, mut sent) = mpsc::unbounded_channel();
    let url = serve_by_body(move |_, body| {
        used.send(body.to_owned()).unwrap();
        if away.swap(false, std::sync::atomic::Ordering::Relaxed) {
            return ("503 Away", String::new());
        }
        let new = json!({ "access_token": "new", "expires_in": 3600 });
        ("200 OK", new.to_string())
    });
    let next = login(&url.await);
    place.save(&next).await.unwrap();
    let before = Login {
        access_token: "before".into(),
        refresh_token: Some("before".into()),
        expires_at: Some(u64::MAX),
        ..next
    };
    let (mut kept_up, mut renewed) = keeper(&place, before);
    (kept_up.gone, kept_up.given) = (true, None);
    let running = tokio::spawn(kept_up.keep(Some(Duration::ZERO)));
    let token = renewed.recv().await.unwrap().token;
    assert_eq!(token.as_deref(), Some("new"));
    running.abort();
    for _ in 0..2 {
        let sent = sent.recv().await.unwrap();
        assert!(sent.contains("refresh_token=r"), "{sent}");
    }
}

#[tokio::test]
async fn a_server_without_a_token_gets_it_though_it_is_the_same() {
    let folder = tempfile::TempDir::new().unwrap();
    let place = kept(folder.path(), "x");
    let same = json!({ "access_token": "old", "expires_in": 3600 }).to_string();
    let old = login(&always("200 OK", &same).await);
    place.save(&old).await.unwrap();
    let (mut kept_up, mut renewed) = keeper(&place, old);
    (kept_up.given, kept_up.again) = (None, Some(AGAIN));
    let running = tokio::spawn(kept_up.keep(Some(Duration::ZERO)));
    let token = renewed.recv().await.unwrap().token;
    assert_eq!(token.as_deref(), Some("old"));
    running.abort();
}

#[test]
fn what_is_around_a_header_is_not_part_of_it() {
    let header = |value: &str| headers(&[("X-Key".into(), value.into())]);
    assert_eq!(header(" a b\t\r\n").unwrap()["x-key"], "a b");
    assert!(header("a\nb").is_err());
}

#[tokio::test]
async fn what_proves_a_login_goes_to_no_other_host() {
    let url = always("308 Moved\r\nLocation: http://localhost:1/token", "").await;
    let failed = exchange(&login(&url)).await.unwrap_err();
    assert!(
        matches!(&failed, NoToken::NotNow(why) if why.contains("308")),
        "{failed:?}"
    );
}

#[test]
fn only_a_server_that_was_asked_in_vain_is_taken_as_usual() {
    let server = "https://as.h:5";
    let error = AuthError::AuthorizationServersUnavailable {
        resource_metadata_url: Url::parse("https://h/").unwrap(),
        authorization_servers: vec![format!("{server}/tenant")],
    };
    let with = |error: &AuthError, known: &[(&str, bool)]| {
        let known = known.iter().map(|(url, told)| ((*url).to_owned(), *told));
        let learned = Learned {
            known: known.collect(),
            ..Learned::default()
        };
        usual_endpoints(error, &learned).map(|found| found.token_endpoint)
    };
    let token = Some(format!("{server}/token"));
    assert_eq!(with(&error, &[(server, false)]), token);
    assert_eq!(with(&error, &[(server, true)]), None);
    assert_eq!(with(&error, &[]), None);
    assert_eq!(with(&AuthError::PkceUnsupported, &[(server, false)]), None);
}
