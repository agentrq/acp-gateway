//! Carries what the MCP SDK asks authorization servers, over the gateway's own
//! HTTPS, and reads their answers as generously as the gateway always has.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use rmcp::transport::auth::{
    OAuthHttpClient, OAuthHttpClientError, OAuthHttpClientFuture, OAuthHttpRequest,
};
use serde_json::{Map, Value, json};
use tokio_tungstenite::tungstenite::http;
use url::{Url, form_urlencoded};

use crate::http::{because, client, client_within_host};
use crate::log::{one_line, shorten};
use crate::logins::{Login, whole};

/// No answer of an authorization server is longer.
const MAX_ANSWER: usize = 1024 * 1024;
/// What some write before UTF-8.
const BOM: &[u8] = "\u{feff}".as_bytes();

/// What was learned on the way, which the SDK does not tell.
#[derive(Clone, Debug, Default)]
pub(crate) struct Learned {
    /// How the gateway is to prove who it is, from its registration.
    pub auth_method: Option<String>,
    /// What was said with the last refusal.
    pub refused: Option<String>,
    /// Whether the same may be asked again after it.
    pub passing: bool,
    /// The authorization servers that were asked what they are, and whether
    /// they said so.
    pub known: HashMap<String, bool>,
}

pub(crate) struct Courier {
    follow: reqwest::Client,
    within: reqwest::Client,
    /// The login that is renewed, which says what tokens are asked for.
    renewed: Option<Login>,
    learned: Mutex<Learned>,
}

impl Courier {
    pub(crate) fn new(renewed: Option<Login>) -> Result<Self, String> {
        Ok(Self {
            follow: client()?,
            within: client_within_host()?,
            renewed,
            learned: Mutex::default(),
        })
    }

    pub(crate) fn learned(&self) -> Learned {
        let learned = self.learned.lock();
        learned.unwrap_or_else(PoisonError::into_inner).clone()
    }

    fn learn(&self, learn: impl FnOnce(&mut Learned)) {
        learn(&mut self.learned.lock().unwrap_or_else(PoisonError::into_inner));
    }

    /// What is at `url`, if it is there and on that same host.
    pub(crate) async fn read(&self, url: Url, time: Duration) -> Option<Vec<u8>> {
        let request = self.within.get(url).timeout(time);
        let request = request.header(http::header::ACCEPT, "application/json");
        let answer = request.send().await.ok()?;
        if !answer.status().is_success() {
            return None;
        }
        body_of(answer).await.ok()
    }

    async fn carry(
        &self,
        request: OAuthHttpRequest,
    ) -> Result<http::Response<Vec<u8>>, OAuthHttpClientError> {
        let asks = What::of(&request.request);
        let client = if asks == What::Metadata {
            &self.follow
        } else {
            &self.within
        };
        let about = about(request.request.uri());
        let timeout = request.timeout;
        let mut request = request.request;
        if let (What::Token, Some(login)) = (asks, &self.renewed) {
            *request.body_mut() = with_resource(request.body(), login.resource.as_deref());
            // It has another length now.
            request.headers_mut().remove(http::header::CONTENT_LENGTH);
        }
        request
            .headers_mut()
            .entry(http::header::ACCEPT)
            .or_insert(http::HeaderValue::from_static("application/json"));
        let mut request = reqwest::Request::try_from(request)?;
        *request.timeout_mut() = timeout;
        // An address may hold what signs in.
        let failed = |error: reqwest::Error| because(&error.without_url());
        let answer = client.execute(request).await.map_err(failed)?;
        let mut status = answer.status();
        let mut headers = answer.headers().clone();
        let mut body = body_of(answer).await?;
        if asks == What::Metadata {
            // It is somewhere else then: the SDK would look no further after some.
            if !status.is_success() {
                status = http::StatusCode::NOT_FOUND;
            }
            if let Some(server) = about {
                let said: Map<String, Value> = serde_json::from_slice(&body).unwrap_or_default();
                let told = status.is_success() && said.contains_key("authorization_endpoint");
                self.learn(|learned| *learned.known.entry(server).or_default() |= told);
            }
        } else {
            let said: Map<String, Value> = serde_json::from_slice(&body).unwrap_or_default();
            let text = |name: &str| said.get(name).and_then(Value::as_str);
            let mut accepted = false;
            let wanted = if asks == What::Token {
                "access_token"
            } else {
                "client_id"
            };
            if !status.is_success() || text(wanted).is_none() {
                let refusal = refusal(status.as_u16(), text("error"), text("error_description"));
                // One that names no error may not be from there: a Wi-Fi's own
                // sign-in page, say, or a proxy's.
                let passing = status.is_server_error()
                    || [408, 429].contains(&status.as_u16())
                    || text("error").is_none();
                self.learn(|learned| {
                    learned.refused = Some(refusal);
                    learned.passing = passing;
                });
                // Some refuse with a 200.
                if status.is_success() {
                    status = http::StatusCode::BAD_REQUEST;
                }
            } else if asks == What::Token {
                body = plain_tokens(&said).to_string().into_bytes();
                accepted = true;
            } else {
                let method = text("token_endpoint_auth_method").map(str::to_owned);
                let (id, secret) = (text("client_id"), text("client_secret"));
                // The rest is what the gateway said itself, which not all repeat.
                let client =
                    json!({ "client_id": id, "client_secret": secret, "redirect_uris": [] });
                body = client.to_string().into_bytes();
                self.learn(|learned| learned.auth_method = method);
                accepted = true;
            }
            if accepted {
                // The SDK takes no other kind, whatever is in it.
                let json = http::HeaderValue::from_static("application/json");
                headers.insert(http::header::CONTENT_TYPE, json);
                status = http::StatusCode::OK;
            }
        }
        let mut carried = http::Response::new(body);
        *carried.status_mut() = status;
        *carried.headers_mut() = headers;
        Ok(carried)
    }
}

impl OAuthHttpClient for Courier {
    fn execute(&self, request: OAuthHttpRequest) -> OAuthHttpClientFuture<'_> {
        Box::pin(self.carry(request))
    }
}

/// What an answer says, unless it is too long to be one.
async fn body_of(mut answer: reqwest::Response) -> Result<Vec<u8>, String> {
    let mut body = Vec::new();
    // An address may hold what signs in.
    let failed = |error: reqwest::Error| because(&error.without_url());
    while let Some(chunk) = answer.chunk().await.map_err(failed)? {
        if body.len() + chunk.len() > MAX_ANSWER {
            return Err("the answer is too long".into());
        }
        body.extend_from_slice(&chunk);
    }
    if body.starts_with(BOM) {
        body.drain(..BOM.len());
    }
    Ok(body)
}

/// What a request is for, which only its form tells.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum What {
    Metadata,
    Registration,
    Token,
}

impl What {
    fn of(request: &http::Request<Vec<u8>>) -> Self {
        let form = request.headers().get(http::header::CONTENT_TYPE);
        let form = form.and_then(|form| form.to_str().ok());
        if request.method() != http::Method::POST {
            Self::Metadata
        } else if form.is_some_and(|form| form.starts_with("application/json")) {
            Self::Registration
        } else {
            Self::Token
        }
    }
}

/// The authorization server that is asked what it is, if that is the question.
fn about(asked: &http::Uri) -> Option<String> {
    let known = ["oauth-authorization-server", "openid-configuration"];
    known.iter().find(|name| asked.path().contains(*name))?;
    origin(&asked.to_string())
}

/// The part of an address that names the server.
pub(crate) fn origin(url: &str) -> Option<String> {
    Some(Url::parse(url).ok()?.origin().ascii_serialization())
}

/// A refusal in a sentence. What else the answer holds is not for a terminal.
fn refusal(status: u16, error: Option<&str>, description: Option<&str>) -> String {
    let mut text = status.to_string();
    for (before, part) in [(" ", error), (": ", description)] {
        if let Some(part) = part {
            text.push_str(before);
            text.push_str(&shorten(&one_line(part), 300));
        }
    }
    text
}

/// A form that asks for `resource`, exactly as it is written. The SDK knows
/// only addresses, and gives one without a path a slash.
fn with_resource(form: &[u8], resource: Option<&str>) -> Vec<u8> {
    let others = form_urlencoded::parse(form).filter(|(name, _)| name != "resource");
    let mut form = form_urlencoded::Serializer::new(String::new());
    form.extend_pairs(others);
    if let Some(resource) = resource {
        form.append_pair("resource", resource);
    }
    form.finish().into_bytes()
}

/// Tokens as the SDK reads them. Some servers leave out what kind they are, or
/// add something that is not what it should be.
fn plain_tokens(said: &Map<String, Value>) -> Value {
    let mut tokens = json!({ "access_token": said["access_token"], "token_type": "Bearer" });
    for name in ["refresh_token", "scope"] {
        let text = said.get(name).and_then(Value::as_str);
        if let Some(text) = text.filter(|text| !text.is_empty()) {
            tokens[name] = json!(text);
        }
    }
    if let Some(seconds) = said.get("expires_in").and_then(whole) {
        tokens["expires_in"] = json!(seconds);
    }
    tokens
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refusal_is_told_on_one_line() {
        let told = refusal(400, Some("invalid_grant"), Some("it is\nover"));
        assert_eq!(told, "400 invalid_grant: it is over");
        assert_eq!(refusal(500, None, None), "500");
    }

    #[test]
    fn the_resource_is_asked_for_as_it_is_written() {
        let form = b"a=1%202&resource=https%3A%2F%2Fx%2F";
        let with = |resource| String::from_utf8(with_resource(form, resource)).unwrap();
        assert_eq!(with(Some("https://x")), "a=1+2&resource=https%3A%2F%2Fx");
        assert_eq!(with(None), "a=1+2");
    }

    #[test]
    fn tokens_are_read_generously() {
        let read = |said: Value| plain_tokens(said.as_object().unwrap());
        assert_eq!(
            read(
                json!({ "access_token": "a", "expires_in": 3599.5, "refresh_token": "r", "scope": "s", "x": 1 })
            ),
            json!({ "access_token": "a", "token_type": "Bearer", "expires_in": 3599, "refresh_token": "r", "scope": "s" })
        );
        assert_eq!(
            read(
                json!({ "access_token": "a", "token_type": 1, "expires_in": "soon", "refresh_token": "", "scope": [] })
            ),
            json!({ "access_token": "a", "token_type": "Bearer" })
        );
    }

    #[tokio::test]
    async fn what_a_server_says_is_read_up_to_a_length() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let answers = [
            ("200 OK", "\u{feff}{}".to_owned()),
            ("200 OK", "x".repeat(MAX_ANSWER)),
            ("200 OK", "x".repeat(MAX_ANSWER + 1)),
            ("404 Not Found", "{}".to_owned()),
        ];
        tokio::spawn(async move {
            for (status, body) in answers {
                let (mut socket, _) = listener.accept().await.unwrap();
                let _asked = socket.read(&mut [0; 4096]).await.unwrap();
                let length = body.len();
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n"
                );
                let _gone = socket.write_all((head + &body).as_bytes()).await;
            }
        });
        let courier = Courier::new(None).unwrap();
        let mut read = Vec::new();
        for _ in 0..4 {
            let said = courier.read(url.clone(), Duration::from_secs(5)).await;
            read.push(said.map(|said| said.len()));
        }
        assert_eq!(read, [Some(2), Some(MAX_ANSWER), None, None]);
    }
}
