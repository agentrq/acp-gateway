//! Signing in to an MCP server, and handing the agent its token.
#![allow(
    clippy::unwrap_used,
    clippy::needless_pass_by_value,
    reason = "a test's panic is its failure report, and it writes its JSON in place"
)]

mod common;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use common::handshake;
use gateway_tests::{
    Agent, Answer, Connection, Finished, Gateway, Server, Web, Workspace, entry, within,
};
use serde_json::{Value, json};

/// An MCP server that wants a login, and the authorization server behind it.
struct Provider {
    url: String,
    log: Arc<Mutex<Vec<Seen>>>,
    answers: Answers,
}

/// A request by its path, with its headers and body.
type Seen = (String, HashMap<String, String>, String);
type Answers = Arc<Mutex<HashMap<String, Answer>>>;

impl Provider {
    async fn start() -> Self {
        let mut web = Web::start().await;
        let url = web.url.clone();
        let log: Arc<Mutex<Vec<_>>> = Arc::default();
        let answers: Answers = Arc::default();
        let (seen, known) = (Arc::clone(&log), Arc::clone(&answers));
        tokio::spawn(async move {
            while let Some(asked) = web.next().await {
                let path = asked.head.path.split('?').next().unwrap().to_owned();
                let what = (path.clone(), asked.head.headers.clone(), asked.body.clone());
                seen.lock().unwrap().push(what);
                let answer = known.lock().unwrap().get(&path).cloned();
                asked
                    .answer(answer.unwrap_or_else(|| Answer::new(404, "")))
                    .await;
            }
        });
        let provider = Self { url, log, answers };
        provider.set("/mcp", provider.challenge());
        provider.set_json(
            "/resource",
            json!({
                "resource": format!("{}/mcp", provider.url),
                "authorization_servers": [format!("{}/as", provider.url)],
                "scopes_supported": ["read", "write"],
            }),
        );
        provider.publish(json!({}));
        provider.set_json("/register", json!({ "client_id": "me" }));
        provider
            .tokens(json!({ "access_token": "first-token", "refresh_token": "first-refresh", "expires_in": 3600 }));
        provider
    }

    fn challenge(&self) -> Answer {
        let challenge = format!("Bearer resource_metadata=\"{}/resource\"", self.url);
        Answer::new(401, "").header("WWW-Authenticate", &challenge)
    }

    /// Publishes what the authorization server says of itself, with `more`.
    fn publish(&self, more: Value) {
        let url = &self.url;
        let mut said = json!({
            "issuer": format!("{url}/as"),
            "authorization_endpoint": format!("{url}/authorize?tenant=5"),
            "token_endpoint": format!("{url}/token"),
            "registration_endpoint": format!("{url}/register"),
            "code_challenge_methods_supported": ["S256"],
            "response_types_supported": ["code"],
        });
        for (name, value) in more.as_object().unwrap() {
            said[name] = value.clone();
        }
        self.set_json("/.well-known/oauth-authorization-server/as", said);
    }

    fn set(&self, path: &str, answer: Answer) {
        self.answers.lock().unwrap().insert(path.to_owned(), answer);
    }

    fn set_json(&self, path: &str, json: Value) {
        let answer = Answer::new(200, &json.to_string());
        self.set(path, answer.header("Content-Type", "application/json"));
    }

    fn tokens(&self, tokens: Value) {
        self.set_json("/token", tokens);
    }

    fn refuse_tokens(&self, status: u16, error: Value) {
        let answer = Answer::new(status, &error.to_string());
        self.set("/token", answer.header("Content-Type", "application/json"));
    }

    /// The requests for `path` so far: their headers and bodies.
    fn asked(&self, path: &str) -> Vec<(HashMap<String, String>, String)> {
        let log = self.log.lock().unwrap();
        let those = log.iter().filter(|(asked, ..)| asked == path);
        those
            .map(|(_, headers, body)| (headers.clone(), body.clone()))
            .collect()
    }

    /// The forms that were sent for tokens.
    fn forms(&self) -> Vec<HashMap<String, String>> {
        let forms = self.asked("/token").into_iter();
        forms.map(|(_, body)| query(&body)).collect()
    }

    async fn until_asked(&self, path: &str, times: usize) {
        within(&format!("{times} requests for {path}"), async {
            while self.asked(path).len() < times {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
    }

    fn entry(&self) -> Value {
        json!({ "type": "http", "url": format!("{}/mcp", self.url) })
    }

    fn workspace(&self) -> Workspace {
        Workspace::with(json!({ "web": self.entry() }))
    }

    /// A login as it is kept, that runs out in this many seconds.
    fn login(&self, token: &str, seconds: i64) -> Value {
        json!({
            "clientId": "me",
            "tokenEndpoint": format!("{}/token", self.url),
            "resource": "https://as.written",
            "accessToken": token,
            "refreshToken": "r0",
            "expiresAt": now() + seconds * 1000,
        })
    }
}

fn now() -> i64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    since.as_millis().try_into().unwrap()
}

/// A form or query as its parts.
fn query(text: &str) -> HashMap<String, String> {
    let decode = |text: &str| {
        let mut bytes = Vec::new();
        let mut rest = text.as_bytes();
        while let Some((&byte, after)) = rest.split_first() {
            let (byte, after) = match byte {
                b'%' => {
                    let hex = std::str::from_utf8(&after[..2]).unwrap();
                    (u8::from_str_radix(hex, 16).unwrap(), &after[2..])
                }
                b'+' => (b' ', after),
                _ => (byte, after),
            };
            bytes.push(byte);
            rest = after;
        }
        String::from_utf8(bytes).unwrap()
    };
    let parts = text.split('&').filter_map(|part| part.split_once('='));
    parts
        .map(|(name, value)| (decode(name), decode(value)))
        .collect()
}

/// Where logins are kept.
fn file(workspace: &Workspace) -> PathBuf {
    workspace.home().join("acp-gateway").join("mcp-oauth.json")
}

fn kept(workspace: &Workspace) -> Value {
    serde_json::from_str(&std::fs::read_to_string(file(workspace)).unwrap()).unwrap()
}

fn keep(workspace: &Workspace, logins: &Value) {
    let file = file(workspace);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, logins.to_string()).unwrap();
}

/// The page that the gateway shows, by its parts.
async fn page(gateway: &mut Gateway) -> (String, HashMap<String, String>) {
    gateway
        .says("Open this address in a browser to sign in")
        .await;
    let said = gateway.says("&state=").await;
    let _all = gateway.says("\n\n").await;
    let page = said
        .split_whitespace()
        .find(|word| word.contains("/authorize?"));
    let (page, parts) = page.unwrap().split_once('?').unwrap();
    (page.to_owned(), query(parts))
}

/// Goes where the sign-in sends the browser, and returns the page there.
async fn visit(redirect: &str, answer: &str) -> String {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let address = redirect.strip_prefix("http://").unwrap();
    let (host, path) = address.split_once('/').unwrap();
    let mut socket = tokio::net::TcpStream::connect(host).await.unwrap();
    let request = format!("GET /{path}?{answer} HTTP/1.1\r\nHost: {host}\r\n\r\n");
    socket.write_all(request.as_bytes()).await.unwrap();
    let mut page = String::new();
    socket.read_to_string(&mut page).await.unwrap();
    page
}

/// Signs in at `provider` as someone would.
async fn sign_in(workspace: &Workspace, args: &[&str]) -> Finished {
    let mut gateway = Gateway::start(workspace, args).await;
    let (_, asked) = page(&mut gateway).await;
    let answer = format!("code=the%20code&state={}", asked["state"]);
    visit(&asked["redirect_uri"], &answer).await;
    gateway.finish().await
}

#[tokio::test]
async fn someone_signs_in_with_the_browser() {
    let provider = Provider::start().await;
    let workspace = provider.workspace();
    let mut gateway = Gateway::start(&workspace, &["--mcp-login", "web"]).await;
    let (shown, asked) = page(&mut gateway).await;
    assert_eq!(shown, format!("{}/authorize", provider.url));
    let resource = format!("{}/mcp", provider.url);
    for (name, value) in [
        ("tenant", "5"),
        ("response_type", "code"),
        ("client_id", "me"),
        ("code_challenge_method", "S256"),
        ("resource", &resource),
        ("scope", "read write"),
    ] {
        assert_eq!(asked[name], value, "{name}");
    }
    let redirect = &asked["redirect_uri"];
    assert!(redirect.starts_with("http://127.0.0.1:") && redirect.ends_with("/callback"));
    let registered: Value = serde_json::from_str(&provider.asked("/register")[0].1).unwrap();
    assert_eq!(registered["client_name"], "acp-gateway");
    assert_eq!(registered["redirect_uris"], json!([redirect]));
    assert_eq!(registered["token_endpoint_auth_method"], "none");
    assert_eq!(registered["scope"], "read write");

    // A browser also asks for other things, and keeps connections for later.
    let host = redirect
        .strip_prefix("http://")
        .unwrap()
        .split('/')
        .next()
        .unwrap();
    let _idle = tokio::net::TcpStream::connect(host).await.unwrap();
    assert!(visit(redirect, "x=1").await.starts_with("HTTP/1.1 404"));
    let answer = format!("code=the%20code&state={}", asked["state"]);
    let page = visit(redirect, &answer).await;
    assert!(page.starts_with("HTTP/1.1 200"), "{page}");
    assert!(page.contains("acp-gateway has the sign-in. You can close this tab."));
    let finished = gateway.finish().await;
    assert_eq!(finished.code, Some(0), "{}", finished.stderr);
    assert!(finished.stderr.contains("Signed in to \"web\""));
    assert!(!finished.stderr.contains("first-token") && !finished.stderr.contains("first-refresh"));

    let form = &provider.forms()[0];
    assert!(form["code_verifier"].len() >= 43);
    for (name, value) in [
        ("grant_type", "authorization_code"),
        ("code", "the code"),
        ("redirect_uri", redirect),
        ("client_id", "me"),
        ("resource", &resource),
    ] {
        assert_eq!(form[name], value, "{name}");
    }
    let kept = kept(&workspace);
    let login = &kept[&resource];
    let lasts = login["expiresAt"].as_i64().unwrap() - now();
    assert!((3_500_000..=3_600_000).contains(&lasts), "{lasts}");
    for (name, value) in [
        ("clientId", "me"),
        ("accessToken", "first-token"),
        ("refreshToken", "first-refresh"),
        ("resource", &resource),
        ("tokenEndpoint", &format!("{}/token", provider.url)),
    ] {
        assert_eq!(login[name], value, "{name}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(file(&workspace))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    let folder = file(&workspace);
    let beside = std::fs::read_dir(folder.parent().unwrap()).unwrap();
    // On Windows the npm package runs the gateway from there.
    let beside = beside.filter(|entry| entry.as_ref().unwrap().file_name() != "programs");
    assert_eq!(beside.count(), 1, "nothing is left beside it");
}

#[cfg(unix)]
#[tokio::test]
async fn someone_with_a_browser_elsewhere_pastes_its_address() {
    let provider = Provider::start().await;
    let workspace = provider.workspace();
    let mut gateway = Gateway::at_terminal(&workspace, &["--mcp-login", "web"]).await;
    let (_, asked) = page(&mut gateway).await;
    gateway
        .says("[mcp] Address the browser ended up on: ")
        .await;
    gateway.type_("http://127.0.0.1:1/callback?code=c\n");
    // It asks again.
    gateway
        .says("with a code in it.\n[mcp] Address the browser ended up on: ")
        .await;
    let (redirect, state) = (&asked["redirect_uri"], &asked["state"]);
    gateway.type_(&format!("{redirect}?code=c&state={state}\n"));
    gateway.says("Signed in to \"web\"").await;
    assert_eq!(gateway.finish().await.code, Some(0));
    assert_eq!(provider.forms()[0]["code"], "c");
}

#[cfg(unix)]
#[tokio::test]
async fn a_browser_here_finishes_whatever_is_pasted() {
    let question = "[mcp] Address the browser ended up on: ";
    let refusal = "with a code in it.\n";
    for mistakes in [0, 3] {
        let provider = Provider::start().await;
        let workspace = provider.workspace();
        let mut gateway = Gateway::at_terminal(&workspace, &["--mcp-login", "web"]).await;
        let (_, asked) = page(&mut gateway).await;
        gateway.says(question).await;
        for count in 1..=mistakes {
            gateway.type_("nope\n");
            within("what it says of that", async {
                loop {
                    let said = gateway.said();
                    let after: Vec<_> = said.split(refusal).skip(1).collect();
                    // It asks three times.
                    if after.len() == count && (count == 3 || after[count - 1].contains(question)) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await;
        }
        // It would have asked once more by then.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let answer = format!("code=c&state={}", asked["state"]);
        within("the page", visit(&asked["redirect_uri"], &answer)).await;
        let finished = gateway.finish().await;
        assert_eq!(finished.code, Some(0), "{}", finished.stderr);
        assert!(finished.stderr.contains("Signed in to \"web\""));
        if mistakes == 3 {
            let after = finished.stderr.rsplit(refusal).next().unwrap();
            assert!(!after.contains(question), "{after}");
        }
    }
}

#[tokio::test]
async fn a_sign_in_that_fails_says_why_and_keeps_nothing() {
    let provider = Provider::start().await;
    let workspace = provider.workspace();
    for (answer, why) in [
        ("code=c&state=other", "a different state"),
        (
            "error=access_denied&error_description=not%20you&state=",
            "The sign-in was refused: access_denied: not you",
        ),
    ] {
        let mut gateway = Gateway::start(&workspace, &["--mcp-login", "web"]).await;
        let (_, asked) = page(&mut gateway).await;
        let state = if answer.ends_with('=') {
            &asked["state"]
        } else {
            ""
        };
        visit(&asked["redirect_uri"], &format!("{answer}{state}")).await;
        let finished = gateway.finish().await;
        assert_eq!(finished.code, Some(1));
        assert!(finished.stderr.contains(why), "{}", finished.stderr);
    }
    assert_eq!(provider.forms().len(), 0);
    let error =
        json!({ "error": "invalid_grant", "error_description": "too late", "access": "secret" });
    provider.refuse_tokens(400, error);
    let finished = sign_in(&workspace, &["--mcp-login", "web"]).await;
    assert_eq!(finished.code, Some(1));
    let why = "The token endpoint refused: 400 invalid_grant: too late";
    assert!(finished.stderr.contains(why), "{}", finished.stderr);
    assert!(!finished.stderr.contains("secret"));
    provider.set("/register", Answer::new(403, r#"{"error":"closed"}"#));
    let gateway = Gateway::start(&workspace, &["--mcp-login", "web"]).await;
    let finished = gateway.finish().await;
    let why = "Registering acp-gateway with the authorization server failed: 403 closed";
    assert!(finished.stderr.contains(why), "{}", finished.stderr);
    provider.publish(json!({ "registration_endpoint": null }));
    let gateway = Gateway::start(&workspace, &["--mcp-login", "web"]).await;
    let finished = gateway.finish().await;
    let why = "does not let clients register themselves";
    assert!(finished.stderr.contains(why), "{}", finished.stderr);
    assert!(!file(&workspace).exists());
}

#[tokio::test]
async fn a_server_may_say_little_of_itself() {
    // Nothing but a 401: the addresses are then the ones MCP named at first.
    let provider = Provider::start().await;
    provider.set("/mcp", Answer::new(401, ""));
    provider
        .answers
        .lock()
        .unwrap()
        .remove("/.well-known/oauth-authorization-server/as");
    // No kind of token, and no time it lasts.
    provider.tokens(json!({ "access_token": "bare" }));
    let workspace = provider.workspace();
    let finished = sign_in(&workspace, &["--mcp-login", "web"]).await;
    assert_eq!(finished.code, Some(0), "{}", finished.stderr);
    let login = &kept(&workspace)[format!("{}/mcp", provider.url)];
    assert_eq!(login["accessToken"], "bare");
    assert_eq!(
        (login.get("expiresAt"), login.get("refreshToken")),
        (None, None)
    );
}

#[tokio::test]
async fn an_authorization_server_may_say_nothing_of_itself() {
    let provider = Provider::start().await;
    provider
        .answers
        .lock()
        .unwrap()
        .remove("/.well-known/oauth-authorization-server/as");
    let workspace = provider.workspace();
    let finished = sign_in(&workspace, &["--mcp-login", "web"]).await;
    assert_eq!(finished.code, Some(0), "{}", finished.stderr);
    let login = &kept(&workspace)[format!("{}/mcp", provider.url)];
    assert_eq!(login["accessToken"], "first-token");
    assert_eq!(login["tokenEndpoint"], format!("{}/token", provider.url));
}

#[tokio::test]
async fn an_authorization_server_may_have_moved() {
    let provider = Provider::start().await;
    for (path, status) in [
        ("/resource", 307),
        ("/.well-known/oauth-authorization-server/as", 301),
        ("/register", 307),
        ("/token", 308),
    ] {
        let to = format!("{path}/");
        let moved = Answer::new(status, "").header("Location", &to);
        let mut answers = provider.answers.lock().unwrap();
        let answer = answers.insert(path.to_owned(), moved).unwrap();
        answers.insert(to, answer);
    }
    let workspace = provider.workspace();
    let finished = sign_in(&workspace, &["--mcp-login", "web"]).await;
    assert_eq!(finished.code, Some(0), "{}", finished.stderr);
    let login = &kept(&workspace)[format!("{}/mcp", provider.url)];
    assert_eq!(login["accessToken"], "first-token");
    let sent = provider.asked("/token/").remove(0).1;
    assert_eq!(query(&sent)["code"], "the code");
}

#[tokio::test]
async fn the_gateway_proves_who_it_is_the_way_it_registered() {
    for (method, in_form) in [("client_secret_basic", false), ("client_secret_post", true)] {
        let provider = Provider::start().await;
        let both = ["client_secret_basic", "client_secret_post"];
        provider.publish(json!({ "token_endpoint_auth_methods_supported": both }));
        let client = json!({ "client_id": "me", "client_secret": "s s", "token_endpoint_auth_method": method });
        provider.set_json("/register", client);
        let workspace = provider.workspace();
        let finished = sign_in(&workspace, &["--mcp-login", "web"]).await;
        assert_eq!(finished.code, Some(0), "{}", finished.stderr);
        let (headers, _) = &provider.asked("/token")[0];
        assert_eq!(headers.contains_key("authorization"), !in_form, "{method}");
        let form = &provider.forms()[0];
        assert_eq!(
            form.get("client_secret").is_some_and(|s| s == "s s"),
            in_form
        );
        let login = &kept(&workspace)[format!("{}/mcp", provider.url)];
        assert_eq!(
            (&login["authMethod"], &login["clientSecret"]),
            (&json!(method), &json!("s s"))
        );

        // And so it does for every token after the first.
        let server = Server::start().await;
        let servers = json!({ "agentrq-workspace": entry(&server), "web": provider.entry() });
        workspace.write(".mcp.json", &json!({ "mcpServers": servers }).to_string());
        let mut login = login.clone();
        login["expiresAt"] = json!(0);
        keep(
            &workspace,
            &json!({ format!("{}/mcp", provider.url): login }),
        );
        provider.tokens(json!({ "access_token": "next", "expires_in": 3600 }));
        let mut running = Running::start(server, &workspace, true).await;
        assert_eq!(running.token().await.as_deref(), Some("Bearer next"));
        let asked = provider.asked("/token");
        assert_eq!(
            asked[1].0.get("authorization"),
            asked[0].0.get("authorization"),
            "{method}"
        );
        let forms = provider.forms();
        assert_eq!(forms[1]["grant_type"], "refresh_token");
        assert_eq!(forms[1].get("client_secret"), forms[0].get("client_secret"));
    }
}

#[tokio::test]
async fn a_challenge_says_what_to_ask_for() {
    let provider = Provider::start().await;
    let challenge = format!(
        "Bearer resource_metadata=\"{}/resource\", scope=\"only this\"",
        provider.url
    );
    let challenge = Answer::new(401, "").header("WWW-Authenticate", &challenge);
    provider.set("/mcp", challenge);
    let mut gateway = Gateway::start(&provider.workspace(), &["--mcp-login", "web"]).await;
    let (_, asked) = page(&mut gateway).await;
    assert_eq!(asked["scope"], "only this");
}

#[tokio::test]
async fn a_server_of_the_older_transport_is_asked_for_its_stream() {
    let mut web = Web::start().await;
    let workspace =
        Workspace::with(json!({ "web": { "type": "sse", "url": format!("{}/sse", web.url) } }));
    let gateway = Gateway::start(&workspace, &["--mcp-login", "web"]).await;
    let asked = web.asked_for("GET", "/sse").await;
    assert_eq!(asked.header("accept"), Some("text/event-stream"));
    // It lets the gateway in, and its stream goes on.
    let mut stream = asked.stream(&[]).await;
    stream.send("event: endpoint\ndata: /messages\n\n").await;
    let finished = gateway.finish().await;
    assert_eq!(finished.code, Some(0), "{}", finished.stderr);
    let why = "let acp-gateway in without a login";
    assert!(finished.stderr.contains(why), "{}", finished.stderr);
}

#[tokio::test]
async fn nobody_signs_in_for_a_file_with_a_mistake() {
    let provider = Provider::start().await;
    let workspace = provider.workspace();
    keep(&workspace, &json!({}));
    std::fs::write(file(&workspace), "{,}").unwrap();
    let gateway = Gateway::start(&workspace, &["--mcp-login", "web"]).await;
    let finished = gateway.finish().await;
    assert_eq!(finished.code, Some(1), "{}", finished.stderr);
    assert!(
        finished.stderr.contains("mcp-oauth.json"),
        "{}",
        finished.stderr
    );
    assert_eq!(provider.log.lock().unwrap().len(), 0, "no server is asked");
    assert_eq!(std::fs::read_to_string(file(&workspace)).unwrap(), "{,}");
}

#[tokio::test]
async fn there_is_nothing_to_sign_in_to_everywhere() {
    let provider = Provider::start().await;
    provider.set("/mcp", Answer::new(405, ""));
    let workspace =
        Workspace::with(json!({ "web": provider.entry(), "files": { "command": "x" } }));
    for (args, code, why) in [
        (
            &["--mcp-login", "web"][..],
            0,
            "let acp-gateway in without a login",
        ),
        (&["--mcp-login", "files"], 1, "runs as a local command"),
        (
            &["--mcp-login", "other"],
            1,
            "no MCP server named \"other\" in .mcp.json. It has: web, files.",
        ),
        (
            &["--mcp-login"],
            1,
            "--mcp-login needs the name of a server",
        ),
        (
            &["--mcp-logout", "web"],
            0,
            "had no saved login for \"web\"",
        ),
        (
            &["--mcp-logout", "files"],
            0,
            "had no saved login for \"files\"",
        ),
        (
            &["--mcp-logout"],
            1,
            "--mcp-logout needs the name of a server",
        ),
    ] {
        let finished = Gateway::start(&workspace, args).await.finish().await;
        assert_eq!(finished.code, Some(code), "{args:?}: {}", finished.stderr);
        assert!(
            finished.stderr.contains(why),
            "{args:?}: {}",
            finished.stderr
        );
    }
}

#[tokio::test]
async fn signing_out_forgets_only_that_login() {
    let provider = Provider::start().await;
    let workspace = provider.workspace();
    let url = format!("{}/mcp", provider.url);
    keep(
        &workspace,
        &json!({ "https://other": { "x": [1] }, url: provider.login("t", 99) }),
    );
    let finished = Gateway::start(&workspace, &["--mcp-logout", "web"])
        .await
        .finish()
        .await;
    assert!(
        finished.stderr.contains("Signed out of \"web\""),
        "{}",
        finished.stderr
    );
    assert_eq!(kept(&workspace), json!({ "https://other": { "x": [1] } }));
}

#[tokio::test]
async fn at_agentrqs_one_address_each_entry_has_its_own_login() {
    let provider = Provider::start().await;
    let url = format!("{}/mcp/workspace", provider.url);
    provider.set("/mcp/workspace", provider.challenge());
    let workspace = Workspace::with(json!({ "a": { "url": url }, "b": { "url": url } }));
    keep(
        &workspace,
        &json!({ &url: { "accessToken": "of an older gateway" } }),
    );
    for name in ["a", "b"] {
        provider.tokens(json!({ "access_token": name }));
        let finished = sign_in(&workspace, &["--mcp-login", name]).await;
        assert_eq!(finished.code, Some(0), "{}", finished.stderr);
    }
    let source = workspace.dir.join(".mcp.json");
    let key = |name: &str| json!([url, source.to_str().unwrap(), name]).to_string();
    let logins = kept(&workspace);
    for name in ["a", "b"] {
        assert_eq!(logins[key(name)]["accessToken"], name, "{logins}");
    }
    assert_eq!(logins[&url]["accessToken"], "of an older gateway");
    let finished = Gateway::start(&workspace, &["--mcp-logout", "a"])
        .await
        .finish()
        .await;
    assert!(
        finished.stderr.contains("an older acp-gateway saved"),
        "{}",
        finished.stderr
    );
    let logins = kept(&workspace);
    let left: Vec<_> = logins.as_object().unwrap().keys().collect();
    assert_eq!(left, [&key("b")]);
}

#[tokio::test]
async fn at_agentrqs_one_address_each_entry_gets_its_own_token() {
    let provider = Provider::start().await;
    let url = format!("{}/mcp/workspace", provider.url);
    provider.set("/mcp/workspace", provider.challenge());
    let server = Server::start().await;
    let names = ["a", "b", "c"];
    let mut servers = json!({ "agentrq-workspace": entry(&server) });
    for name in names {
        servers[name] = json!({ "url": url });
    }
    let workspace = Workspace::with(servers);
    let source = workspace.dir.join(".mcp.json");
    let key = |name: &str| json!([url, source.to_str().unwrap(), name]).to_string();
    let mut logins = json!({
        key("a"): provider.login("old", 0),
        key("b"): provider.login("of b", 3600),
        &url: provider.login("of an older gateway", 0),
    });
    logins[key("a")]["refreshToken"] = json!("of a");
    keep(&workspace, &logins);
    provider.tokens(json!({ "access_token": "new", "expires_in": 3600 }));

    let mut running = Running::start(server, &workspace, true).await;
    let given = running.servers().await;
    let tokens: Vec<_> = names.iter().map(|name| token_of(&given, name)).collect();
    let bearer = |token: &str| Some(format!("Bearer {token}"));
    assert_eq!(tokens, [bearer("new"), bearer("of b"), None]);
    let forms = provider.forms();
    assert_eq!(forms.len(), 1);
    assert_eq!(forms[0]["refresh_token"], "of a");

    // What an older gateway saved is for none of them, and stays for it.
    let said = running.gateway.said();
    assert!(
        said.contains("\"c\" needs a login")
            && said.contains("The login an older acp-gateway saved for its URL is not used")
            && said.contains("acp-gateway --mcp-login c"),
        "{said}"
    );
    assert_eq!(said.matches("needs a login").count(), 1, "{said}");
    let now = kept(&workspace);
    assert_eq!(now[key("a")]["accessToken"], "new");
    for same in [key("b"), url.clone()] {
        assert_eq!(now[&same], logins[&same]);
    }
}

/// The token that the server `name` is given.
fn token_of(servers: &Value, name: &str) -> Option<String> {
    let servers = servers.as_array().unwrap();
    let server = servers.iter().find(|server| server["name"] == name);
    let headers = server.unwrap()["headers"].as_array().unwrap();
    let header = headers
        .iter()
        .find(|header| header["name"] == "Authorization")?;
    header["value"].as_str().map(str::to_owned)
}

/// A gateway between AgentRQ and an agent, with these MCP servers besides.
struct Running {
    gateway: Gateway,
    connection: Connection,
    agent: Agent,
    _server: Server,
}

/// A workspace with AgentRQ's own server and that of `provider`.
async fn both(provider: &Provider) -> (Server, Workspace) {
    let server = Server::start().await;
    let servers = json!({ "agentrq-workspace": entry(&server), "web": provider.entry() });
    let workspace = Workspace::with(servers);
    (server, workspace)
}

impl Running {
    async fn start(mut server: Server, workspace: &Workspace, http: bool) -> Self {
        let mut gateway = Gateway::bridge(workspace, &[]).await;
        let mut connection = server.welcome("c1").await;
        let mut agent = gateway.agent().await;
        let can = json!({ "mcpCapabilities": { "http": http } });
        handshake(&mut connection, &mut agent, can).await;
        Self {
            gateway,
            connection,
            agent,
            _server: server,
        }
    }

    /// The servers as a new session gets them.
    async fn servers(&mut self) -> Value {
        self.connection
            .request(json!("s"), "session/new", json!({ "mcpServers": [] }))
            .await;
        let request = self.agent.expect("session/new").await;
        self.agent
            .answer(&request, json!({ "sessionId": "s" }))
            .await;
        self.connection.message().await;
        request["params"]["mcpServers"].clone()
    }

    /// The server `web` among them.
    async fn web(&mut self) -> Value {
        self.servers().await[1].clone()
    }

    /// The token that a new session gets for it.
    async fn token(&mut self) -> Option<String> {
        token_of(&self.servers().await, "web")
    }

    async fn until_token(&mut self, token: &str) {
        within(token, async {
            while self.token().await.as_deref() != Some(token) {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
    }
}

#[tokio::test]
async fn the_agent_gets_the_token() {
    let provider = Provider::start().await;
    let server = Server::start().await;
    let mut web = provider.entry();
    web["headers"] = json!({ "X-Own": "1" });
    let workspace = Workspace::with(json!({ "agentrq-workspace": entry(&server), "web": web }));
    let url = format!("{}/mcp", provider.url);
    keep(&workspace, &json!({ &url: provider.login("saved", 3600) }));
    let mut running = Running::start(server, &workspace, true).await;
    let given = running.web().await;
    let mut headers = given["headers"].as_array().unwrap().clone();
    headers.sort_by_key(|header| header["name"].to_string());
    assert_eq!(
        headers,
        [
            json!({ "name": "Authorization", "value": "Bearer saved" }),
            json!({ "name": "X-Own", "value": "1" }),
        ]
    );
    assert_eq!(
        (provider.asked("/mcp").len(), provider.forms().len()),
        (0, 0)
    );
}

#[tokio::test]
async fn a_bridge_is_told_where_the_token_is() {
    let provider = Provider::start().await;
    let (server, workspace) = both(&provider).await;
    let url = format!("{}/mcp", provider.url);
    keep(&workspace, &json!({ &url: provider.login("saved", 3600) }));
    let mut running = Running::start(server, &workspace, false).await;
    let web = running.web().await;
    let env = web["env"].as_array().unwrap();
    let of = |name: &str| {
        env.iter()
            .find(|one| one["name"] == name)
            .map(|one| &one["value"])
    };
    assert_eq!(
        of("ACP_GATEWAY_BRIDGE_TOKENS"),
        Some(&json!(file(&workspace)))
    );
    assert_eq!(of("ACP_GATEWAY_BRIDGE_TOKEN_KEY"), None);
}

#[tokio::test]
async fn a_server_without_a_login_is_named() {
    let provider = Provider::start().await;
    provider.set("/open", Answer::new(405, ""));
    let server = Server::start().await;
    let mut web = provider.entry();
    web["headers"] = json!({ "X-Own": "1" });
    let workspace = Workspace::with(json!({
        "agentrq-workspace": entry(&server),
        "web": web,
        "open": { "url": format!("{}/open", provider.url) },
        "away": { "url": "http://127.0.0.1:1/mcp" },
    }));
    let mut running = Running::start(server, &workspace, true).await;
    let said = running.gateway.said();
    assert!(
        said.contains("\"web\" needs a login") && said.contains("acp-gateway --mcp-login web"),
        "{said}"
    );
    // Of the others there is nothing that someone could do.
    assert!(!said.contains("open") && !said.contains("away"), "{said}");
    assert_eq!(running.token().await, None);
    let (headers, body) = &provider.asked("/mcp")[0];
    assert_eq!(headers["x-own"], "1");
    let asked: Value = serde_json::from_str(body).unwrap();
    assert_eq!(asked["method"], "initialize");
}

#[tokio::test]
async fn a_token_that_ran_out_is_replaced_before_the_agent_starts() {
    let provider = Provider::start().await;
    let (server, workspace) = both(&provider).await;
    let url = format!("{}/mcp", provider.url);
    keep(
        &workspace,
        &json!({ &url: provider.login("old", 30), "other": 1 }),
    );
    provider.tokens(json!({ "access_token": "new", "token_type": "bearer", "expires_in": 3600 }));
    let mut running = Running::start(server, &workspace, true).await;
    assert_eq!(running.token().await.as_deref(), Some("Bearer new"));
    let form = &provider.forms()[0];
    for (name, value) in [
        ("grant_type", "refresh_token"),
        ("refresh_token", "r0"),
        ("client_id", "me"),
        // As it was written, also without a slash at the end.
        ("resource", "https://as.written"),
    ] {
        assert_eq!(form[name], value, "{name}");
    }
    let logins = kept(&workspace);
    assert_eq!(logins["other"], 1);
    // The server sent no other, so the old one still holds.
    assert_eq!(
        (&logins[&url]["accessToken"], &logins[&url]["refreshToken"]),
        (&json!("new"), &json!("r0"))
    );
}

#[tokio::test]
async fn a_login_that_is_over_asks_for_a_new_one() {
    let provider = Provider::start().await;
    let url = format!("{}/mcp", provider.url);
    provider.refuse_tokens(400, json!({ "error": "invalid_grant" }));
    let mut without = provider.login("old", 0);
    without.as_object_mut().unwrap().remove("refreshToken");
    for (login, why) in [
        (
            provider.login("old", 0),
            "Could not refresh the login for MCP server \"web\"",
        ),
        (without, "The login for MCP server \"web\" has expired."),
    ] {
        let (server, workspace) = both(&provider).await;
        keep(&workspace, &json!({ &url: login }));
        let mut running = Running::start(server, &workspace, true).await;
        let said = running.gateway.said();
        assert!(
            said.contains(why) && said.contains("acp-gateway --mcp-login web"),
            "{said}"
        );
        assert_eq!(running.token().await, None);
    }
}

#[tokio::test]
async fn a_token_is_replaced_while_the_gateway_runs() {
    let provider = Provider::start().await;
    let (server, workspace) = both(&provider).await;
    let url = format!("{}/mcp", provider.url);
    // It is replaced a minute before it runs out. A slow machine needs some seconds to start.
    keep(&workspace, &json!({ &url: provider.login("saved", 66) }));
    provider.tokens(json!({ "access_token": "new", "refresh_token": "r2", "expires_in": 3600 }));
    let mut running = Running::start(server, &workspace, true).await;
    assert_eq!(running.token().await.as_deref(), Some("Bearer saved"));
    running.until_token("Bearer new").await;
    assert_eq!(kept(&workspace)[&url]["refreshToken"], "r2");
    assert_eq!(provider.forms().len(), 1);
}

// What went wrong in the gateway that runs on Node.

#[tokio::test]
async fn a_token_that_lasts_for_months_is_left_alone() {
    let provider = Provider::start().await;
    let (server, workspace) = both(&provider).await;
    let url = format!("{}/mcp", provider.url);
    let days = 24 * 3600;
    keep(
        &workspace,
        &json!({ &url: provider.login("saved", 60 * days) }),
    );
    provider
        .tokens(json!({ "access_token": "new", "refresh_token": "r", "expires_in": 60 * days }));
    let mut running = Running::start(server, &workspace, true).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(running.token().await.as_deref(), Some("Bearer saved"));
    assert_eq!(provider.forms().len(), 0);
}

#[tokio::test]
async fn two_gateways_use_a_refresh_token_once() {
    let provider = Provider::start().await;
    let (server, workspace) = both(&provider).await;
    let url = format!("{}/mcp", provider.url);
    keep(&workspace, &json!({ &url: provider.login("saved", 62) }));
    provider.tokens(json!({ "access_token": "new", "refresh_token": "r2", "expires_in": 3600 }));
    // Both look at the same file, whose login runs out for both at once.
    let mut first = Running::start(server, &workspace, true).await;
    let another = Server::start().await;
    let servers = json!({ "agentrq-workspace": entry(&another), "web": provider.entry() });
    workspace.write(".mcp.json", &json!({ "mcpServers": servers }).to_string());
    let mut second = Running::start(another, &workspace, true).await;
    first.until_token("Bearer new").await;
    second.until_token("Bearer new").await;
    assert_eq!(provider.forms().len(), 1);
}

#[tokio::test]
async fn an_authorization_server_that_is_away_is_asked_again() {
    let provider = Provider::start().await;
    let (server, workspace) = both(&provider).await;
    let url = format!("{}/mcp", provider.url);
    keep(&workspace, &json!({ &url: provider.login("saved", 62) }));
    provider.refuse_tokens(503, json!({}));
    let mut running = Running::start(server, &workspace, true).await;
    provider.until_asked("/token", 1).await;
    running
        .gateway
        .says("Could not refresh the login for MCP server \"web\"")
        .await;
    provider.tokens(json!({ "access_token": "new", "expires_in": 3600 }));
    running.until_token("Bearer new").await;
}

#[tokio::test]
async fn a_token_that_ran_out_is_not_handed_over() {
    let provider = Provider::start().await;
    let (server, workspace) = both(&provider).await;
    let url = format!("{}/mcp", provider.url);
    keep(&workspace, &json!({ &url: provider.login("old", 0) }));
    provider.refuse_tokens(503, json!({}));
    let mut running = Running::start(server, &workspace, true).await;
    assert_eq!(running.token().await, None);
    // It goes on trying, and says so once.
    provider.until_asked("/token", 2).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(running.token().await, None);
    let said = running.gateway.said();
    assert_eq!(
        said.matches("Could not refresh the login").count(),
        1,
        "{said}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_gateway_that_ends_while_it_refreshes_leaves_no_lock() {
    let provider = Provider::start().await;
    // One that takes its time.
    let mut tokens = Web::start().await;
    let (server, workspace) = both(&provider).await;
    let mut login = provider.login("old", 62);
    login["tokenEndpoint"] = json!(format!("{}/token", tokens.url));
    keep(
        &workspace,
        &json!({ format!("{}/mcp", provider.url): login }),
    );
    let running = Running::start(server, &workspace, true).await;
    let _asked = tokens.asked_for("POST", "/token").await;
    let locks = || {
        let folder = file(&workspace);
        let beside = std::fs::read_dir(folder.parent().unwrap()).unwrap();
        beside
            .filter(|entry| {
                let path = entry.as_ref().unwrap().path();
                path.extension().is_some_and(|ending| ending == "lock")
            })
            .count()
    };
    assert_eq!(locks(), 1);
    running.gateway.terminate().await;
    running.gateway.finish().await;
    assert_eq!(locks(), 0);
}

#[tokio::test]
async fn signing_out_meanwhile_is_not_undone() {
    let provider = Provider::start().await;
    let (server, workspace) = both(&provider).await;
    let url = format!("{}/mcp", provider.url);
    keep(&workspace, &json!({ &url: provider.login("saved", 62) }));
    let _running = Running::start(server, &workspace, true).await;
    let finished = Gateway::start(&workspace, &["--mcp-logout", "web"])
        .await
        .finish()
        .await;
    assert_eq!(finished.code, Some(0), "{}", finished.stderr);
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert_eq!(kept(&workspace), json!({}));
}
