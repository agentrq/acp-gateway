//! Where AgentRQ is, how the gateway introduces itself there, and when it
//! tries again.

use std::fmt::Write as _;
use std::time::Duration;

use url::Url;

use crate::config::McpServer;
use crate::log::{one_line, shorten};

/// Where agentrqd names the session it started this gateway as. The agent does
/// not inherit it: a gateway it starts is not that session.
pub const MACHINE_SESSION_ENV: &str = "AGENTRQ_MACHINE_SESSION";

/// As much of an answer's body as a log line needs: a proxy answers a page.
const BODY_SHOWN: usize = 200;

/// As much of an agent's name as AgentRQ takes.
const AGENT_NAME_MAX: usize = 128;

/// Where the bridge connects: AgentRQ's ACP endpoint, on the host `.mcp.json`
/// names, or what `--acp-url` says, which may be written as a web address.
pub fn endpoint(mcp_url: &str, given: Option<&str>) -> Option<String> {
    let mut url = Url::parse(given.unwrap_or(mcp_url)).ok()?;
    let scheme = match url.scheme() {
        "ws" | "http" => "ws",
        "wss" | "https" => "wss",
        _ => return None,
    };
    url.set_scheme(scheme).ok()?;
    // AgentRQ takes only the token.
    url.set_username("").ok()?;
    url.set_password(None).ok()?;
    if given.is_some() {
        return Some(url.into());
    }
    url.set_path("/api/acp/v1");
    url.set_query(None);
    url.set_fragment(None);
    Some(url.into())
}

/// An address as a message may show it: where it leads, without what may sign
/// someone in. A password with a character of its own in it, such as a slash,
/// makes another address of it: an @ that is left over says that nobody knows
/// what is what.
pub fn shown(address: &str) -> String {
    let mut read = Url::parse(address).ok();
    if let Some(url) = &mut read {
        // It fails only for an address that can have neither.
        let _ = url.set_username("");
        let _ = url.set_password(None);
    }
    let whole = read.as_ref().map_or(address, Url::as_str);
    let hostless = read.as_ref().is_some_and(|url| !url.has_host());
    if hostless || whole.contains('@') {
        return "the configured address".into();
    }
    whole.split(['?', '#']).next().unwrap_or_default().into()
}

/// The same endpoint over plain HTTP, to ask before connecting.
pub fn preflight_url(endpoint: &str) -> String {
    match endpoint.split_once(':') {
        Some((scheme, rest)) if scheme.eq_ignore_ascii_case("wss") => format!("https:{rest}"),
        Some((scheme, rest)) if scheme.eq_ignore_ascii_case("ws") => format!("http:{rest}"),
        _ => endpoint.to_owned(),
    }
}

/// The workspace's token, from the URL's `?token=`, as agentrqd writes it, or a header.
pub fn token(server: &McpServer) -> Option<String> {
    let url = server.url.as_deref().and_then(|url| Url::parse(url).ok());
    let in_url = url.and_then(|url| {
        url.query_pairs()
            .find(|(name, _)| name == "token")
            .map(|(_, token)| token.into_owned())
    });
    let in_header = || {
        let (_, value) = server
            .headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))?;
        value.strip_prefix("Bearer ").map(str::to_owned)
    };
    let given = |token: &String| !token.is_empty();
    in_url.filter(given).or_else(in_header).filter(given)
}

/// What the gateway tells AgentRQ about itself and its agent as it connects.
#[derive(Clone, Debug, Default)]
pub struct Introduction {
    /// The workspace's token.
    pub token: String,
    /// The gateway's version.
    pub version: String,
    /// The directory the agent works in.
    pub cwd: String,
    /// The machine, as [`node_platform`] names it.
    pub platform: String,
    /// The agent's registry id, or its program.
    pub agent: Option<String>,
    /// The model each session is to use.
    pub model: Option<String>,
    /// The reasoning effort.
    pub effort: Option<String>,
    /// The mode AgentRQ sets on each new session.
    pub mode: Option<String>,
    /// Minutes a permission waits for a human.
    pub permission_timeout_minutes: u64,
    /// The sign-in method to use.
    pub auth_method: Option<String>,
    /// One agent process's name, so that AgentRQ can tell a kept agent from a new one.
    pub agent_instance: Option<String>,
    /// The session agentrqd started this gateway as.
    pub machine_session: Option<String>,
    /// The connection to resume, and how many of its frames were received.
    pub resume: Option<(String, u64)>,
}

impl Introduction {
    /// The headers of the WebSocket's upgrade request.
    pub fn headers(&self) -> Vec<(&'static str, String)> {
        let some = |value: &Option<String>| value.clone().filter(|value| !value.is_empty());
        let mut headers = vec![
            ("Authorization", format!("Bearer {}", self.token)),
            ("X-AgentRQ-Bridge-Version", self.version.clone()),
            ("X-AgentRQ-Cwd", header_safe(&self.cwd)),
            ("X-AgentRQ-Platform", self.platform.clone()),
            (
                "X-AgentRQ-Permission-Timeout",
                self.permission_timeout_minutes.to_string(),
            ),
        ];
        let optional = [
            ("X-AgentRQ-Agent", some(&self.agent).and_then(agent_name)),
            ("X-AgentRQ-Agent-Model", some(&self.model)),
            ("X-AgentRQ-Agent-Effort", some(&self.effort)),
            ("X-AgentRQ-Agent-Mode", some(&self.mode)),
            ("X-AgentRQ-Auth-Method", some(&self.auth_method)),
            ("X-AgentRQ-Agent-Instance", some(&self.agent_instance)),
            ("X-AgentRQ-Machine-Session", some(&self.machine_session)),
            (
                "X-AgentRQ-Resume",
                self.resume
                    .as_ref()
                    .map(|(connection, received)| format!("{connection}:{received}")),
            ),
        ];
        headers.extend(
            optional
                .into_iter()
                .filter_map(|(name, value)| Some((name, value?))),
        );
        headers
    }
}

/// A path as a header can carry it: everything outside printable ASCII
/// percent-encoded, and `%` itself. An ASCII path stays as it is, and another
/// still starts the way it did, so it still reads as absolute.
pub fn header_safe(path: &str) -> String {
    let mut safe = String::with_capacity(path.len());
    for byte in path.bytes() {
        if matches!(byte, b' '..=b'~') && byte != b'%' {
            safe.push(byte.into());
        } else {
            // Writing to a string does not fail.
            let _ = write!(safe, "%{byte:02X}");
        }
    }
    safe
}

/// An agent's name as a header can carry it; nothing when that is too long for
/// AgentRQ, which only shows it. Plain ASCII stays as it is, `%` included.
fn agent_name(name: String) -> Option<String> {
    let plain = name.bytes().all(|byte| matches!(byte, b' '..=b'~'));
    let name = if plain { name } else { header_safe(&name) };
    Some(name).filter(|name| name.len() <= AGENT_NAME_MAX)
}

/// A system and processor as Node names them, which is how AgentRQ knows them.
pub fn node_platform(os: &str, arch: &str) -> String {
    let os = match os {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    };
    let arch = match arch {
        "aarch64" => "arm64",
        "x86_64" => "x64",
        other => other,
    };
    format!("{os}/{arch}")
}

/// What AgentRQ's answer to the first question says about connecting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// It offers the upgrade.
    Ok,
    /// It refuses this gateway and will go on refusing it: why, and what to do.
    Never(String, &'static str),
    /// It says the token has no access: why, and what to do. A deleted
    /// workspace is answered so, but so is a lookup that failed in a server
    /// that is starting, so this counts only once it has lasted.
    Unsure(String, &'static str),
    /// Anything else: a server or a proxy that is down, busy, or not there yet.
    Later(String),
}

/// Reads the answer `url` gave.
pub fn verdict(url: &str, status: u16, authenticate: &str, body: &str) -> Verdict {
    let shown = one_line(body);
    let said = if shown.is_empty() {
        String::new()
    } else {
        format!(": {}", shorten(&shown, BODY_SHOWN))
    };
    // AgentRQ's own refusals are told by their words: a proxy, a firewall or a
    // locked licence answers 401 or 403 too, and those pass.
    let refused = format!("AgentRQ refused the workspace token (HTTP {status}){said}");
    match status {
        426 => Verdict::Ok,
        401 if authenticate.contains(r#"realm="agentrq""#)
            || shown == "not a workspace access token" =>
        {
            Verdict::Never(refused, "put the workspace's current token in .mcp.json")
        }
        403 if shown == "workspace is archived" => {
            Verdict::Never(refused, "unarchive the workspace")
        }
        403 if shown.contains("from another region") => Verdict::Never(
            refused,
            "point .mcp.json (or --acp-url) at the URL it names",
        ),
        403 if shown == "no access to this workspace" => Verdict::Unsure(
            refused,
            "check that the workspace exists and that .mcp.json has its current token",
        ),
        404 => Verdict::Later(format!(
            "{url} answers HTTP 404: this AgentRQ server does not offer ACP v1 (update the server), or a proxy has no server to send to yet"
        )),
        _ => {
            // A sign-in wall, a locked licence or a rate limit is not about the upgrade.
            let about_upgrade =
                status < 500 && !matches!(status, 300..=399 | 401 | 403 | 407 | 429);
            let hint = if about_upgrade {
                ". A proxy in front of AgentRQ must pass Upgrade for /api/acp/"
            } else {
                ""
            };
            Verdict::Later(format!(
                "{url} answers HTTP {status} instead of offering a WebSocket upgrade{said}{hint}"
            ))
        }
    }
}

/// How long to wait before connecting again: one second doubling to half a
/// minute, a fifth more or less by `random` (from 0 to 1), so that many bridges
/// do not reconnect in step.
pub fn backoff(attempt: u32, random: f64) -> Duration {
    doubling(Duration::from_secs(1), attempt, Duration::from_secs(30)).mul_f64(0.8 + 0.4 * random)
}

/// How long to wait before starting an agent again that exited: two seconds
/// doubling to a minute.
pub fn respawn_delay(recent_exits: usize) -> Duration {
    let attempt = recent_exits
        .saturating_sub(1)
        .try_into()
        .unwrap_or(u32::MAX);
    doubling(Duration::from_secs(2), attempt, Duration::from_secs(60))
}

fn doubling(first: Duration, times: u32, most: Duration) -> Duration {
    first.saturating_mul(2_u32.saturating_pow(times)).min(most)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(url: Option<&str>, headers: &[(&str, &str)]) -> McpServer {
        McpServer {
            url: url.map(str::to_owned),
            headers: headers
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect(),
            ..McpServer::default()
        }
    }

    #[test]
    fn an_address_is_shown_without_what_signs_in() {
        let unsure = "the configured address";
        for (url, expected) in [
            ("https://w.example:8443/mcp", "https://w.example:8443/mcp"),
            (
                "https://me:pw@w.example/mcp?token=secret#x",
                "https://w.example/mcp",
            ),
            (
                "htps://me:pw@w.example/mcp?token=secret",
                "htps://w.example/mcp",
            ),
            ("w.example/mcp?token=secret\nmore", "w.example/mcp"),
            ("no url", "no url"),
            ("", ""),
            // Nothing tells where the password ends.
            ("https://w.example/a@b", unsure),
            ("https://me:123#w@w.example/mcp", unsure),
            ("https://me:12/3@w.example", unsure),
            ("https://to?ken@w.example", unsure),
            ("mailto:me", unsure),
            ("https://me:p/w@w.example", unsure),
            ("https://me:p#w@w.example", unsure),
            ("https://me:p?w@w.example", unsure),
            ("me:pw@w.example", unsure),
            ("//me:pw@w.example", unsure),
        ] {
            assert_eq!(shown(url), expected);
        }
    }

    #[test]
    fn the_endpoint_is_on_the_workspaces_host() {
        for (mcp, acp) in [
            (
                "https://w.agentrq.com/mcp?token=t#x",
                "wss://w.agentrq.com/api/acp/v1",
            ),
            ("https://host/mcp/workspace", "wss://host/api/acp/v1"),
            ("http://localhost:8080/", "ws://localhost:8080/api/acp/v1"),
            ("https://me:pw@h/mcp", "wss://h/api/acp/v1"),
        ] {
            assert_eq!(endpoint(mcp, None).as_deref(), Some(acp));
        }
        for (given, acp) in [
            ("https://h/api?a", Some("wss://h/api?a")),
            ("http://h:1/x", Some("ws://h:1/x")),
            ("https://me:pw@h/x?y", Some("wss://h/x?y")),
            ("localhost:8080", None),
            ("ftp://h/", None),
        ] {
            assert_eq!(endpoint("", Some(given)).as_deref(), acp);
        }
        assert_eq!(
            endpoint("", Some("wss://x/y?z")).as_deref(),
            Some("wss://x/y?z")
        );
        assert_eq!(
            (
                endpoint("https://h", Some("no url")),
                endpoint("no url", None),
                endpoint("mailto:a", None)
            ),
            (None, None, None)
        );
    }

    #[test]
    fn the_question_goes_to_the_same_place() {
        for (endpoint, http) in [
            ("wss://h/api/acp/v1", "https://h/api/acp/v1"),
            ("WS://h:1/x", "http://h:1/x"),
            ("https://h/", "https://h/"),
            ("odd", "odd"),
        ] {
            assert_eq!(preflight_url(endpoint), http);
        }
    }

    #[test]
    fn the_token_is_in_the_url_or_in_a_header() {
        let bearer = [("authorization", "Bearer h")];
        assert_eq!(
            token(&server(Some("https://h/?a=b&token=a%2Bb"), &bearer)).as_deref(),
            Some("a+b")
        );
        assert_eq!(
            token(&server(Some("https://h/?token="), &bearer)).as_deref(),
            Some("h")
        );
        assert_eq!(
            token(&server(Some("no url"), &[("Authorization", "Basic h")])),
            None
        );
        assert_eq!(token(&server(None, &[("Authorization", "Bearer ")])), None);
        assert_eq!(token(&server(None, &[])), None);
    }

    #[test]
    fn only_what_is_known_is_told() {
        let mut introduction = Introduction {
            token: "t".into(),
            version: "1.2.3".into(),
            cwd: "/é".into(),
            platform: "linux/arm64".into(),
            permission_timeout_minutes: 30,
            model: Some(String::new()),
            ..Introduction::default()
        };
        let mut expected = vec![
            ("Authorization", "Bearer t".to_owned()),
            ("X-AgentRQ-Bridge-Version", "1.2.3".into()),
            ("X-AgentRQ-Cwd", "/%C3%A9".into()),
            ("X-AgentRQ-Platform", "linux/arm64".into()),
            ("X-AgentRQ-Permission-Timeout", "30".into()),
        ];
        assert_eq!(introduction.headers(), expected);

        let some = |text: &str| Some(text.to_owned());
        introduction.agent = some("codex");
        introduction.model = some("m");
        introduction.effort = some("high");
        introduction.mode = some("plan");
        introduction.auth_method = some("key");
        introduction.agent_instance = some("i");
        introduction.machine_session = some("7");
        introduction.resume = Some(("c".into(), 5));
        expected.extend([
            ("X-AgentRQ-Agent", "codex".into()),
            ("X-AgentRQ-Agent-Model", "m".into()),
            ("X-AgentRQ-Agent-Effort", "high".into()),
            ("X-AgentRQ-Agent-Mode", "plan".into()),
            ("X-AgentRQ-Auth-Method", "key".into()),
            ("X-AgentRQ-Agent-Instance", "i".into()),
            ("X-AgentRQ-Machine-Session", "7".into()),
            ("X-AgentRQ-Resume", "c:5".into()),
        ]);
        assert_eq!(introduction.headers(), expected);
    }

    #[test]
    fn an_agents_name_can_be_in_any_script() {
        let name = |name: &str| agent_name(name.to_owned());
        assert_eq!(
            name("ajan-日本").as_deref(),
            Some("ajan-%E6%97%A5%E6%9C%AC")
        );
        assert_eq!(name("100%").as_deref(), Some("100%"));
        assert_eq!(name(&"日".repeat(14)).unwrap().len(), 126);
        assert_eq!(name(&"日".repeat(15)), None, "AgentRQ would refuse it");
    }

    #[test]
    fn a_workspace_can_be_named_by_its_socket() {
        let at = |url| endpoint(url, None);
        assert_eq!(
            at("wss://w.h/mcp?token=t").as_deref(),
            Some("wss://w.h/api/acp/v1")
        );
        assert_eq!(at("ws://h:1/mcp").as_deref(), Some("ws://h:1/api/acp/v1"));
        assert_eq!(at("ftp://h/mcp"), None);
    }

    #[test]
    fn a_path_fits_in_a_header() {
        for plain in ["/home/me/my code", r"C:\Users\me (x)~"] {
            assert_eq!(header_safe(plain), plain);
        }
        assert_eq!(header_safe("/a/日 100%\n"), "/a/%E6%97%A5 100%25%0A");
    }

    #[test]
    fn machines_are_named_as_node_names_them() {
        for (os, arch, name) in [
            ("macos", "aarch64", "darwin/arm64"),
            ("windows", "x86_64", "win32/x64"),
            ("linux", "x86_64", "linux/x64"),
            ("freebsd", "riscv64", "freebsd/riscv64"),
        ] {
            assert_eq!(node_platform(os, arch), name);
        }
    }

    fn judged(status: u16, body: &str, authenticate: &str) -> Verdict {
        verdict("https://h/api/acp/v1", status, authenticate, body)
    }

    #[test]
    fn only_agentrqs_own_refusal_is_for_good() {
        assert_eq!(
            judged(426, "this endpoint only speaks WebSocket", ""),
            Verdict::Ok
        );
        for (status, body, authenticate) in [
            (401, "not a workspace access token\n", ""),
            (
                401,
                "a workspace access token is required",
                r#"Bearer realm="agentrq""#,
            ),
            (403, "workspace is archived", ""),
            (
                403,
                "wrong region: this token is from another region (eu): use https://x",
                "",
            ),
        ] {
            assert!(
                matches!(judged(status, body, authenticate), Verdict::Never(..)),
                "{body}"
            );
        }
        assert!(matches!(
            judged(403, "no access to this workspace", ""),
            Verdict::Unsure(..)
        ));
        for (status, body, authenticate) in [
            (
                401,
                "<html>Authorization Required</html>",
                r#"Basic realm="proxy""#,
            ),
            (
                403,
                r#"{"error":{"message":"This server's license has expired."}}"#,
                "",
            ),
            (400, "workspace is archived", ""),
        ] {
            assert!(
                matches!(judged(status, body, authenticate), Verdict::Later(_)),
                "{body}"
            );
        }
    }

    #[test]
    fn what_passes_is_described_for_a_log() {
        let later = |status, body: &str| {
            let verdict = format!("{:?}", judged(status, body, ""));
            let message = verdict.strip_prefix("Later(\"").unwrap();
            message.strip_suffix("\")").unwrap().to_owned()
        };
        for status in [200, 400, 408, 421] {
            assert!(later(status, "").ends_with(
                "WebSocket upgrade. A proxy in front of AgentRQ must pass Upgrade for /api/acp/"
            ));
        }
        for status in [301, 302, 401, 403, 407, 429, 500, 502, 503, 504] {
            assert!(later(status, "no").ends_with(&format!(
                "HTTP {status} instead of offering a WebSocket upgrade: no"
            )));
        }
        assert!(later(404, "").contains("does not offer ACP v1"));
        let page = later(502, &format!("<html>\n  <body>{}</body>", "x".repeat(1000)));
        assert!(
            page.contains(": <html> <body>xxx") && page.ends_with("x…") && page.len() < 300,
            "{page}"
        );
    }

    #[test]
    fn it_waits_longer_each_time() {
        let backoffs = [0, 1, 2, 4, 5, 9, 400].map(|attempt| backoff(attempt, 0.5).as_millis());
        assert_eq!(backoffs, [1000, 2000, 4000, 16_000, 30_000, 30_000, 30_000]);
        assert_eq!(
            (backoff(0, 0.0).as_millis(), backoff(0, 1.0).as_millis()),
            (800, 1200)
        );
        assert_eq!(
            [0, 1, 2, 3, 6, 99].map(|exits| respawn_delay(exits).as_secs()),
            [2, 2, 4, 8, 60, 60]
        );
    }
}
