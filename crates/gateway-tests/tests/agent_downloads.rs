//! Agents of the registry: downloading, checking and starting them.
#![allow(
    clippy::format_collect,
    clippy::unwrap_used,
    reason = "a test's panic is its failure report"
)]

use std::path::{Path, PathBuf};

use aws_lc_rs::digest;
use gateway_tests::{Answer, Files, Finished, Gateway, Server, Workspace, entry, fake_agent};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};

const EXE: &str = std::env::consts::EXE_SUFFIX;

fn sha256(bytes: &[u8]) -> String {
    let sum = digest::digest(&digest::SHA256, bytes);
    sum.as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// This machine, as the registry names it.
fn target() -> String {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        os => os,
    };
    format!("{os}-{}", std::env::consts::ARCH)
}

/// A registry with one agent.
struct Registry {
    files: Files,
    url: String,
}

impl Registry {
    async fn new() -> Self {
        let files = Files::start().await;
        let url = format!("{}/registry.json", files.url);
        Self { files, url }
    }

    /// The agent `x`, distributed like this.
    fn lists(&self, distribution: &Value) {
        let agent =
            json!({ "id": "x", "name": "X", "version": "1.0", "distribution": distribution });
        let index = json!({ "version": "1", "agents": [agent] }).to_string();
        self.files.serve("/registry.json", Answer::new(200, &index));
    }

    /// The agent `x`, with a build for this machine in this archive.
    fn builds(&self, name: &str, archive: Vec<u8>, build: Value) {
        let mut build = build;
        if build.get("sha256").is_none() {
            build["sha256"] = json!(sha256(&archive).to_uppercase());
        }
        build["archive"] = json!(self.files.serve(name, Answer::file(archive)));
        self.lists(&json!({ "binary": { target(): build } }));
    }

    /// The agent `x`, with a build that comes as the test sends it.
    async fn builds_slowly(&self) -> Slow {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/agent", listener.local_addr().unwrap());
        let build = json!({ "archive": url, "cmd": "agent", "sha256": "00" });
        self.lists(&json!({ "binary": { target(): build } }));
        Slow(listener)
    }

    async fn start(&self, workspace: &Workspace, args: &[&str]) -> Gateway {
        let args = [args, &["--agent", "x", "--registry-url", &self.url]].concat();
        Gateway::start(workspace, &args).await
    }

    async fn run(&self, workspace: &Workspace, args: &[&str]) -> Finished {
        self.start(workspace, args).await.finish().await
    }
}

/// A server with one download.
struct Slow(TcpListener);

impl Slow {
    /// Answers the request for it, with so many bytes to come.
    async fn begin(&self, length: usize) -> TcpStream {
        let accepted = gateway_tests::within("the download", self.0.accept());
        let (mut socket, _) = accepted.await.unwrap();
        // One that is closed with something unread would take back what it sent.
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            request.push(socket.read_u8().await.unwrap());
        }
        let head = format!("HTTP/1.1 200 OK\r\ncontent-length: {length}\r\n\r\n");
        socket.write_all(head.as_bytes()).await.unwrap();
        socket
    }
}

/// Where the agent is installed.
fn installed(workspace: &Workspace) -> PathBuf {
    let agents = workspace.home().join("acp-gateway").join("agents");
    agents.join("x@1.0").join(target())
}

/// Every file below `folder`.
fn all(folder: &Path) -> Vec<PathBuf> {
    let entries = std::fs::read_dir(folder).into_iter().flatten().flatten();
    // On Windows the npm package runs the gateway from there.
    let entries = entries.filter(|entry| entry.file_name() != "programs");
    entries
        .flat_map(|entry| {
            if entry.path().is_dir() {
                all(&entry.path())
            } else {
                vec![entry.path()]
            }
        })
        .collect()
}

fn program() -> Vec<u8> {
    std::fs::read(fake_agent()).unwrap()
}

/// The agent's program as `bin/agent` in an archive `tar` makes.
fn tarball(compressed: &str) -> Vec<u8> {
    let temp = Workspace::empty();
    let bin = temp.dir.join("bin");
    std::fs::create_dir(&bin).unwrap();
    std::fs::copy(fake_agent(), bin.join(format!("agent{EXE}"))).unwrap();
    let made = std::process::Command::new("tar")
        .args([compressed, "a.tar", "bin"])
        .current_dir(&temp.dir)
        .status();
    assert!(made.unwrap().success());
    std::fs::read(temp.dir.join("a.tar")).unwrap()
}

/// The same as a zip, which not every `tar` can make.
fn zip() -> Vec<u8> {
    let (name, data) = (format!("bin/agent{EXE}"), program());
    let mut crc = u32::MAX;
    for byte in &data {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 * (crc & 1));
        }
    }
    let size = u32::try_from(data.len()).unwrap().to_le_bytes();
    let length = u16::try_from(name.len()).unwrap().to_le_bytes();
    // Stored as it is, without a time.
    let about = [
        &[20, 0, 0, 0, 0, 0, 0, 0, 0, 0][..],
        &(!crc).to_le_bytes(),
        &size,
        &size,
        &length,
        &[0, 0],
    ]
    .concat();
    let file = [&b"PK\x03\x04"[..], &about, name.as_bytes(), &data].concat();
    let entry = [
        &b"PK\x01\x02\x14\x00"[..],
        &about,
        &[0; 14][..],
        name.as_bytes(),
    ]
    .concat();
    let end = [
        &b"PK\x05\x06\x00\x00\x00\x00\x01\x00\x01\x00"[..],
        &u32::try_from(entry.len()).unwrap().to_le_bytes(),
        &u32::try_from(file.len()).unwrap().to_le_bytes(),
        &[0, 0],
    ]
    .concat();
    [file, entry, end].concat()
}

#[tokio::test]
async fn a_download_is_installed_once_and_started() {
    for (name, archive, cmd) in [
        ("/a.tar.gz", tarball("-czf"), format!("./bin/agent{EXE}")),
        ("/a.zip?v=1", zip(), format!("bin/agent{EXE}")),
        ("/agent", program(), format!("./agent{EXE}")),
    ] {
        let registry = Registry::new().await;
        let build = json!({ "cmd": cmd, "args": ["--acp", 1], "env": { "KIND": "download" } });
        registry.builds(name, archive, build);
        let workspace = Workspace::empty();
        for said in [
            "[registry] Installed x 1.0 to ",
            "[registry] Using cached x 1.0 from ",
        ] {
            let args = ["--agent-info", "--verbose"];
            let mut gateway = registry.start(&workspace, &args).await;
            let mut agent = gateway.agent().await;
            assert_eq!(agent.args, ["--acp", "1"]);
            assert_eq!(agent.env("KIND"), Some("download"));
            let request = agent.expect("initialize").await;
            agent
                .answer(&request, json!({ "protocolVersion": 1 }))
                .await;
            agent.gone().await;
            let finished = gateway.finish().await;
            assert_eq!(finished.code, Some(0), "{}", finished.stderr);
            assert!(finished.stderr.contains(said), "{}", finished.stderr);
        }
        assert_eq!(registry.files.asked(name), 1, "the second time it is there");
        assert!(installed(&workspace).join(&cmd).is_file(), "{name}");
        assert_eq!(all(&workspace.home()).len(), 1, "only the agent is left");

        // A program that asks may have it now, too.
        let mut gateway = registry
            .start(&workspace, &["--list-models", "--json"])
            .await;
        gateway.agent().await.exit(1).await;
        assert_eq!(gateway.finish().await.code, Some(1));
    }
}

#[tokio::test]
async fn a_download_that_is_not_right_is_not_kept() {
    let cmd = format!("bin/agent{EXE}");
    for (name, archive, build, why) in [
        (
            "/a.tar.gz",
            tarball("-czf"),
            json!({ "cmd": cmd, "sha256": "AB" }),
            "Checksum mismatch for \"x\": the registry expects ab but http://",
        ),
        (
            "/a.tar.gz",
            tarball("-czf"),
            json!({ "cmd": "./other" }),
            "The archive for \"x\" does not contain \"./other\" where the registry says it should.",
        ),
        (
            "/a.tgz",
            b"no archive".to_vec(),
            json!({ "cmd": cmd }),
            "\"tar\" failed to unpack the agent archive (code=",
        ),
        (
            "/a.tar.gz",
            tarball("-czf"),
            json!({ "cmd": "../../agent" }),
            "Agent command \"../../agent\" points outside its install directory; refusing to run it.",
        ),
    ] {
        let registry = Registry::new().await;
        registry.builds(name, archive, build);
        let workspace = Workspace::empty();
        let finished = registry.run(&workspace, &["--agent-info"]).await;
        assert_eq!(finished.code, Some(1), "{why}");
        assert!(finished.stderr.contains(why), "{why}: {}", finished.stderr);
        assert_eq!(all(&workspace.home()), Vec::<PathBuf>::new(), "{why}");
    }

    let registry = Registry::new().await;
    let gone = json!({ "archive": format!("{}/gone.zip", registry.files.url), "cmd": "a", "sha256": "ab" });
    registry.lists(&json!({ "binary": { target(): gone } }));
    let finished = registry.run(&Workspace::empty(), &["--agent-info"]).await;
    let why = format!("Failed to download {}/gone.zip: 404", registry.files.url);
    assert!(finished.stderr.contains(&why), "{}", finished.stderr);
}

#[tokio::test]
async fn one_without_a_checksum_takes_a_yes() {
    let registry = Registry::new().await;
    let build = json!({ "cmd": format!("agent{EXE}"), "sha256": "" });
    registry.builds("/agent", program(), build);
    let workspace = Workspace::empty();
    let mut gateway = registry
        .start(&workspace, &["--agent-info", "--allow-unverified-agent"])
        .await;
    gateway.agent().await.exit(1).await;
    let finished = gateway.finish().await;
    let said = "x publishes no checksum; installing it unverified at your request.";
    assert!(finished.stderr.contains(said), "{}", finished.stderr);
}

#[tokio::test]
async fn a_bridged_agent_has_the_registrys_name_and_both_environments() {
    let registry = Registry::new().await;
    let build =
        json!({ "cmd": format!("agent{EXE}"), "env": { "FROM": "registry", "KIND": "download" } });
    registry.builds("/agent", program(), build);
    let mut server = Server::start().await;
    let mut agentrq = entry(&server);
    agentrq["env"] = json!({ "FROM": "config", "KEY": "k" });
    let workspace = Workspace::with(json!({ "agentrq-workspace": agentrq }));
    let mut gateway = registry.start(&workspace, &[]).await;
    let connection = server.welcome("c1").await;
    assert_eq!(connection.header("x-agentrq-agent"), Some("x"));
    let agent = gateway.agent().await;
    // What the registry says of the agent goes before what is set for all.
    let env = ["FROM", "KIND", "KEY"].map(|name| agent.env(name));
    assert_eq!(env, [Some("registry"), Some("download"), Some("k")]);
}

/// Runs with this folder ahead of all others that have programs.
#[cfg(unix)]
async fn start_beside(registry: &Registry, workspace: &Workspace, args: &[&str]) -> Gateway {
    let path = std::env::var("PATH").unwrap();
    let path = format!("{}:{path}", workspace.dir.display());
    let args = [args, &["--agent", "x", "--registry-url", &registry.url]].concat();
    Gateway::start_with(workspace, &args, &[("PATH", &path)]).await
}

/// Writes a shell script that can be run.
#[cfg(unix)]
fn script(workspace: &Workspace, name: &str, text: &str) {
    use std::os::unix::fs::PermissionsExt as _;
    // Written by a process of its own: one that another test starts meanwhile
    // would keep it open, and a program that is written to cannot be started.
    let path = workspace.dir.join(name);
    let written = std::process::Command::new("sh")
        .args(["-c", "printf '#!/bin/sh\n%s' \"$1\" > \"$2\"", "sh", text])
        .arg(&path)
        .status();
    assert!(written.unwrap().success());
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn a_package_is_run_by_its_manager() {
    let registry = Registry::new().await;
    registry.lists(&json!({
        "npx": { "package": "@s/p@1", "args": ["--acp"], "env": { "KIND": "npm" } },
        "uvx": { "package": "q" },
    }));
    let workspace = Workspace::empty();
    // Asked where the package is, this one does not know. It writes down how
    // and from where it was asked.
    let asked = workspace.dir.join("asked");
    let npx = format!(
        "[ \"$2\" = -p ] && echo \"$1 $3 $(pwd -P)\" >> '{}' && exit\nexec '{}' \"$@\"",
        asked.display(),
        fake_agent()
    );
    script(&workspace, "npx", &npx);
    let was_asked = || {
        let lines = std::fs::read_to_string(&asked).unwrap();
        std::fs::remove_file(&asked).unwrap();
        lines
    };
    // A person who asks for the models is about to run the agent.
    for command in ["--agent-info", "--list-models"] {
        let mut gateway = start_beside(&registry, &workspace, &[command]).await;
        let mut agent = gateway.agent().await;
        assert_eq!(agent.args, ["-y", "@s/p@1", "--acp"]);
        assert_eq!(agent.env("KIND"), Some("npm"));
        agent.exit(1).await;
        gateway.finish().await;
        let here = workspace.dir.display();
        assert_eq!(was_asked(), format!("-y @s/p@1 {here}\n"));
    }

    // What npx has already may be run where nothing may be installed.
    let models = ["--list-models", "--json"];
    let mut gateway = start_beside(&registry, &workspace, &models).await;
    let mut agent = gateway.agent().await;
    assert_eq!(agent.args, ["--no", "@s/p@1", "--acp"]);
    agent.exit(1).await;
    gateway.finish().await;
    // It is asked outside the project here, which may have a copy of its own.
    let own = workspace.home().join("acp-gateway").join("agents");
    let own = own.canonicalize().unwrap();
    let line = format!("--no @s/p@1 {}\n", own.display());
    assert_eq!(was_asked(), line.repeat(2));
    script(&workspace, "npx", "exit 1");
    let finished = start_beside(&registry, &workspace, &models)
        .await
        .finish()
        .await;
    assert_eq!(finished.code, Some(0));
    assert_eq!(
        finished.stdout,
        "{\"agent\":\"x\",\"models\":[],\"installed\":false}\n"
    );

    registry.lists(&json!({ "uvx": { "package": "q@2", "args": ["acp"] } }));
    script(
        &workspace,
        "uvx",
        &format!("exec '{}' \"$@\"", fake_agent()),
    );
    for (args, expected) in [
        (&["--agent-info"][..], &["q@2", "acp"][..]),
        (&models, &["--offline", "q@2", "acp"]),
    ] {
        let mut gateway = start_beside(&registry, &workspace, args).await;
        let mut agent = gateway.agent().await;
        assert_eq!(agent.args, expected);
        agent.exit(1).await;
        gateway.finish().await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_package_without_its_command_is_run_directly() {
    let registry = Registry::new().await;
    registry.lists(&json!({ "npx": { "package": "@s/p@1", "args": ["--acp"] } }));
    let workspace = Workspace::empty();
    let modules = workspace.dir.join("_npx/1/node_modules");
    workspace.write(
        "_npx/1/node_modules/@s/p/package.json",
        r#"{"bin":{"p":"./run"}}"#,
    );
    std::fs::create_dir(modules.join(".bin")).unwrap();
    let program = modules.join("@s/p/run");
    std::os::unix::fs::symlink(fake_agent(), &program).unwrap();
    script(
        &workspace,
        "npx",
        &format!("printf %s '{}/.bin:/bin'", modules.display()),
    );
    let mut gateway = start_beside(&registry, &workspace, &["--agent-info"]).await;
    let mut agent = gateway.agent().await;
    assert_eq!(agent.args, ["--acp"]);
    agent.exit(1).await;
    let finished = gateway.finish().await;
    let said = format!(
        "[registry] npm installed \"@s/p@1\" without its command; running its program directly: {}\n",
        program.display()
    );
    assert!(finished.stderr.contains(&said), "{}", finished.stderr);

    // Also where nothing may be installed.
    let models = ["--list-models", "--json"];
    let mut gateway = start_beside(&registry, &workspace, &models).await;
    let mut agent = gateway.agent().await;
    assert_eq!(agent.args, ["--acp"]);
    agent.exit(1).await;
    gateway.finish().await;

    // One that is written for Node is run by it.
    let agent = json!(fake_agent());
    let text = format!(
        "#!/usr/bin/env node\nrequire('child_process').spawn({agent}, process.argv.slice(2), {{ stdio: 'inherit' }});"
    );
    std::fs::remove_file(&program).unwrap();
    std::fs::write(&program, text).unwrap();
    let mut gateway = start_beside(&registry, &workspace, &["--agent-info"]).await;
    let mut agent = gateway.agent().await;
    assert_eq!(agent.args, ["--acp"]);
    agent.exit(1).await;
    gateway.finish().await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_terminal_shows_how_far_a_download_is() {
    let registry = Registry::new().await;
    let build = json!({ "cmd": "agent" });
    registry.builds("/agent", program(), build);
    let args = [
        "--agent-info",
        "--agent",
        "x",
        "--registry-url",
        &registry.url,
    ];
    let mut gateway = Gateway::at_terminal(&Workspace::empty(), &args).await;
    gateway.agent().await.exit(1).await;
    let said = gateway.finish().await.stderr;
    assert!(said.contains("[registry] x 1.0 [████████"), "{said}");
    assert!(said.contains("] 100% "), "{said}");

    // What comes next is on a line of its own.
    registry.builds(
        "/agent",
        program(),
        json!({ "cmd": "agent", "sha256": "00" }),
    );
    let gateway = Gateway::at_terminal(&Workspace::empty(), &args).await;
    let finished = gateway.finish().await;
    let mut lines = finished.stderr.lines();
    assert!(
        lines.any(|line| line.starts_with("[acp-gateway] Checksum mismatch")),
        "{}",
        finished.stderr
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_download_is_drawn_over_and_over_on_one_line() {
    const KB: usize = 1024;
    let registry = Registry::new().await;
    let slow = registry.builds_slowly().await;
    let args = [
        "--agent-info",
        "--agent",
        "x",
        "--registry-url",
        &registry.url,
    ];
    let began = std::time::Instant::now();
    let mut gateway = Gateway::at_terminal(&Workspace::empty(), &args).await;
    let mut socket = slow.begin(2 * KB * KB).await;
    // The last is shorter than the one before.
    for (more, shown) in [
        (0, "] 0% 0 B/2.0 MB"),
        (1023 * KB, "] 49% 1023.0 KB/2.0 MB "),
        (KB, "] 50% 1.0 MB/2.0 MB "),
    ] {
        socket.write_all(&vec![0; more]).await.unwrap();
        // The last of it may come too soon after a drawing to be drawn itself.
        let trickle = async {
            loop {
                tokio::time::sleep(std::time::Duration::from_millis(40)).await;
                if more > 0 {
                    socket.write_all(b"0").await.unwrap();
                }
            }
        };
        tokio::select! {
            _ = gateway.says(shown) => {}
            () = trickle => {}
        }
    }
    drop(socket);
    let said = gateway.finish().await.stderr;
    let took = began.elapsed().as_millis();

    // What is said before it has a line of its own.
    let bar = said.rsplit('\n').nth(1).unwrap();
    let (drawn, error) = bar.rsplit_once('\r').unwrap();
    assert!(error.starts_with("[acp-gateway] "), "{said:?}");
    let drawings: Vec<&str> = drawn.split('\r').collect();
    let mut shown = String::new();
    for drawing in &drawings {
        let rest: String = shown.chars().skip(drawing.chars().count()).collect();
        shown = format!("{drawing}{rest}");
        assert_eq!(shown.trim_end(), drawing.trim_end(), "{said:?}");
    }
    assert_eq!(shown.trim_end(), "", "it would look nearly done");
    assert!(
        drawn.contains(" 0% ") && drawn.contains(" 50% "),
        "{said:?}"
    );
    // The first at once, one each tenth of a second, and the empty one.
    assert!(
        drawings.len() as u128 <= took / 100 + 3,
        "{took} ms: {said:?}"
    );
}

#[tokio::test]
async fn a_download_is_drawn_only_at_a_terminal() {
    // One that is whole, and one that breaks off.
    let registry = Registry::new().await;
    registry.builds(
        "/agent",
        program(),
        json!({ "cmd": "agent", "sha256": "00" }),
    );
    let whole = registry.run(&Workspace::empty(), &["--agent-info"]).await;

    let slow = registry.builds_slowly().await;
    let gateway = registry.start(&Workspace::empty(), &["--agent-info"]).await;
    let mut socket = slow.begin(100).await;
    socket.write_all(b"abc").await.unwrap();
    drop(socket);
    let broken = gateway.finish().await;

    for said in [whole.stderr, broken.stderr] {
        let lines: Vec<&str> = said.split_terminator('\n').collect();
        assert!(
            lines.len() == 2
                && lines[0].starts_with("[registry] Downloading x 1.0 from ")
                && lines[1].starts_with("[acp-gateway] ")
                && !said.contains('\r'),
            "{said:?}"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_download_that_is_stopped_leaves_nothing() {
    let registry = Registry::new().await;
    let slow = registry.builds_slowly().await;
    let workspace = Workspace::empty();
    let gateway = registry.start(&workspace, &["--agent-info"]).await;
    let mut socket = slow.begin(100).await;
    socket.write_all(b"abc").await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    gateway.terminate().await;
    gateway.finish().await;
    assert_eq!(all(&workspace.home()), Vec::<PathBuf>::new());
}

#[cfg(unix)]
#[tokio::test]
async fn a_folder_that_may_not_be_changed_is_installed() {
    use std::os::unix::fs::PermissionsExt as _;
    let packed = Workspace::empty();
    let folder = packed.dir.join("agent");
    std::fs::create_dir(&folder).unwrap();
    std::fs::copy(fake_agent(), folder.join("run")).unwrap();
    let allow = |mode| std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(mode));
    allow(0o555).unwrap();
    let made = std::process::Command::new("tar")
        .args(["-czf", "../a.tar", "."])
        .current_dir(&folder)
        .status();
    allow(0o755).unwrap();
    assert!(made.unwrap().success());
    let archive = std::fs::read(packed.dir.join("a.tar")).unwrap();

    let registry = Registry::new().await;
    registry.builds("/a.tgz", archive, json!({ "cmd": "./run" }));
    let workspace = Workspace::empty();
    // From where it runs, as no shell would take it.
    let args = [
        "--agent-info",
        "--agent",
        "x",
        "--registry-url",
        &registry.url,
    ];
    let cache = [("XDG_CACHE_HOME", ".cache")];
    let mut gateway = Gateway::start_with(&workspace, &args, &cache).await;
    gateway.agent().await.exit(1).await;
    gateway.finish().await;
    let agents = workspace.dir.join(".cache/acp-gateway/agents");
    assert_eq!(
        all(&agents),
        [agents.join("x@1.0").join(target()).join("run")]
    );
}

#[tokio::test]
async fn an_agent_goes_beside_what_was_left_half_done() {
    let registry = Registry::new().await;
    registry.builds("/agent", program(), json!({ "cmd": format!("agent{EXE}") }));
    let workspace = Workspace::empty();
    let broken = installed(&workspace);
    std::fs::create_dir_all(broken.join("half")).unwrap();
    for _ in 0..2 {
        let mut gateway = registry.start(&workspace, &["--agent-info"]).await;
        gateway.agent().await.exit(1).await;
        gateway.finish().await;
    }
    assert_eq!(registry.files.asked("/agent"), 1);
    let beside = broken.with_file_name(format!("{}-2", target()));
    assert!(beside.join(format!("agent{EXE}")).is_file());
    assert!(broken.join("half").exists());
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_warning_of_unzip_is_no_failure() {
    let registry = Registry::new().await;
    // It says that there is something in front.
    let archive = [b"extra".to_vec(), zip()].concat();
    registry.builds("/a.zip", archive, json!({ "cmd": "bin/agent" }));
    let workspace = Workspace::empty();
    let mut gateway = registry.start(&workspace, &["--agent-info"]).await;
    gateway.agent().await.exit(1).await;
    gateway.finish().await;
}
