//! Signs the gateway in to MCP servers that want it, once, with
//! `--mcp-login`, and keeps the agent supplied with the tokens.
//!
//! An agent that is handed such a server has nobody to ask. So the gateway
//! signs in itself, as MCP says, and hands the agent a token with the server's
//! headers. A token goes to its server and to where it came from, and nowhere
//! else: it is never shown, and `AgentRQ` never sees it.

use std::sync::Arc;
use std::time::Duration;

use futures_util::future::join_all;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, WWW_AUTHENTICATE};
use rmcp::transport::auth::{
    AuthError, AuthorizationManager, AuthorizationMetadata, CredentialStore as _,
    InMemoryCredentialStore, OAuthClientConfig, StoredCredentials,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use url::{Host, Url};

use crate::config::{McpServer, Transport};
use crate::courier::{self, Courier, Learned};
use crate::endpoint::shown;
use crate::http::{because, client};
use crate::log::{debug, say};
use crate::logins::{self, Login, Place};
use crate::{auth, logins::now};

/// How long a server is given to say whether it lets the gateway in.
const ASKING: Duration = Duration::from_secs(10);
/// How long someone has to sign in.
const SIGNING_IN: Duration = Duration::from_secs(5 * 60);
/// A token is replaced this long before it runs out.
const MARGIN: u64 = 60_000;
/// How often a login is looked at. Waiting by the clock on the wall, in steps,
/// notices that the machine slept, and that another gateway was faster.
const LOOK: Duration = Duration::from_secs(60);
/// How long a new token is left alone, however soon it runs out.
const SETTLED: Duration = Duration::from_secs(15);
/// How long until an authorization server that did not answer is asked again:
/// first this, then twice as long each time.
const AGAIN: Duration = Duration::from_secs(2);
const AGAIN_AT_MOST: Duration = Duration::from_secs(5 * 60);
const CALLBACK: &str = "/callback";

/// `--mcp-login`: signs in to `server` and keeps the login.
pub async fn sign_in(server: &McpServer, interactive: bool) -> Result<(), String> {
    sign_in_within(server, &place(server), interactive, SIGNING_IN).await
}

fn place(server: &McpServer) -> Place {
    Place {
        file: logins::file(),
        key: logins::key(server),
    }
}

async fn sign_in_within(
    server: &McpServer,
    place: &Place,
    interactive: bool,
    time: Duration,
) -> Result<(), String> {
    let name = &server.name;
    let Some(url) = server.url.as_ref().filter(|_| is_remote(server)) else {
        return Err(format!(
            "MCP server \"{name}\" runs as a local command; only http and sse servers have an OAuth login."
        ));
    };
    // Before anyone goes to the browser for it.
    place.kept()?;
    let Some(challenge) = wants_login(server, &client()?).await? else {
        say(&format!(
            "[mcp] MCP server \"{name}\" let acp-gateway in without a login; there is nothing to sign in to."
        ));
        return Ok(());
    };
    let courier = Arc::new(Courier::new(None)?);
    let mut url = Url::parse(url).map_err(|error| error.to_string())?;
    url.set_fragment(None);
    let failed = |error: AuthError| without_secrets(&because(&error), &url);
    let carrier = Arc::<Courier>::clone(&courier);
    let manager = AuthorizationManager::new_with_oauth_http_client(url.clone(), carrier);
    let mut manager = manager.await.map_err(failed)?;
    // Not every server does all that is asked of it, and they were let in so far.
    manager.set_allow_missing_issuer(true);
    manager.set_allow_missing_response_issuer(true);
    let found = manager.resolve_metadata_from_challenge(Some(&challenge));
    let mut found = found.await.map(|found| found.metadata);
    if let Err(error) = &found {
        let mut said = None;
        for name in neighbours(&url, error) {
            said = said_by(name, &courier).await;
            if said.is_some() {
                break;
            }
        }
        found = said.ok_or(()).or(found);
    }
    let found = found.or_else(|error| usual_endpoints(&error, &courier.learned()).ok_or(error));
    let metadata = found.map_err(|error| {
        format!(
            "Could not find out how to sign in to \"{name}\": {}. A token in the server's headers in .mcp.json works without that.",
            without_secrets(&because(&error), &url)
        )
    })?;
    if metadata.registration_endpoint.is_none() {
        return Err(
            "The authorization server does not let clients register themselves (it has no registration_endpoint), \
             so acp-gateway cannot sign in to it. Configure a token in the server's headers in .mcp.json instead."
                .into(),
        );
    }
    let token_endpoint = metadata.token_endpoint.clone();
    manager.set_metadata(metadata.clone());
    let scopes = manager.select_initial_scopes(&[]).await;
    let scopes: Vec<&str> = scopes.iter().map(String::as_str).collect();

    let listener = TcpListener::bind("127.0.0.1:0").await;
    let listener =
        listener.map_err(|error| format!("Could not listen for the browser: {error}"))?;
    let port = listener.local_addr().map_err(|error| error.to_string())?;
    let redirect = format!("http://{port}{CALLBACK}");
    let registered = manager.register_client("acp-gateway", &redirect, &scopes);
    let registered = registered.await.map_err(|error| {
        let why = courier.learned().refused;
        let why = why.unwrap_or_else(|| because(&error));
        format!("Registering acp-gateway with the authorization server failed: {why}")
    })?;
    let auth_method = courier.learned().auth_method;
    let (client_id, client_secret) = (
        registered.client_id.clone(),
        registered.client_secret.clone(),
    );
    manager.set_metadata(proving(metadata, auth_method.as_deref()));
    manager.configure_client(registered).map_err(failed)?;
    let page = manager.get_authorization_url(&scopes);
    let page = page.await.map_err(failed)?;
    let asked = Url::parse(&page).map_err(|error| error.to_string())?;
    let state = part(&asked, "state").unwrap_or_default();

    say(&format!(
        "[mcp] Open this address in a browser to sign in to MCP server \"{name}\":\n\n  {page}\n"
    ));
    let redirect = Url::parse(&redirect).map_err(|error| error.to_string())?;
    let pasted = async {
        if interactive && let Some(url) = auth::pasted("mcp", &redirect).await {
            return url;
        }
        std::future::pending().await
    };
    let answer = tokio::select! {
        answer = browser(&listener, &redirect) => answer,
        answer = pasted => answer,
        () = tokio::time::sleep(time) => return Err(format!(
            "No sign-in arrived within {} s; run --mcp-login again.", time.as_secs()
        )),
    };
    if part(&answer, "state").as_ref() != Some(&state) {
        return Err("The sign-in came back with a different state than it was sent with; run --mcp-login again.".into());
    }
    if let Some(error) = part(&answer, "error") {
        let more = part(&answer, "error_description");
        let more = more.map_or_else(String::new, |more| format!(": {more}"));
        return Err(format!("The sign-in was refused: {error}{more}"));
    }
    let code = part(&answer, "code").unwrap_or_default();
    let issuer = part(&answer, "iss");
    let tokens = manager.exchange_code_for_token_with_issuer(&code, &state, issuer.as_deref());
    let tokens = tokens.await.map_err(|error| refused(&courier, &error))?;
    let login = Login {
        client_id,
        client_secret,
        auth_method,
        token_endpoint,
        resource: part(&asked, "resource"),
        ..Login::default()
    };
    place.save(&with_tokens(login, &json!(tokens))).await?;
    say(&format!(
        "[mcp] Signed in to \"{name}\". acp-gateway hands the agent its token from now on."
    ));
    Ok(())
}

fn is_remote(server: &McpServer) -> bool {
    server.transport != Transport::Stdio
}

fn part(url: &Url, name: &str) -> Option<String> {
    let mut parts = url.query_pairs();
    parts.find_map(|(part, value)| (part == name).then(|| value.into_owned()))
}

/// Metadata that has the SDK prove who the gateway is the way it registered:
/// of several ways a server knows, the SDK would pick one itself.
fn proving(mut metadata: AuthorizationMetadata, method: Option<&str>) -> AuthorizationMetadata {
    let method = method.filter(|method| *method == "client_secret_basic");
    let methods = json!([method.unwrap_or("client_secret_post")]);
    let name = "token_endpoint_auth_methods_supported".to_owned();
    metadata.additional_fields.insert(name, methods);
    metadata
}

fn refused(courier: &Courier, error: &AuthError) -> String {
    match courier.learned().refused {
        Some(why) => format!("The token endpoint refused: {why}"),
        None => because(error),
    }
}

/// `login` with the tokens that came. A server that lets a refresh token be used
/// again sends none.
fn with_tokens(login: Login, tokens: &Value) -> Login {
    let text = |name: &str| tokens[name].as_str().map(str::to_owned);
    let lasts = tokens["expires_in"].as_u64();
    Login {
        access_token: text("access_token").unwrap_or_default(),
        refresh_token: text("refresh_token").or(login.refresh_token),
        expires_at: lasts.map(|seconds| now().saturating_add(seconds.saturating_mul(1000))),
        ..login
    }
}

/// Waits for the browser to come back from the sign-in, and tells it that it did.
async fn browser(listener: &TcpListener, redirect: &Url) -> Url {
    // A browser also opens connections to keep them for later.
    let mut visits = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((socket, _)) => _ = visits.spawn(visit(socket, redirect.clone())),
                // There may be too many open files for now.
                Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
            },
            Some(visited) = visits.join_next() => if let Ok(Some(url)) = visited {
                return url;
            },
        }
    }
}

async fn visit(mut socket: TcpStream, redirect: Url) -> Option<Url> {
    let mut head = Vec::new();
    while !head.windows(4).any(|end| end == b"\r\n\r\n") {
        let read = socket.read_buf(&mut head).await.ok()?;
        if read == 0 || head.len() > 64 * 1024 {
            return None;
        }
    }
    let head = String::from_utf8_lossy(&head).into_owned();
    let path = head.split(' ').nth(1)?;
    let answer = redirect.join(path).ok().filter(|url| {
        let answers = part(url, "code").is_some() || part(url, "error").is_some();
        url.path() == CALLBACK && answers
    });
    let (status, text) = match answer {
        Some(_) => (
            "200 OK",
            "acp-gateway has the sign-in. You can close this tab.",
        ),
        None => ("404 Not Found", ""),
    };
    let page = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
        text.len()
    );
    // The sign-in counts also when its tab is gone.
    let _gone = socket.write_all(page.as_bytes()).await;
    let _gone = socket.shutdown().await;
    answer
}

/// Asks a server whether it lets the gateway in as it is configured, and returns
/// its challenge when it does not. Only a 401 says so: whatever else a server
/// answers, the agent may as well be handed it as it is.
async fn wants_login(
    server: &McpServer,
    client: &reqwest::Client,
) -> Result<Option<String>, String> {
    let url = server.url.clone().unwrap_or_default();
    let mut headers = headers(&server.headers)?;
    let request = if server.transport == Transport::Sse {
        headers.insert("Accept", HeaderValue::from_static("text/event-stream"));
        client.get(url)
    } else {
        let both = "application/json, text/event-stream";
        headers.insert("Accept", HeaderValue::from_static(both));
        let info = json!({ "name": "acp-gateway", "version": crate::version() });
        let hello =
            json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": info });
        client
            .post(url)
            .json(&json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": hello }))
    };
    let answer = request.headers(headers).timeout(ASKING).send().await;
    let answer = answer.map_err(|error| because(&error.without_url()))?;
    if answer.status() != reqwest::StatusCode::UNAUTHORIZED {
        return Ok(None);
    }
    let challenges = answer.headers().get_all(WWW_AUTHENTICATE).iter();
    let challenges = challenges.filter_map(|challenge| challenge.to_str().ok());
    Ok(Some(challenges.collect::<Vec<_>>().join(", ")))
}

/// Whether it is at an address of a local network, by number: who chooses what
/// a name stands for could lead the gateway elsewhere with it.
fn is_private(url: &Url) -> bool {
    match url.host() {
        Some(Host::Ipv4(ip)) => ip.is_private(),
        Some(Host::Ipv6(ip)) => ip.is_unique_local(),
        _ => false,
    }
}

/// The authorization servers that the SDK does not go to, as their addresses
/// are private ones. That is right unless the MCP server is at one itself.
fn neighbours<'a>(server: &Url, error: &'a AuthError) -> Vec<&'a str> {
    let servers = match error {
        AuthError::AuthorizationServersUnavailable {
            authorization_servers: servers,
            ..
        } if is_private(server) => servers.as_slice(),
        _ => &[],
    };
    let servers = servers.iter().map(String::as_str);
    let near = servers.filter(|url| {
        Url::parse(url).is_ok_and(|url| url.scheme().starts_with("http") && is_private(&url))
    });
    near.collect()
}

/// What a neighbour says of itself, if it goes by the name that it was given.
async fn said_by(name: &str, courier: &Courier) -> Option<AuthorizationMetadata> {
    let origin = courier::origin(name)?;
    let url = Url::parse(name).ok()?;
    let path = url.path().trim_end_matches('/');
    for place in [
        format!("{origin}/.well-known/oauth-authorization-server{path}"),
        format!("{origin}/.well-known/openid-configuration{path}"),
        format!("{origin}{path}/.well-known/openid-configuration"),
    ] {
        let Ok(place) = Url::parse(&place) else {
            continue;
        };
        let said = courier.read(place, ASKING).await.unwrap_or_default();
        let said: Option<AuthorizationMetadata> = serde_json::from_slice(&said).ok();
        let same = |issuer: &String| issuer.trim_end_matches('/') == name.trim_end_matches('/');
        if let Some(said) = said.filter(|said| said.issuer.as_ref().is_none_or(same)) {
            return Some(said);
        }
    }
    None
}

/// What went wrong, without what signs in at `url`, which the SDK may quote.
fn without_secrets(why: &str, url: &Url) -> String {
    let why = why.replace(url.as_str(), &shown(url.as_str()));
    let (user, password) = (url.username(), url.password());
    let signs_in = password.map_or_else(|| format!("{user}@"), |word| format!("{user}:{word}@"));
    if signs_in == "@" {
        return why;
    }
    why.replace(&signs_in, "")
}

/// Where an authorization server that says nothing of itself usually is asked:
/// one that the MCP server names, and that was asked what it is.
fn usual_endpoints(error: &AuthError, learned: &Learned) -> Option<AuthorizationMetadata> {
    let AuthError::AuthorizationServersUnavailable {
        authorization_servers: servers,
        ..
    } = error
    else {
        return None;
    };
    let origin = courier::origin(servers.first()?)?;
    if *learned.known.get(&origin)? {
        return None;
    }
    let mut metadata = AuthorizationMetadata::default();
    metadata.authorization_endpoint = format!("{origin}/authorize");
    metadata.token_endpoint = format!("{origin}/token");
    metadata.registration_endpoint = Some(format!("{origin}/register"));
    Some(metadata)
}

/// Headers as `.mcp.json` has them. Of those with the same name the last counts.
pub(crate) fn headers(pairs: &[(String, String)]) -> Result<HeaderMap, String> {
    let mut headers = HeaderMap::new();
    for (name, value) in pairs {
        let header = HeaderName::from_bytes(name.as_bytes());
        let header = header.map_err(|_| format!("\"{name}\" cannot be the name of a header"))?;
        // What it is stays out of this: it may be a secret.
        // One that was read from a file may still have the file's last line break.
        let value = value.trim_matches([' ', '\t', '\r', '\n']);
        let value = HeaderValue::from_bytes(value.as_bytes());
        let value = value.map_err(|_| format!("the header {name} has a line break or the like"))?;
        headers.insert(header, value);
    }
    Ok(headers)
}

/// `--mcp-logout`: forgets the login to `server`.
pub async fn sign_out(server: &McpServer) -> Result<(), String> {
    say(&sign_out_of(server, &place(server)).await?);
    Ok(())
}

async fn sign_out_of(server: &McpServer, place: &Place) -> Result<String, String> {
    let name = &server.name;
    // At AgentRQ's one URL a login an older gateway kept under the URL alone is
    // never used, but it may be this one's, and there is no other way to remove it.
    let url = server.url.as_deref().filter(|url| *url != place.key);
    let (own, older) = if server.url.is_some() {
        place.forget(url).await?
    } else {
        (false, false)
    };
    Ok(if older {
        format!(
            "[mcp] Signed out of \"{name}\". The login an older acp-gateway saved for its URL, shared by every workspace, is removed too."
        )
    } else if own {
        format!("[mcp] Signed out of \"{name}\".")
    } else {
        format!("[mcp] acp-gateway had no saved login for \"{name}\".")
    })
}

/// Why no new token was had.
#[derive(Debug, PartialEq, Eq)]
enum NoToken {
    /// Only a new sign-in helps.
    Refused(String),
    /// It may work later.
    NotNow(String),
}

/// Gets a new token for `old`, unless another gateway just did. Nothing comes
/// back when someone signed out meanwhile.
///
/// `unsaved` is the login in the file that `old` could not replace. It is used
/// up, and is set again when the new one cannot be saved either.
async fn refresh(
    place: &Place,
    old: &Login,
    unsaved: &mut Option<Login>,
) -> Result<Option<Login>, NoToken> {
    let _only_this = place.refreshing().await.map_err(NoToken::NotNow)?;
    let Some(login) = place.kept().map_err(NoToken::NotNow)? else {
        return Ok(None);
    };
    let from = if unsaved.as_ref() == Some(&login) {
        old
    } else if login.access_token != old.access_token && !runs_out(&login) {
        *unsaved = None;
        return Ok(Some(login));
    } else {
        &login
    };
    let new = exchange(from).await?;
    *unsaved = None;
    match place.replace(&login, &new).await {
        Ok(true) => Ok(Some(new)),
        // Someone signed in or out while this was under way.
        Ok(false) => Ok(place.login()),
        Err(why) => {
            say(&format!("[mcp] {why} Trying again until it works."));
            *unsaved = Some(login);
            Ok(Some(new))
        }
    }
}

async fn exchange(login: &Login) -> Result<Login, NoToken> {
    let later = |error: AuthError| NoToken::NotNow(because(&error));
    let Some(refresh_token) = &login.refresh_token else {
        return Err(NoToken::Refused("it has expired".into()));
    };
    let courier = Courier::new(Some(login.clone())).map_err(NoToken::NotNow)?;
    let courier = Arc::new(courier);
    let endpoint = &login.token_endpoint;
    let manager = AuthorizationManager::new_with_oauth_http_client(
        &**endpoint,
        Arc::<Courier>::clone(&courier),
    );
    let wrong = |error| NoToken::Refused(because(&error));
    let mut manager = manager.await.map_err(wrong)?;
    let mut metadata = AuthorizationMetadata::default();
    metadata.token_endpoint.clone_from(endpoint);
    // Nobody is sent there.
    metadata.authorization_endpoint.clone_from(endpoint);
    manager.set_metadata(proving(metadata, login.auth_method.as_deref()));
    let mut config = OAuthClientConfig::new(&login.client_id, "http://127.0.0.1/callback");
    config.client_secret.clone_from(&login.client_secret);
    manager.configure_client(config).map_err(wrong)?;
    let tokens = json!({ "access_token": login.access_token, "token_type": "Bearer", "refresh_token": refresh_token });
    let tokens =
        serde_json::from_value(tokens).map_err(|error| NoToken::Refused(error.to_string()))?;
    let held = StoredCredentials::new(login.client_id.clone(), Some(tokens), Vec::new(), None);
    let store = InMemoryCredentialStore::new();
    let held = held.with_issuer(Some(endpoint.clone()));
    store.save(held).await.map_err(later)?;
    manager.set_credential_store(store);
    match manager.refresh_token().await {
        Ok(tokens) => Ok(with_tokens(login.clone(), &json!(tokens))),
        Err(error) => {
            let why = refused(&courier, &error);
            let learned = courier.learned();
            Err(if learned.refused.is_none() || learned.passing {
                NoToken::NotNow(why)
            } else {
                NoToken::Refused(why)
            })
        }
    }
}

fn runs_out(login: &Login) -> bool {
    login
        .expires_at
        .is_some_and(|at| at <= now().saturating_add(MARGIN))
}

/// A new token for one of the servers.
#[derive(Debug, PartialEq, Eq)]
pub struct Renewed {
    /// Which of the servers.
    pub server: usize,
    /// The token; none once someone signed out.
    pub token: Option<String>,
}

/// Keeps the tokens of the servers from running out, for as long as this is kept.
#[derive(Debug)]
pub struct Renewals {
    renewed: mpsc::UnboundedReceiver<Renewed>,
    _keepers: JoinSet<()>,
}

impl Default for Renewals {
    /// Of no login at all.
    fn default() -> Self {
        Self {
            renewed: mpsc::unbounded_channel().1,
            _keepers: JoinSet::new(),
        }
    }
}

impl Renewals {
    /// The next new token.
    pub async fn next(&mut self) -> Renewed {
        match self.renewed.recv().await {
            Some(renewed) => renewed,
            // No login is kept any more.
            None => std::future::pending().await,
        }
    }
}

/// Gives each server the token of its login.
///
/// It says which of them want a login they do not have: otherwise the agent would
/// go without their tools and nobody would know why. A server with a token of its own keeps it, as does
/// `workspace`, which is `AgentRQ`'s.
pub async fn authorize(servers: &mut [McpServer], workspace: &str) -> Renewals {
    authorize_from(servers, workspace, &logins::file()).await
}

async fn authorize_from(
    servers: &mut [McpServer],
    workspace: &str,
    file: &std::path::Path,
) -> Renewals {
    let (new, renewed) = mpsc::unbounded_channel();
    let client = client();
    let each = servers.iter_mut().enumerate().map(|(index, server)| {
        let (new, client) = (new.clone(), &client);
        async move {
            let own = |(name, _): &(String, String)| name.eq_ignore_ascii_case("authorization");
            if !is_remote(server) || server.name == workspace || server.headers.iter().any(own) {
                return None;
            }
            let place = Place {
                file: file.to_owned(),
                key: logins::key(server),
            };
            let Some(login) = place.login() else {
                ask_for_login(server, &place, client.as_ref()).await;
                return None;
            };
            let mut keeper = Keeper {
                server: index,
                name: server.name.clone(),
                place,
                login,
                unsaved: None,
                again: None,
                gone: false,
                refused: None,
                given: None,
                new,
            };
            let mut wait = None;
            if runs_out(&keeper.login) {
                wait = Some(keeper.renew().await);
            }
            // Without a new one now, the agent does without until there is.
            if keeper.again.is_none() {
                keeper.given = keeper.token().map(str::to_owned);
                server.accept(keeper.given.as_deref());
            }
            server.login = Some(keeper.place.clone());
            Some(keeper.keep(wait))
        }
    });
    let keepers = join_all(each).await;
    Renewals {
        renewed,
        _keepers: keepers.into_iter().flatten().collect(),
    }
}

async fn ask_for_login(
    server: &McpServer,
    place: &Place,
    client: Result<&reqwest::Client, &String>,
) {
    let name = &server.name;
    let wants = match client {
        Ok(client) => wants_login(server, client).await,
        Err(why) => Err(why.clone()),
    };
    match wants {
        Ok(None) => {}
        Ok(Some(_)) => {
            let url = server.url.as_deref().unwrap_or_default();
            let older = if logins::read(&place.file).contains_key(url) {
                "The login an older acp-gateway saved for its URL is not used, since every workspace shares that URL. "
            } else {
                ""
            };
            say(&format!(
                "[mcp] MCP server \"{name}\" needs a login, so the agent will not get its tools. {older}Sign in once with: acp-gateway --mcp-login {name}"
            ));
        }
        Err(why) => debug(|| {
            format!(
                "[mcp] Could not reach MCP server \"{name}\" to see whether it needs a login: {why}"
            )
        }),
    }
}

/// Keeps one login from running out, and the agent from it once someone signed
/// out of it.
struct Keeper {
    server: usize,
    name: String,
    place: Place,
    login: Login,
    /// The login in the file that this one could not replace yet.
    unsaved: Option<Login>,
    /// How long until it is tried again, after it did not work.
    again: Option<Duration>,
    /// Someone signed out or has to sign in again. The file tells when they did.
    gone: bool,
    /// The login in the file that was refused.
    refused: Option<Login>,
    /// The token that the server has.
    given: Option<String>,
    new: mpsc::UnboundedSender<Renewed>,
}

impl Keeper {
    fn token(&self) -> Option<&str> {
        (!self.gone).then_some(&*self.login.access_token)
    }

    /// Gets a new token if one can be had now, and says how long to wait then.
    async fn renew(&mut self) -> Duration {
        let name = &self.name;
        let again = format!("Sign in again with: acp-gateway --mcp-login {name}");
        match refresh(&self.place, &self.login, &mut self.unsaved).await {
            Ok(Some(login)) => {
                debug(|| format!("[mcp] Refreshed the login for MCP server \"{name}\"."));
                self.login = login;
                self.again = None;
                self.gone = false;
                SETTLED
            }
            Ok(None) => {
                self.gone = true;
                LOOK
            }
            Err(NoToken::Refused(_)) if self.login.refresh_token.is_none() => {
                say(&format!(
                    "[mcp] The login for MCP server \"{name}\" has expired. {again}"
                ));
                self.over()
            }
            Err(NoToken::Refused(why)) => {
                say(&format!(
                    "[mcp] Could not refresh the login for MCP server \"{name}\" ({why}). {again}"
                ));
                self.over()
            }
            Err(NoToken::NotNow(why)) => {
                let wait = self.again.unwrap_or(AGAIN);
                if self.again.replace((wait * 2).min(AGAIN_AT_MOST)).is_none() {
                    say(&format!(
                        "[mcp] Could not refresh the login for MCP server \"{name}\" ({why}). Trying again until it works. If it does not: {again}"
                    ));
                }
                wait
            }
        }
    }

    /// Only a new sign-in helps.
    fn over(&mut self) -> Duration {
        self.refused = self.place.login();
        self.gone = true;
        LOOK
    }

    async fn keep(mut self, mut wait: Option<Duration>) {
        loop {
            let left = self.login.expires_at.unwrap_or(u64::MAX);
            let left = left.saturating_sub(now().saturating_add(MARGIN));
            // A token that never lasts must not be asked for without end.
            let left = Duration::from_millis(left).max(Duration::from_secs(1));
            tokio::time::sleep(wait.take().unwrap_or_else(|| left.min(LOOK))).await;
            if let Some(unsaved) = &self.unsaved
                && self.place.replace(unsaved, &self.login).await.is_ok()
            {
                self.unsaved = None;
            }
            match self.place.kept() {
                Ok(None) => self.gone = true,
                Ok(Some(login)) if !runs_out(&login) => {
                    self.login = login;
                    self.again = None;
                    self.gone = false;
                }
                Ok(login) if self.refused.is_some() && self.refused == login => {}
                Err(_) if self.gone => {}
                // Another sign-in may be about to run out already.
                Ok(Some(_)) if self.gone => wait = Some(self.renew().await),
                _ if runs_out(&self.login) => wait = Some(self.renew().await),
                _ => {}
            }
            if self.gone {
                wait = wait.or(Some(LOOK));
            } else if self.unsaved.is_some() {
                wait = Some(SETTLED);
            }
            let token = self.token().map(str::to_owned);
            // One that could not be renewed yet is of no use.
            if token != self.given && (token.is_none() || self.again.is_none()) {
                self.given.clone_from(&token);
                let renewed = Renewed {
                    server: self.server,
                    token,
                };
                if self.new.send(renewed).is_err() {
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
