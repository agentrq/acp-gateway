//! The MCP servers in the shape ACP hands them to an agent.
//!
//! An agent has to support servers it starts itself, over stdio. One reached by
//! HTTP or SSE goes over as it is only to an agent that says it speaks that;
//! any other may ignore it without a word, and go without the workspace's
//! tools. Such an agent is given this gateway to start instead, as a bridge.

use serde_json::{Map, Value, json};

use crate::config::{McpServer, Transport};
use crate::log::debug;

/// Makes this program a stdio server in front of the one its environment names.
pub const BRIDGE_FLAG: &str = "--mcp-bridge";
/// Where the server is.
pub const BRIDGE_URL_ENV: &str = "ACP_GATEWAY_BRIDGE_URL";
/// How it is reached: `http` or `sse`.
pub const BRIDGE_TRANSPORT_ENV: &str = "ACP_GATEWAY_BRIDGE_TRANSPORT";
/// The headers to send it, as a JSON object.
pub const BRIDGE_HEADERS_ENV: &str = "ACP_GATEWAY_BRIDGE_HEADERS";
/// The file of logins, for a server that the gateway signed in to.
pub const BRIDGE_TOKENS_ENV: &str = "ACP_GATEWAY_BRIDGE_TOKENS";
/// The login's name in that file, where it is not the URL.
pub const BRIDGE_TOKEN_KEY_ENV: &str = "ACP_GATEWAY_BRIDGE_TOKEN_KEY";
/// `0` hands every server over as it is.
pub const BRIDGING_ENV: &str = "ACP_GATEWAY_MCP_BRIDGE";

/// How servers are handed to the agent that runs.
#[derive(Clone, Debug)]
pub struct Handover {
    /// The program that is the bridge: this one.
    pub program: String,
    /// Whether servers the agent may not reach are bridged.
    pub bridging: bool,
    /// What the agent said of MCP, in its answer to `initialize`.
    pub capabilities: Value,
}

impl Handover {
    /// The servers of `.mcp.json` as the agent gets them.
    pub fn ours(&self, servers: &[McpServer]) -> Vec<Value> {
        servers
            .iter()
            .filter_map(|server| self.hand_over(server))
            .collect()
    }

    /// One of AgentRQ's own servers, under the same rule.
    pub fn theirs(&self, server: Value) -> Option<Value> {
        let text = |name: &str| server.get(name).and_then(Value::as_str);
        let transport = match text("type") {
            Some("http") => Transport::Http,
            Some("sse") => Transport::Sse,
            _ => return Some(server),
        };
        let Some(url) = text("url") else {
            return Some(server);
        };
        let headers = server
            .get("headers")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|header| {
                let part = |name: &str| header.get(name).and_then(text_of);
                Some((part("name")?, part("value")?))
            });
        let read = McpServer {
            name: server.get("name").and_then(text_of).unwrap_or_default(),
            transport,
            url: Some(url.to_owned()),
            headers: headers.collect(),
            ..McpServer::default()
        };
        self.hand_over(&read)
    }

    /// Nothing for a server the agent refuses, when it is not bridged: with it
    /// the agent may refuse the whole session.
    fn hand_over(&self, server: &McpServer) -> Option<Value> {
        let McpServer {
            name,
            transport,
            url,
            ..
        } = server;
        if *transport == Transport::Stdio {
            return Some(
                json!({ "name": name, "command": server.command, "args": server.args, "env": pairs(&server.env) }),
            );
        }
        let declared = self
            .capabilities
            .get(transport.name())
            .and_then(Value::as_bool);
        if self.bridging && declared != Some(true) {
            debug(|| {
                format!(
                    "[acp] MCP server \"{name}\" is {}, which the agent does not say it supports: offering it as a stdio server, bridged by acp-gateway.",
                    transport.name()
                )
            });
            let headers: Map<String, Value> = server
                .headers
                .iter()
                .map(|(name, value)| (name.clone(), json!(value)))
                .collect();
            let url = url.clone().unwrap_or_default();
            let mut env = vec![
                (BRIDGE_URL_ENV.to_owned(), url.clone()),
                (BRIDGE_TRANSPORT_ENV.to_owned(), transport.name().to_owned()),
                (
                    BRIDGE_HEADERS_ENV.to_owned(),
                    Value::Object(headers).to_string(),
                ),
            ];
            // The bridge looks there itself, as the token is replaced by another
            // while it runs.
            if let Some(login) = &server.login {
                let file = login.file.to_string_lossy().into_owned();
                env.push((BRIDGE_TOKENS_ENV.to_owned(), file));
                if login.key != url {
                    env.push((BRIDGE_TOKEN_KEY_ENV.to_owned(), login.key.clone()));
                }
            }
            return Some(
                json!({ "name": name, "command": self.program, "args": [BRIDGE_FLAG], "env": pairs(&env) }),
            );
        }
        match declared {
            Some(true) => {}
            Some(false) => debug(|| {
                format!(
                    "[acp] Not passing MCP server \"{name}\" to the agent: it is {}, and the agent says it does not support that transport. Passing it anyway risks the agent refusing the whole session.",
                    transport.name()
                )
            }),
            None => debug(|| {
                format!(
                    "[acp] MCP server \"{name}\" is {}, which the agent does not advertise either way: passing it and letting the agent decide.",
                    transport.name()
                )
            }),
        }
        let entry = json!({ "type": transport.name(), "name": name, "url": url, "headers": pairs(&server.headers) });
        (declared != Some(false)).then_some(entry)
    }
}

/// A value as text, also one that should have been text.
fn text_of(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(_) | Value::Bool(_) => Some(value.to_string()),
        _ => None,
    }
}

/// Names and values the way ACP lists them.
fn pairs(pairs: &[(String, String)]) -> Value {
    pairs
        .iter()
        .map(|(name, value)| json!({ "name": name, "value": value }))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn to(bridging: bool, capabilities: Value) -> Handover {
        Handover {
            program: "/gateway".into(),
            bridging,
            capabilities,
        }
    }

    fn web(transport: Transport) -> McpServer {
        McpServer {
            name: "web".into(),
            transport,
            url: Some("https://x".into()),
            headers: vec![("A".into(), "b".into())],
            ..McpServer::default()
        }
    }

    fn as_it_is(transport: &str) -> Value {
        json!({ "type": transport, "name": "web", "url": "https://x", "headers": [{ "name": "A", "value": "b" }] })
    }

    fn bridged(transport: &str) -> Value {
        json!({ "name": "web", "command": "/gateway", "args": ["--mcp-bridge"], "env": [
            { "name": "ACP_GATEWAY_BRIDGE_URL", "value": "https://x" },
            { "name": "ACP_GATEWAY_BRIDGE_TRANSPORT", "value": transport },
            { "name": "ACP_GATEWAY_BRIDGE_HEADERS", "value": r#"{"A":"b"}"# },
        ] })
    }

    #[test]
    fn a_program_goes_over_to_every_agent() {
        let files = McpServer {
            name: "files".into(),
            transport: Transport::Stdio,
            command: Some("npx".into()),
            args: vec!["-y".into()],
            env: vec![("K".into(), "v".into())],
            ..McpServer::default()
        };
        let expected = json!({ "name": "files", "command": "npx", "args": ["-y"], "env": [{ "name": "K", "value": "v" }] });
        for bridging in [true, false] {
            assert_eq!(
                to(bridging, Value::Null).ours(std::slice::from_ref(&files)),
                std::slice::from_ref(&expected)
            );
        }
    }

    #[test]
    fn a_server_is_bridged_unless_the_agent_says_it_reaches_it() {
        let servers = [web(Transport::Http), web(Transport::Sse)];
        assert_eq!(
            to(true, json!({ "http": true })).ours(&servers),
            [as_it_is("http"), bridged("sse")]
        );
        for silent in [Value::Null, json!({ "http": false, "sse": "yes" })] {
            assert_eq!(
                to(true, silent).ours(&servers),
                [bridged("http"), bridged("sse")]
            );
        }
    }

    #[test]
    fn a_bridge_is_told_where_the_login_is() {
        let login = |key: &str| crate::logins::Place {
            file: "/logins".into(),
            key: key.into(),
        };
        for (key, told) in [
            ("https://x", vec![("ACP_GATEWAY_BRIDGE_TOKENS", "/logins")]),
            (
                "[\"https://x\"]",
                vec![
                    ("ACP_GATEWAY_BRIDGE_TOKENS", "/logins"),
                    ("ACP_GATEWAY_BRIDGE_TOKEN_KEY", "[\"https://x\"]"),
                ],
            ),
        ] {
            let server = McpServer {
                login: Some(login(key)),
                ..web(Transport::Http)
            };
            let bridged = to(true, Value::Null).ours(&[server]);
            let env = bridged[0]["env"].as_array().unwrap()[3..].to_vec();
            let told = told
                .iter()
                .map(|(name, value)| json!({ "name": name, "value": value }));
            assert_eq!(env, told.collect::<Vec<_>>());
        }
    }

    #[test]
    fn without_bridging_only_a_refused_server_stays_behind() {
        let servers = [web(Transport::Http), web(Transport::Sse)];
        assert_eq!(
            to(false, json!({ "http": false })).ours(&servers),
            [as_it_is("sse")]
        );
    }

    #[test]
    fn agentrqs_own_servers_follow_the_same_rule() {
        let bridge = to(true, json!({ "sse": true }));
        assert_eq!(bridge.theirs(as_it_is("http")), Some(bridged("http")));
        assert_eq!(bridge.theirs(as_it_is("sse")), Some(as_it_is("sse")));
        let refused = to(false, json!({ "http": false }));
        assert_eq!(refused.theirs(as_it_is("http")), None);
        for other in [
            json!({ "name": "files", "command": "x" }),
            json!({ "type": "http" }),
            json!(null),
        ] {
            assert_eq!(bridge.theirs(other.clone()), Some(other));
        }
        let bare = bridge
            .theirs(json!({ "type": "http", "url": "u", "headers": [{ "name": "A" }, { "name": "B", "value": {} }, 1] }))
            .unwrap();
        assert_eq!(
            (&bare["name"], &bare["env"][2]["value"]),
            (&json!(""), &json!("{}"))
        );
        let numbers = json!({ "type": "http", "url": "u", "name": 1, "headers": [{ "name": "A", "value": 2 }] });
        let numbers = bridge.theirs(numbers).unwrap();
        assert_eq!(
            (&numbers["name"], &numbers["env"][2]["value"]),
            (&json!("1"), &json!(r#"{"A":"2"}"#))
        );
    }
}
