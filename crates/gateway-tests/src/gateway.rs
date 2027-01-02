//! The gateway under test, and the folder it runs in.

use std::path::{Path, PathBuf};
use std::process::Stdio;
#[cfg(unix)]
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::watch;

use crate::{Agent, Server, root, within};

/// Whether a variable would change what the gateway does: its own, Node's, and
/// those that send its requests to a proxy or change whom it trusts.
fn changes_the_gateway(name: &str) -> bool {
    let name = name.to_uppercase();
    let of = ["ACP_GATEWAY_", "AGENTRQ_", "NODE_", "SSL_CERT_"];
    of.iter().any(|prefix| name.starts_with(prefix)) || name.ends_with("_PROXY")
}

/// The program under test, which a relative path names from the repository's root.
fn program() -> PathBuf {
    let Some(given) = std::env::var_os("GATEWAY_UNDER_TEST") else {
        return built("acp-gateway").expect("run `cargo build --package acp-gateway` first");
    };
    let program = root().join(given);
    assert!(program.exists(), "{} is not there", program.display());
    program
}

/// The fake agent's program.
pub fn fake_agent() -> String {
    helper("fake-agent")
}

/// What starts a fake agent that goes on when it is asked to end, for as long
/// as its test has it.
#[cfg(unix)]
pub fn stubborn_agent() -> [String; 4] {
    let ignores = "trap '' TERM; exec \"$0\" \"$@\"";
    ["sh".into(), "-c".into(), ignores.into(), fake_agent()]
}

/// A program of this package.
fn helper(name: &str) -> String {
    let program = built(name).expect("cargo builds it with the tests");
    program.to_string_lossy().into_owned()
}

/// A program that cargo built in the same profile as the tests.
fn built(name: &str) -> Option<PathBuf> {
    let name = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    // Cargo leaves it in the profile's folder. How deep below that it puts the
    // tests themselves differs between its versions.
    let test = std::env::current_exe().unwrap();
    let mut beside = test.ancestors().skip(1).map(|folder| folder.join(&name));
    beside.find(|program| program.is_file())
}

/// Puts the fake agent at `path`. A copy cannot be run while another test
/// starts a process, which has the copy open for writing for a moment.
pub fn place_agent(path: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(fake_agent(), path).expect("a link");
    #[cfg(not(unix))]
    std::fs::copy(fake_agent(), path).expect("a copy");
}

/// A folder to run the gateway in, with a home of its own.
pub struct Workspace {
    temp: Arc<TempDir>,
    /// The folder itself, four levels below anything it shares.
    pub dir: PathBuf,
}

impl Workspace {
    /// A folder with no `.mcp.json` in reach.
    pub fn empty() -> Self {
        Self::named("workspace")
    }

    /// The same, with this name.
    pub fn named(name: &str) -> Self {
        let temp = TempDir::with_prefix("gateway-tests-").unwrap();
        let dir = temp.path().join("a").join("b").join("c").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(temp.path().join("home")).unwrap();
        // As the gateway sees it: macOS's temporary folder is behind a link.
        let dir = dunce(&dir);
        Self {
            temp: Arc::new(temp),
            dir,
        }
    }

    /// A folder whose `.mcp.json` names `server` as the workspace's.
    pub fn of(server: &Server) -> Self {
        Self::with(json!({ "agentrq-workspace": entry(server) }))
    }

    /// A folder with these MCP servers.
    pub fn with(servers: Value) -> Self {
        let workspace = Self::empty();
        workspace.write(".mcp.json", &json!({ "mcpServers": servers }).to_string());
        workspace
    }

    /// Writes a file, by its path from the folder.
    pub fn write(&self, name: &str, text: &str) -> PathBuf {
        let path = self.dir.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        path
    }

    /// The home folder the gateway is given.
    pub fn home(&self) -> PathBuf {
        self.temp.path().join("home")
    }
}

/// `.mcp.json`'s entry for a fake AgentRQ.
pub fn entry(server: &Server) -> Value {
    json!({ "type": "http", "url": format!("http://{}/mcp/workspace?token=secret-token", server.addr) })
}

/// The path with its links followed, without Windows' `\\?\` in front.
fn dunce(path: &Path) -> PathBuf {
    let path = std::fs::canonicalize(path).unwrap();
    let text = path.to_string_lossy();
    text.strip_prefix(r"\\?\")
        .map_or_else(|| path.clone(), PathBuf::from)
}

/// What one of its streams has said so far.
struct Output {
    text: Arc<Mutex<String>>,
    grew: watch::Receiver<bool>,
}

impl Output {
    fn of(mut stream: impl AsyncRead + Unpin + Send + 'static) -> Self {
        let text = Arc::new(Mutex::new(String::new()));
        let (more, grew) = watch::channel(false);
        let said = Arc::clone(&text);
        tokio::spawn(async move {
            let mut bytes = Vec::new();
            let mut chunk = vec![0; 16 * 1024];
            while let Ok(n @ 1..) = stream.read(&mut chunk).await {
                bytes.extend_from_slice(&chunk[..n]);
                *said.lock().unwrap() = plain(&String::from_utf8_lossy(&bytes));
                more.send(false).ok();
            }
            more.send(true).ok();
        });
        Self { text, grew }
    }

    fn now(&self) -> String {
        self.text.lock().unwrap().clone()
    }

    /// Waits for `text`, and returns everything said so far.
    async fn until(&mut self, text: &str) -> String {
        loop {
            self.grew.borrow_and_update();
            let now = self.now();
            if now.contains(text) {
                return now;
            }
            assert!(
                self.grew.changed().await.is_ok(),
                "never said {text:?}, only:\n{now}"
            );
        }
    }

    /// Waits until more than `length` was said, or says that it is over.
    async fn until_more(&mut self, length: usize) -> bool {
        loop {
            let over = *self.grew.borrow_and_update();
            if self.now().len() > length {
                return true;
            }
            if over || self.grew.changed().await.is_err() {
                return self.now().len() > length;
            }
        }
    }

    async fn all(mut self) -> String {
        while !*self.grew.borrow_and_update() {
            if self.grew.changed().await.is_err() {
                break;
            }
        }
        self.now()
    }
}

/// What can be read of `text`: a terminal is also told where to write and what
/// to clear, and ends its lines its own way.
fn plain(text: &str) -> String {
    let mut parts = text.split("\x1b[");
    let mut plain = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        let end = part.find(|c: char| c.is_ascii_alphabetic());
        plain.push_str(end.map_or("", |end| &part[end + 1..]));
    }
    plain.replace("\r\n", "\n")
}

/// What is left of a gateway that has ended.
#[derive(Debug)]
pub struct Finished {
    /// Its exit code, which a process ended by a signal does not have.
    pub code: Option<i32>,
    /// All it wrote to stdout.
    pub stdout: String,
    /// All it wrote to stderr.
    pub stderr: String,
}

/// What of a gateway is at a terminal.
#[cfg(unix)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum At {
    /// Its stdin and its stderr.
    Terminal,
    /// Both, but it runs in the background there.
    Background,
    /// Only its stdin.
    Stdin,
    /// Only its stderr.
    Stderr,
}

/// A running gateway.
pub struct Gateway {
    child: Child,
    /// How much of stdout was read by lines.
    read: usize,
    stdout: Output,
    stderr: Output,
    stdin: Option<ChildStdin>,
    agents: TcpListener,
    /// Types at its terminal, if it has one.
    #[cfg(unix)]
    keys: Option<std::fs::File>,
    #[cfg(unix)]
    typing: Option<(Sender<String>, Receiver<()>)>,
    /// Its folder, which has to outlive it.
    _folder: Arc<TempDir>,
}

impl Gateway {
    /// Runs the gateway in `workspace` with `args`.
    pub async fn start(workspace: &Workspace, args: &[&str]) -> Self {
        Self::start_with(workspace, args, &[]).await
    }

    /// Runs the gateway in `workspace` with the fake agent after `args`.
    pub async fn bridge(workspace: &Workspace, args: &[&str]) -> Self {
        let agent = fake_agent();
        Self::start(workspace, &[args, &["--", &agent]].concat()).await
    }

    /// Runs the gateway with the fake agent after `args`, at a terminal where
    /// someone can [`type_`](Self::type_). What it says on stderr goes there.
    #[cfg(unix)]
    pub async fn at_terminal(workspace: &Workspace, args: &[&str]) -> Self {
        Self::at(At::Terminal, workspace, args).await
    }

    /// The same with [`stubborn_agent`].
    #[cfg(unix)]
    pub async fn at_terminal_with_stubborn_agent(workspace: &Workspace) -> Self {
        let agent = stubborn_agent();
        let [shell, c, script, fake] = agent.each_ref().map(String::as_str);
        let args = ["--", shell, c, script, fake];
        Self::spawn_at(At::Terminal, workspace, &args).await
    }

    /// The same with the fake agent, for a gateway that is less at the terminal
    /// than that.
    #[cfg(unix)]
    pub async fn at(place: At, workspace: &Workspace, args: &[&str]) -> Self {
        let agent = fake_agent();
        let args = [args, &["--", &agent]].concat();
        Self::spawn_at(place, workspace, &args).await
    }

    #[cfg(unix)]
    async fn spawn_at(place: At, workspace: &Workspace, args: &[&str]) -> Self {
        use rustix::pty;
        let flags = pty::OpenptFlags::RDWR | pty::OpenptFlags::NOCTTY;
        let ours = pty::openpt(flags).unwrap();
        rustix::io::fcntl_setfd(&ours, rustix::io::FdFlags::CLOEXEC).unwrap();
        pty::grantpt(&ours).unwrap();
        pty::unlockpt(&ours).unwrap();
        let name = pty::ptsname(&ours, Vec::new()).unwrap();
        // Not for the gateways other tests start meanwhile: this terminal
        // would stay open until they end.
        let options = {
            use rustix::fs::OFlags;
            OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC
        };
        let theirs = rustix::fs::open(&*name, options, rustix::fs::Mode::empty()).unwrap();
        let ours = std::fs::File::from(ours);
        let stdin = match place {
            At::Stderr => Stdio::null(),
            _ => theirs.try_clone().unwrap().into(),
        };
        let stderr = match place {
            At::Stdin => Stdio::piped(),
            _ => theirs.into(),
        };
        let through = (place == At::Background).then_some("in-background");
        let mut gateway = Self::spawn(workspace, args, &[], stdin, stderr, through).await;
        if place != At::Stdin {
            gateway.stderr = Output::of(tokio::fs::File::from_std(ours.try_clone().unwrap()));
        }
        let mut terminal = ours.try_clone().unwrap();
        let (typing, to_type) = channel::<String>();
        let (done, typed) = channel();
        // A terminal takes only so much at once, on macOS a thousand keys. The
        // test has to go on reading meanwhile, or the gateway could not show them.
        std::thread::spawn(move || {
            use std::io::Write as _;
            while let Ok(keys) = to_type.recv() {
                if terminal.write_all(keys.as_bytes()).is_err() || done.send(()).is_err() {
                    break;
                }
            }
        });
        gateway.keys = Some(ours);
        gateway.typing = Some((typing, typed));
        gateway
    }

    /// Types at its terminal. What it cannot take at once follows as it can.
    #[cfg(unix)]
    pub fn type_(&self, keys: &str) {
        let (typing, typed) = self.typing.as_ref().expect("it has a terminal");
        // What was not waited for before.
        while typed.try_recv().is_ok() {}
        typing.send(keys.to_owned()).unwrap();
        let _all = typed.recv_timeout(std::time::Duration::from_millis(200));
    }

    /// Whether its terminal takes whole lines and shows them, as a shell leaves it.
    #[cfg(unix)]
    pub fn takes_lines(&self) -> bool {
        use rustix::termios::LocalModes;
        let terminal = self.keys.as_ref().expect("it has a terminal");
        let modes = rustix::termios::tcgetattr(terminal).unwrap().local_modes;
        modes.contains(LocalModes::ICANON | LocalModes::ECHO | LocalModes::ISIG)
    }

    /// Has its terminal hand over keys as they are pressed, as a program that
    /// runs there may.
    #[cfg(unix)]
    pub fn take_keys(&self) {
        use rustix::termios::{OptionalActions, tcgetattr, tcsetattr};
        let terminal = self.keys.as_ref().expect("it has a terminal");
        let mut modes = tcgetattr(terminal).unwrap();
        modes.make_raw();
        tcsetattr(terminal, OptionalActions::Now, &modes).unwrap();
    }

    /// Runs the gateway with these variables besides its usual ones.
    pub async fn start_with(workspace: &Workspace, args: &[&str], env: &[(&str, &str)]) -> Self {
        Self::spawn(workspace, args, env, Stdio::null(), Stdio::piped(), None).await
    }

    /// Runs it as the program that an agent starts for an MCP server.
    pub async fn stdio(workspace: &Workspace, env: &[(&str, &str)]) -> Self {
        let args = ["--mcp-bridge"];
        Self::spawn(workspace, &args, env, Stdio::piped(), Stdio::piped(), None).await
    }

    /// Writes a line to its stdin.
    pub async fn tell(&mut self, line: &str) {
        let stdin = self.stdin.as_mut().expect("its stdin is open");
        stdin
            .write_all(format!("{line}\n").as_bytes())
            .await
            .unwrap();
        stdin.flush().await.unwrap();
    }

    /// Closes its stdin.
    pub fn hang_up(&mut self) {
        self.stdin = None;
    }

    /// The next line it writes to stdout.
    pub async fn line(&mut self) -> String {
        loop {
            let all = self.stdout.now();
            if let Some(length) = all[self.read..].find('\n') {
                let line = all[self.read..][..length].to_owned();
                self.read += length + 1;
                return line;
            }
            let more = within("a line on stdout", self.stdout.until_more(all.len()));
            assert!(more.await, "stdout is over. It said:\n{}", self.said());
        }
    }

    /// `through` is the [`helper`] that starts it, if one does.
    async fn spawn(
        workspace: &Workspace,
        args: &[&str],
        env: &[(&str, &str)],
        stdin: Stdio,
        stderr: Stdio,
        through: Option<&str>,
    ) -> Self {
        let agents = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let program = program();
        let node = program.extension().is_some_and(|e| e == "js");
        let started: Vec<_> = through
            .map(|name| helper(name).into())
            .into_iter()
            .chain(node.then(|| "node".into()))
            .chain([program])
            .collect();
        let mut command = Command::new(&started[0]);
        command.args(&started[1..]);
        let home = workspace.home();
        for (name, _) in std::env::vars_os() {
            if changes_the_gateway(&name.to_string_lossy()) {
                command.env_remove(name);
            }
        }
        for name in [
            "HOME",
            "USERPROFILE",
            "APPDATA",
            "LOCALAPPDATA",
            "XDG_CONFIG_HOME",
            "XDG_CACHE_HOME",
        ] {
            command.env(name, &home);
        }
        let mut child = command
            .args(args)
            .envs(env.iter().copied())
            .env("FAKE_AGENT_ADDR", agents.local_addr().unwrap().to_string())
            .current_dir(&workspace.dir)
            .stdin(stdin)
            .stdout(Stdio::piped())
            .stderr(stderr)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let stdout = Output::of(child.stdout.take().unwrap());
        let stdin = child.stdin.take();
        let stderr = child.stderr.take();
        let stderr = stderr.map_or_else(|| Output::of(tokio::io::empty()), Output::of);
        Self {
            child,
            read: 0,
            stdout,
            stderr,
            stdin,
            agents,
            #[cfg(unix)]
            keys: None,
            #[cfg(unix)]
            typing: None,
            _folder: Arc::clone(&workspace.temp),
        }
    }

    /// The next agent the gateway starts.
    pub async fn agent(&mut self) -> Agent {
        let accepted = tokio::time::timeout(crate::patience(), self.agents.accept()).await;
        let Ok(accepted) = accepted else {
            panic!(
                "the gateway started no agent. It said:\n{}",
                self.stderr.now()
            );
        };
        let (socket, _) = accepted.unwrap();
        let _ = socket.set_nodelay(true);
        Agent::greet(socket).await
    }

    /// Waits for `text` on stderr, and returns all of stderr so far.
    pub async fn says(&mut self, text: &str) -> String {
        within(&format!("{text:?} on stderr"), self.stderr.until(text)).await
    }

    /// What it has written to stderr so far.
    pub fn said(&self) -> String {
        self.stderr.now()
    }

    /// Asks it to stop, as a supervisor does.
    #[cfg(unix)]
    pub async fn terminate(&self) {
        self.signal("TERM").await;
    }

    /// Sends it a signal, by its name without `SIG`.
    #[cfg(unix)]
    pub async fn signal(&self, name: &str) {
        let pid = self.child.id().expect("it is still running").to_string();
        let killed = Command::new("kill")
            .args([&format!("-{name}"), &pid])
            .status()
            .await
            .unwrap();
        assert!(killed.success());
    }

    /// Waits for it to end.
    pub async fn finish(mut self) -> Finished {
        let status = within("the gateway to end", self.child.wait())
            .await
            .unwrap();
        let stdout = within("the end of stdout", self.stdout.all()).await;
        let stderr = within("the end of stderr", self.stderr.all()).await;
        Finished {
            code: status.code(),
            stdout,
            stderr,
        }
    }
}
