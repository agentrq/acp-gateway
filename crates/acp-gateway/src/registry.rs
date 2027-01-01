//! The public registry of ACP agents, so that an agent can be named by its id.
//!
//! Its one index says how each agent is distributed: an npm package for `npx`,
//! a `PyPI` package for `uvx`, or a program to download for each platform. See
//! <https://github.com/agentclientprotocol/registry>.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::endpoint::node_platform;
use crate::http;

/// The index the ACP project publishes.
pub const DEFAULT_URL: &str =
    "https://cdn.agentclientprotocol.com/registry/v1/latest/registry.json";

/// The registry's index.
#[derive(Clone, Debug)]
pub struct Registry {
    /// The index's version.
    pub version: String,
    /// Every agent in it.
    pub agents: Vec<Agent>,
}

/// An agent of the registry.
#[derive(Clone, Debug, Deserialize)]
pub struct Agent {
    /// What it is asked for by.
    pub id: String,
    /// What people call it.
    #[serde(default)]
    pub name: String,
    /// The version the registry lists.
    #[serde(default)]
    pub version: String,
    /// How to get it.
    #[serde(default)]
    pub distribution: Distribution,
}

/// The ways an agent is distributed.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct Distribution {
    /// As an npm package.
    pub npx: Option<Package>,
    /// As a `PyPI` package.
    pub uvx: Option<Package>,
    /// As a program, for each platform it is built for.
    #[serde(default)]
    pub binary: BTreeMap<String, Binary>,
}

/// A package that is run by its package manager.
#[derive(Clone, Debug, Deserialize)]
pub struct Package {
    /// Its name, which may pin a version.
    pub package: String,
    /// What to start it with.
    #[serde(default)]
    pub args: Vec<String>,
    /// Its environment.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

/// A program to download.
#[derive(Clone, Debug, Deserialize)]
pub struct Binary {
    /// Where its archive is.
    pub archive: String,
    /// The archive's checksum, which many leave out.
    pub sha256: Option<String>,
    /// The program in the archive.
    pub cmd: String,
    /// What to start it with.
    #[serde(default)]
    pub args: Vec<String>,
    /// Its environment.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

/// The platform a program is looked for, as the registry names it; nothing
/// where the registry has no name for it.
pub fn target(os: &str, arch: &str) -> Option<String> {
    let os = match os {
        "macos" => "darwin",
        "linux" | "windows" => os,
        _ => return None,
    };
    matches!(arch, "aarch64" | "x86_64").then(|| format!("{os}-{arch}"))
}

/// The machine this runs on.
pub fn host_target() -> Option<String> {
    target(std::env::consts::OS, std::env::consts::ARCH)
}

impl Registry {
    /// Downloads the index.
    pub async fn fetch(url: &str) -> Result<Self, String> {
        let failed = |error: reqwest::Error| {
            format!(
                "Failed to fetch the ACP registry from {url}: {}",
                http::because(&error.without_url())
            )
        };
        let response = http::client()?.get(url).send().await.map_err(failed)?;
        if !response.status().is_success() {
            return Err(format!(
                "Failed to fetch the ACP registry from {url}: {}",
                response.status()
            ));
        }
        let body = response.text().await.map_err(failed)?;
        Self::read(&body).ok_or_else(|| format!("{url} did not return an ACP registry index."))
    }

    /// Reads an index. An agent this version cannot make sense of is left out
    /// rather than keeping everyone from all the others.
    pub fn read(text: &str) -> Option<Self> {
        let index: Value = serde_json::from_str(text).ok()?;
        let agents = index.get("agents")?.as_array()?;
        Some(Self {
            version: index
                .get("version")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_owned(),
            agents: agents
                .iter()
                .filter_map(|agent| Agent::deserialize(agent).ok())
                .collect(),
        })
    }

    /// The agent with this id.
    pub fn find(&self, id: &str) -> Option<&Agent> {
        self.agents.iter().find(|agent| agent.id == id)
    }

    /// Every agent and how it can run on this machine, for a person.
    pub fn table(&self, target: Option<&str>) -> String {
        let machine = target.map_or_else(
            || {
                format!(
                    "{}, unsupported",
                    node_platform(std::env::consts::OS, std::env::consts::ARCH)
                )
            },
            str::to_owned,
        );
        let mut lines = vec![format!(
            "ACP registry v{} — {} agents (this machine: {machine})\n",
            self.version,
            self.agents.len()
        )];
        for agent in &self.agents {
            let kinds = agent.kinds(target);
            let support = if kinds.is_empty() {
                "unavailable on this platform".to_owned()
            } else {
                kinds.join(", ")
            };
            let unverified = if agent.is_unverified(target) {
                ", unverified"
            } else {
                ""
            };
            lines.push(format!(
                "  {:<22} {} — {support}{unverified}",
                agent.id, agent.name
            ));
        }
        lines.push("\nRun one with: acp-gateway --agent <id>".into());
        lines.join("\n")
    }

    /// The same for a program.
    pub fn listing(&self, target: Option<&str>) -> Value {
        let agents = self.agents.iter().map(|agent| {
            let mut entry =
                json!({ "id": agent.id, "name": agent.name, "runtimes": agent.kinds(target) });
            if agent.is_unverified(target) {
                entry["unverified"] = json!(true);
            }
            entry
        });
        json!({ "agents": agents.collect::<Vec<_>>() })
    }
}

impl Agent {
    /// Its distributions that can run on `target`.
    pub fn kinds(&self, target: Option<&str>) -> Vec<&'static str> {
        let Distribution { npx, uvx, .. } = &self.distribution;
        let kinds = [
            ("npx", npx.is_some()),
            ("uvx", uvx.is_some()),
            ("binary", self.binary(target).is_some()),
        ];
        kinds
            .into_iter()
            .filter_map(|(kind, runs)| runs.then_some(kind))
            .collect()
    }

    /// Whether it would run as a download without a checksum, which takes
    /// `--allow-unverified-agent`.
    pub fn is_unverified(&self, target: Option<&str>) -> bool {
        self.kinds(target) == ["binary"]
            && self
                .binary(target)
                .is_some_and(|binary| binary.sha256.is_none())
    }

    fn binary(&self, target: Option<&str>) -> Option<&Binary> {
        self.distribution.binary.get(target?)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const LINUX: Option<&str> = Some("linux-x86_64");

    fn registry() -> Registry {
        let build = json!({ "archive": "https://x/a.zip", "cmd": "./a" });
        let checked = json!({ "archive": "https://x/a.zip", "cmd": "./a", "sha256": "00" });
        let agents = json!([
            { "id": "all", "name": "All", "distribution": { "npx": { "package": "p@1" }, "uvx": { "package": "q" }, "binary": { "linux-x86_64": build } } },
            { "id": "checked", "name": "Checked", "distribution": { "binary": { "linux-x86_64": checked } } },
            { "id": "unchecked", "name": "Unchecked", "distribution": { "binary": { "linux-x86_64": build } } },
            { "id": "mac", "name": "Mac", "distribution": { "binary": { "darwin-aarch64": build } } },
            { "name": "has no id" },
        ]);
        Registry::read(&json!({ "version": "1.0", "agents": agents }).to_string()).unwrap()
    }

    #[test]
    fn a_machine_has_the_registrys_name() {
        for (os, arch, name) in [
            ("macos", "aarch64", Some("darwin-aarch64")),
            ("linux", "x86_64", Some("linux-x86_64")),
            ("windows", "aarch64", Some("windows-aarch64")),
            ("freebsd", "x86_64", None),
            ("linux", "riscv64", None),
        ] {
            assert_eq!(target(os, arch).as_deref(), name);
        }
        assert!(
            host_target().is_some(),
            "every platform this is built for has one"
        );
    }

    #[test]
    fn only_an_index_is_read() {
        assert_eq!(
            Registry::read(r#"{"agents":[]}"#).unwrap().version,
            "unknown"
        );
        for other in ["<html>", "{}", r#"{"agents":{}}"#, "null"] {
            assert!(Registry::read(other).is_none());
        }
        assert_eq!(registry().find("mac").unwrap().name, "Mac");
        assert!(registry().find("gone").is_none());
    }

    #[test]
    fn a_person_reads_a_table() {
        let expected = "ACP registry v1.0 — 4 agents (this machine: linux-x86_64)\n\n\
            \x20 all                    All — npx, uvx, binary\n\
            \x20 checked                Checked — binary\n\
            \x20 unchecked              Unchecked — binary, unverified\n\
            \x20 mac                    Mac — unavailable on this platform\n\n\
            Run one with: acp-gateway --agent <id>";
        assert_eq!(registry().table(LINUX), expected);
        assert!(registry().table(None).contains(", unsupported)"));
    }

    #[test]
    fn a_program_reads_json() {
        let expected = json!({ "agents": [
            { "id": "all", "name": "All", "runtimes": ["npx", "uvx", "binary"] },
            { "id": "checked", "name": "Checked", "runtimes": ["binary"] },
            { "id": "unchecked", "name": "Unchecked", "runtimes": ["binary"], "unverified": true },
            { "id": "mac", "name": "Mac", "runtimes": [] },
        ] });
        assert_eq!(registry().listing(LINUX), expected);
    }

    /// Answers one request with `head` and `body`, and returns where.
    pub(crate) fn serve(head: &'static str, body: &'static str) -> String {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/r.json", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let _request = socket.read(&mut [0; 4096]).unwrap();
            write!(
                socket,
                "HTTP/1.1 {head}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });
        url
    }

    #[tokio::test]
    async fn the_index_is_fetched() {
        let url = serve("200 OK", r#"{"version":"2","agents":[]}"#);
        assert_eq!(Registry::fetch(&url).await.unwrap().version, "2");
        let url = serve("404 Not Found", "");
        let failed = format!("Failed to fetch the ACP registry from {url}: ");
        assert_eq!(
            Registry::fetch(&url).await.unwrap_err(),
            format!("{failed}404 Not Found")
        );
        let url = serve("200 OK", "<html>");
        assert_eq!(
            Registry::fetch(&url).await.unwrap_err(),
            format!("{url} did not return an ACP registry index.")
        );
        assert!(
            Registry::fetch("no url")
                .await
                .unwrap_err()
                .starts_with("Failed to fetch the ACP registry from no url: ")
        );
        let url = serve("200 OK\r\nTransfer-Encoding: chunked", "broken");
        assert!(
            Registry::fetch(&url)
                .await
                .unwrap_err()
                .starts_with("Failed to fetch")
        );
    }
}
