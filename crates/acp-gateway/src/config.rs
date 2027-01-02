//! The MCP servers of `.mcp.json`, and the AgentRQ workspace among them.
//!
//! The file is looked for from the working directory upwards. `--mcp-json`
//! names one outright, for a gateway run from outside its workspace.

use std::path::{Component, Path, PathBuf};

use serde_json::{Map, Value};

use crate::json;
use crate::log::{debug, say};
use crate::logins::Place;

/// How a server is reached.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Transport {
    /// MCP's streamable HTTP.
    #[default]
    Http,
    /// The older transport, over server-sent events.
    Sse,
    /// A program to start.
    Stdio,
}

impl Transport {
    /// Its name in `.mcp.json` and in ACP.
    pub fn name(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Sse => "sse",
            Self::Stdio => "stdio",
        }
    }
}

/// An MCP server of `.mcp.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct McpServer {
    /// Its name in the file.
    pub name: String,
    /// How it is reached.
    pub transport: Transport,
    /// Where it is, for `http` and `sse`.
    pub url: Option<String>,
    /// The program, for `stdio`.
    pub command: Option<String>,
    /// The program's arguments.
    pub args: Vec<String>,
    /// The program's environment, on top of the agent's.
    pub env: Vec<(String, String)>,
    /// What is sent with every request.
    pub headers: Vec<(String, String)>,
    /// The file it is from, by its real path: a login saved for it is found by this.
    pub source: PathBuf,
    /// Where the login is kept whose token is among the headers.
    pub login: Option<Place>,
}

impl McpServer {
    /// Has the server sent this token from now on, or none.
    pub fn accept(&mut self, token: Option<&str>) {
        let is_it = |name: &str| name.eq_ignore_ascii_case("authorization");
        self.headers.retain(|(name, _)| !is_it(name));
        let header = token.map(|token| ("Authorization".to_owned(), format!("Bearer {token}")));
        self.headers.extend(header);
    }
}

/// The servers the agent is offered.
///
/// Both the file `given` with `--mcp-json` and the one found are read. Where
/// they name the same server the given file's counts, and its servers come
/// first, so the workspace is looked for there first.
pub fn load(start: &Path, given: Option<&str>) -> Result<Vec<McpServer>, String> {
    let mut servers = given.map_or(Ok(Vec::new()), |path| load_given(start, path))?;
    for found in search(start)? {
        if !servers.iter().any(|server| server.name == found.name) {
            servers.push(found);
        }
    }
    if servers.is_empty() {
        return Err(
            "Could not find .mcp.json — run acp-gateway from your workspace root, \
                    or name a config with --mcp-json <path>"
                .into(),
        );
    }
    Ok(servers)
}

/// Reads the config someone named, and refuses to go on without it: with
/// another that is merely near, the agent would reach the wrong workspace.
fn load_given(start: &Path, given: &str) -> Result<Vec<McpServer>, String> {
    let mut path = resolve(start, given);
    if path.is_dir() {
        path.push(".mcp.json");
    }
    let name = path.display();
    let text = read_text(&path)
        .map_err(|error| format!("Could not read the MCP config at {name}: {error}"))?;
    let config = parse(&text).map_err(|error| format!("{name} is not valid JSON: {error}"))?;
    let servers = servers_of(&config, &path)?;
    if servers.is_empty() {
        return Err(format!(
            "{name} defines no MCP servers under \"mcpServers\"."
        ));
    }
    debug(|| format!("[config] Loaded MCP config from {name}"));
    Ok(servers)
}

/// A file's text. A character that is not UTF-8 is no reason not to read the rest.
fn read_text(path: &Path) -> std::io::Result<String> {
    Ok(String::from_utf8_lossy(&std::fs::read(path)?).into_owned())
}

fn parse(text: &str) -> Result<Value, serde_json::Error> {
    serde_json::from_str(text).or_else(|error| json::read(text).ok_or(error))
}

/// Looks for `.mcp.json` here and up to three directories above. A file that is
/// no JSON is passed over, which is said: the next one may be of another
/// workspace. A mistake in what it says is an error.
fn search(start: &Path) -> Result<Vec<McpServer>, String> {
    for folder in start.ancestors().take(4) {
        let path = folder.join(".mcp.json");
        let Ok(text) = read_text(&path) else {
            continue;
        };
        let config = parse(&text).unwrap_or_else(|error| {
            say(&format!(
                "[config] Passing over {}, which is not valid JSON: {error}",
                path.display()
            ));
            Value::Null
        });
        let servers = servers_of(&config, &path)?;
        if !servers.is_empty() {
            debug(|| format!("[config] Loaded .mcp.json from {}", path.display()));
            return Ok(servers);
        }
    }
    Ok(Vec::new())
}

fn servers_of(config: &Value, file: &Path) -> Result<Vec<McpServer>, String> {
    let Some(Value::Object(servers)) = config.get("mcpServers") else {
        return Ok(Vec::new());
    };
    // Through any symlink, so that a saved login is found however the file is reached.
    let source = dunce::canonicalize(file).unwrap_or_else(|_| file.to_owned());
    servers
        .iter()
        .map(|(name, entry)| server_of(name, entry, file, &source))
        .collect()
}

/// Reads one server, and refuses one that no agent could use: it would fail
/// inside the agent, with nothing to point at.
fn server_of(name: &str, entry: &Value, file: &Path, source: &Path) -> Result<McpServer, String> {
    let text = |field: &str| {
        entry
            .get(field)
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    let (url, command) = (text("url").as_deref().map(web_address), text("command"));
    let place = format!("MCP server \"{name}\" in {}", file.display());
    let transport = match entry.get("type") {
        None if url.is_some() => Transport::Http,
        None => Transport::Stdio,
        Some(given) => {
            let known = [Transport::Http, Transport::Sse, Transport::Stdio];
            known.into_iter().find(|transport| given == transport.name()).ok_or_else(|| {
                format!(
                    "{place} has transport \"{}\", which this gateway cannot hand to an agent. Use one of: http, sse, stdio.",
                    plain(given)
                )
            })?
        }
    };
    let (field, missing) = match transport {
        Transport::Stdio => ("command", command.is_none()),
        Transport::Http | Transport::Sse => ("url", url.is_none()),
    };
    if missing {
        return Err(format!(
            "{place} is {} but has no {field}.",
            transport.name()
        ));
    }
    let pairs = |field: &str| {
        let members = entry.get(field).and_then(Value::as_object).map(Map::iter);
        members
            .into_iter()
            .flatten()
            .map(|(name, value)| (name.clone(), plain(value)))
            .collect()
    };
    let args = entry.get("args").and_then(Value::as_array);
    Ok(McpServer {
        name: name.to_owned(),
        transport,
        url,
        command,
        args: args.into_iter().flatten().map(plain).collect(),
        env: pairs("env"),
        headers: pairs("headers"),
        source: source.to_owned(),
        login: None,
    })
}

/// A string as it is, and anything else as its JSON: a port may be written as a number.
pub(crate) fn plain(value: &Value) -> String {
    value
        .as_str()
        .map_or_else(|| value.to_string(), str::to_owned)
}

/// `path` from `start`, with its `..` worked out by name alone.
fn resolve(start: &Path, path: &str) -> PathBuf {
    let mut resolved = PathBuf::new();
    for part in start.join(path).components() {
        match part {
            Component::ParentDir => {
                resolved.pop();
            }
            part => resolved.push(part),
        }
    }
    resolved
}

/// The AgentRQ workspace among the servers.
///
/// By the names AgentRQ itself writes: `agentrq-workspace`, then `agentrq-` and
/// a workspace's id, then `acp-gateway`. Configs from before those names have
/// one that mentions agentrq, or just one server.
pub fn workspace(servers: &[McpServer]) -> Result<&McpServer, String> {
    let has_id = |name: &str| {
        name.strip_prefix("agentrq-")
            .is_some_and(|id| id.len() == 11 && id.bytes().all(|byte| byte.is_ascii_alphanumeric()))
    };
    let preferences: [&dyn Fn(&str) -> bool; 5] = [
        &|name| name == "agentrq-workspace",
        &has_id,
        &|name| name == "acp-gateway",
        &|name| name.contains("agentrq"),
        &|_| true,
    ];
    let usable = || {
        servers
            .iter()
            .filter(|server| server.transport == Transport::Http)
    };
    preferences
        .iter()
        .find_map(|matches| usable().find(|server| matches(&server.name.to_lowercase())))
        .ok_or_else(|| "No HTTP MCP server found in .mcp.json — expected at least one entry with type=http and url".into())
}

/// A server's address on the web, which may be written as the socket AgentRQ
/// opens there. Any other stays as it was written: saved logins go by it.
fn web_address(url: &str) -> String {
    let found = [("wss:", "https:"), ("ws:", "http:")]
        .iter()
        .find_map(|(scheme, web)| {
            let url = url.trim_start();
            let found = url.get(..scheme.len())?.eq_ignore_ascii_case(scheme);
            found.then(|| format!("{web}{}", &url[scheme.len()..]))
        });
    found.unwrap_or_else(|| url.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::TempDir;

    /// A folder four levels deep, and the folder above all of it.
    fn folders() -> (TempDir, PathBuf) {
        let temp = TempDir::new().unwrap();
        let deep = dunce::canonicalize(temp.path()).unwrap().join("a/b/c/d");
        std::fs::create_dir_all(&deep).unwrap();
        (temp, deep)
    }

    fn write(path: impl AsRef<Path>, servers: &Value) {
        std::fs::write(path, json!({ "mcpServers": servers }).to_string()).unwrap();
    }

    fn names(servers: &[McpServer]) -> Vec<&str> {
        servers.iter().map(|server| server.name.as_str()).collect()
    }

    #[test]
    fn a_server_can_be_named_by_its_socket() {
        for (written, read) in [
            ("wss://h/mcp", "https://h/mcp"),
            (" WS://h", "http://h"),
            (" https://h ", " https://h "),
            ("é", "é"),
        ] {
            assert_eq!(web_address(written), read);
        }
    }

    #[test]
    fn every_field_of_a_server_is_read() {
        let (_temp, here) = folders();
        let file = here.join(".mcp.json");
        write(
            &file,
            &json!({
                "web": { "url": "https://x", "headers": { "A": "b" } },
                "old": { "type": "sse", "url": "https://y" },
                "files": { "command": "npx", "args": ["-y", 5], "env": { "PORT": 80, "KEY": "v" } },
            }),
        );
        let text = |text: &str| text.to_owned();
        let expected = [
            McpServer {
                name: text("web"),
                url: Some(text("https://x")),
                headers: vec![(text("A"), text("b"))],
                source: file.clone(),
                ..McpServer::default()
            },
            McpServer {
                name: text("old"),
                transport: Transport::Sse,
                url: Some(text("https://y")),
                source: file.clone(),
                ..McpServer::default()
            },
            McpServer {
                name: text("files"),
                transport: Transport::Stdio,
                command: Some(text("npx")),
                args: vec![text("-y"), text("5")],
                env: vec![(text("PORT"), text("80")), (text("KEY"), text("v"))],
                source: file,
                ..McpServer::default()
            },
        ];
        assert_eq!(load(&here, None).unwrap(), expected);
    }

    #[test]
    fn a_server_no_agent_could_use_is_refused() {
        let (_temp, here) = folders();
        for (entry, why) in [
            (
                json!({ "type": "ws", "url": "x" }),
                "has transport \"ws\", which this gateway cannot hand to an agent. Use one of: http, sse, stdio.",
            ),
            (
                json!({ "type": null, "url": "x" }),
                "has transport \"null\"",
            ),
            (json!({ "type": "http" }), "is http but has no url."),
            (
                json!({ "type": "sse", "url": "" }),
                "is sse but has no url.",
            ),
            (
                json!({ "type": "stdio", "url": "x" }),
                "is stdio but has no command.",
            ),
            (json!("odd"), "is stdio but has no command."),
        ] {
            write(here.join(".mcp.json"), &json!({ "a": entry }));
            let error = load(&here, None).unwrap_err();
            assert!(
                error.starts_with(&format!(
                    "MCP server \"a\" in {}",
                    here.join(".mcp.json").display()
                )),
                "{error}"
            );
            assert!(error.contains(why), "{error}");
        }
    }

    #[test]
    fn the_nearest_file_with_servers_counts_up_to_three_folders_above() {
        let (_temp, here) = folders();
        let above = |levels: usize| here.ancestors().nth(levels).unwrap().join(".mcp.json");
        write(above(4), &json!({ "too far": { "url": "x" } }));
        assert!(
            load(&here, None)
                .unwrap_err()
                .starts_with("Could not find .mcp.json")
        );
        write(above(3), &json!({ "far": { "url": "x" } }));
        std::fs::write(above(2), "not json").unwrap();
        std::fs::write(above(1), r#"{"mcpServers":[]}"#).unwrap();
        std::fs::write(above(0), "null").unwrap();
        assert_eq!(names(&load(&here, None).unwrap()), ["far"]);
        write(above(1), &json!({ "near": { "url": "x" } }));
        assert_eq!(names(&load(&here, None).unwrap()), ["near"]);
    }

    #[test]
    fn an_odd_character_does_not_lead_to_another_workspace() {
        let (_temp, here) = folders();
        write(
            here.join("../.mcp.json"),
            &json!({ "outer": { "url": "x" } }),
        );
        for odd in [&b"caf\xE9"[..], br"cut \ud83d"] {
            let start = br#"{"mcpServers":{"inner":{"url":"x","env":{"A":""#;
            let text = [&start[..], odd, br#""}}}}"#].concat();
            std::fs::write(here.join(".mcp.json"), text).unwrap();
            for given in [None, Some(".mcp.json")] {
                assert_eq!(names(&load(&here, given).unwrap()), ["inner"]);
            }
        }
    }

    #[test]
    fn a_given_file_is_added_and_wins() {
        let (_temp, here) = folders();
        write(
            here.join(".mcp.json"),
            &json!({ "near": { "url": "n" }, "both": { "url": "n" } }),
        );
        let other = here.join("../other");
        std::fs::create_dir(&other).unwrap();
        write(
            other.join("any.name"),
            &json!({ "both": { "url": "g" }, "given": { "url": "g" } }),
        );
        write(
            other.join(".mcp.json"),
            &json!({ "folder": { "url": "f" } }),
        );

        let servers = load(&here, Some("../other/./any.name")).unwrap();
        assert_eq!(names(&servers), ["both", "given", "near"]);
        assert_eq!(servers[0].url.as_deref(), Some("g"));
        assert_eq!(
            names(&load(&here, Some("../other")).unwrap()),
            ["folder", "near", "both"]
        );
        let absolute = here.join("../other/any.name");
        std::fs::remove_file(here.join(".mcp.json")).unwrap();
        assert_eq!(
            names(&load(&here, absolute.to_str()).unwrap()),
            ["both", "given"]
        );
    }

    #[test]
    fn a_given_file_that_does_not_work_is_never_passed_over() {
        let (_temp, here) = folders();
        write(here.join(".mcp.json"), &json!({ "near": { "url": "n" } }));
        std::fs::write(here.join("bad"), "{").unwrap();
        std::fs::write(here.join("empty"), "{}").unwrap();
        let broken = here.join("broken");
        write(&broken, &json!({ "a": {} }));
        for (given, why) in [
            ("gone", "Could not read the MCP config at "),
            ("bad", "bad is not valid JSON: "),
            (
                "empty",
                "empty defines no MCP servers under \"mcpServers\".",
            ),
            ("broken", "broken is stdio but has no command."),
        ] {
            let error = load(&here, Some(given)).unwrap_err();
            assert!(error.contains(why), "{error}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_server_is_from_the_real_file() {
        let (_temp, here) = folders();
        write(here.join("real"), &json!({ "a": { "url": "x" } }));
        std::os::unix::fs::symlink(here.join("real"), here.join(".mcp.json")).unwrap();
        assert_eq!(load(&here, None).unwrap()[0].source, here.join("real"));
        let gone = Path::new("/gone/.mcp.json");
        let servers = servers_of(&json!({ "mcpServers": { "a": { "url": "x" } } }), gone).unwrap();
        assert_eq!(servers[0].source, gone);
    }

    #[test]
    fn the_workspace_is_known_by_its_name() {
        let all = [
            "other",
            "my AgentRQ",
            "agentrq-short",
            "agentrq-0an2BXTfpGjX",
            "ACP-Gateway",
            "agentrq-0an2BXTfpGj",
            "AgentRQ-Workspace",
        ];
        let servers: Vec<_> = all
            .iter()
            .map(|name| McpServer {
                name: (*name).into(),
                ..McpServer::default()
            })
            .collect();
        for (known, expected) in [
            (7, "AgentRQ-Workspace"),
            (6, "agentrq-0an2BXTfpGj"),
            (5, "ACP-Gateway"),
            (4, "my AgentRQ"),
            (1, "other"),
        ] {
            assert_eq!(workspace(&servers[..known]).unwrap().name, expected);
        }
        let local = McpServer {
            name: "agentrq-workspace".into(),
            transport: Transport::Stdio,
            ..McpServer::default()
        };
        assert_eq!(
            workspace(&[local.clone(), servers[0].clone()])
                .unwrap()
                .name,
            "other"
        );
        assert!(
            workspace(&[local])
                .unwrap_err()
                .starts_with("No HTTP MCP server found")
        );
    }
}
