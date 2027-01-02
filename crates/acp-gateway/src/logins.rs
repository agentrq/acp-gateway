//! The logins to MCP servers, in one file that every gateway of this user
//! shares, also those that run on Node. A bridge reads it for every request.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::{Map, Value, json};
use url::Url;

use crate::config::McpServer;

/// What is kept of one login.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Login {
    /// Who the gateway is to the authorization server.
    pub client_id: String,
    /// Its secret, if it was given one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    /// How it was told to prove who it is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_method: Option<String>,
    /// Where tokens come from.
    pub token_endpoint: String,
    /// What the tokens are for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resource: Option<String>,
    /// What lets the gateway in.
    pub access_token: String,
    /// What a new access token is had for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    /// When the access token runs out, in milliseconds since 1970, if known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
}

impl Login {
    fn read(entry: &Value) -> Option<Self> {
        let text = |name: &str| entry.get(name).and_then(Value::as_str).map(str::to_owned);
        let expires_at = entry.get("expiresAt").and_then(whole);
        Some(Self {
            client_id: text("clientId").unwrap_or_default(),
            client_secret: text("clientSecret"),
            auth_method: text("authMethod"),
            token_endpoint: text("tokenEndpoint").unwrap_or_default(),
            resource: text("resource"),
            access_token: text("accessToken").filter(|token| !token.is_empty())?,
            refresh_token: text("refreshToken"),
            expires_at,
        })
    }
}

/// A number without what is behind its point.
pub(crate) fn whole(number: &Value) -> Option<u64> {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "one out of range is as good as the last one in it"
    )]
    number.as_f64().map(|number| number as u64)
}

/// Where a login is kept: what a bridge needs to find it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Place {
    /// The file.
    pub file: PathBuf,
    /// Its name in there.
    pub key: String,
}

impl Place {
    /// The login that is kept here now, as far as that can be told.
    pub fn login(&self) -> Option<Login> {
        self.kept().unwrap_or_default()
    }

    /// The login that is kept here now. An error is no sign-out: someone may be
    /// editing the file.
    pub fn kept(&self) -> Result<Option<Login>, String> {
        Ok(self.of(&read_strictly(&self.file)?))
    }

    fn of(&self, all: &Map<String, Value>) -> Option<Login> {
        all.get(&self.key).and_then(Login::read)
    }

    /// Puts `new` in place of `old`. Where there is another one by now, or none
    /// as someone signed out, that stays. Says whether it did.
    pub async fn replace(&self, old: &Login, new: &Login) -> Result<bool, String> {
        let _held = lock(&self.file, Patience::STORE).await?;
        let all = read_strictly(&self.file)?;
        if self.of(&all).as_ref() != Some(old) {
            return Ok(false);
        }
        self.write(all, new)?;
        Ok(true)
    }

    /// Keeps `login` here, whatever was here before.
    pub async fn save(&self, login: &Login) -> Result<(), String> {
        let _held = lock(&self.file, Patience::STORE).await?;
        // What others saved is not lost to a file with a mistake in it.
        self.write(read_strictly(&self.file)?, login)
    }

    fn write(&self, mut all: Map<String, Value>, login: &Login) -> Result<(), String> {
        all.insert(self.key.clone(), json!(login));
        write(&self.file, &all)
    }

    /// Takes out the login that is here, and the one under `other`. Says which
    /// of them there were.
    pub async fn forget(&self, other: Option<&str>) -> Result<(bool, bool), String> {
        let _held = lock(&self.file, Patience::STORE).await?;
        let mut all = read_strictly(&self.file)?;
        let own = all.shift_remove(&self.key).is_some();
        let other = other.is_some_and(|key| all.shift_remove(key).is_some());
        if own || other {
            write(&self.file, &all)?;
        }
        Ok((own, other))
    }

    /// Makes sure that only one gateway gets a new token for this login: most
    /// authorization servers take a refresh token once, and some end the login
    /// when it comes again.
    pub async fn refreshing(&self) -> Result<Lock, String> {
        use std::fmt::Write as _;
        let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, self.key.as_bytes());
        let mut name = self.file.clone().into_os_string();
        let short = digest.as_ref()[..8].iter();
        let hex = short.fold(String::new(), |mut hex, byte| {
            let _never = write!(hex, "{byte:02x}");
            hex
        });
        name.push(format!(".{hex}"));
        lock(Path::new(&name), Patience::REFRESH).await
    }
}

/// The file the logins are in: with the user's settings and not in a cache, as
/// losing it means signing in again.
pub fn file() -> PathBuf {
    let file = file_of(cfg!(windows), |name| {
        std::env::var_os(name).filter(|value| !value.is_empty())
    });
    // A bridge runs in the agent's folder.
    std::path::absolute(&file).unwrap_or(file)
}

fn file_of(windows: bool, env: impl Fn(&str) -> Option<std::ffi::OsString>) -> PathBuf {
    let home = || std::env::home_dir().unwrap_or_default();
    let base = if windows {
        env("APPDATA").map_or_else(|| home().join("AppData").join("Roaming"), PathBuf::from)
    } else {
        env("XDG_CONFIG_HOME").map_or_else(|| home().join(".config"), PathBuf::from)
    };
    base.join("acp-gateway").join("mcp-oauth.json")
}

/// The name a server's login is kept under: its URL as it is in `.mcp.json`.
/// AgentRQ has one for all workspaces, where the token says which of them it is
/// for, so there the file and the entry belong to it.
pub fn key(server: &McpServer) -> String {
    let url = server.url.clone().unwrap_or_default();
    if is_shared(&url) {
        json!([url, server.source.to_string_lossy(), server.name]).to_string()
    } else {
        url
    }
}

fn is_shared(url: &str) -> bool {
    Url::parse(url).is_ok_and(|url| url.path().trim_end_matches('/') == "/mcp/workspace")
}

/// Every login; none when the file is missing or cannot be read.
pub fn read(file: &Path) -> Map<String, Value> {
    read_strictly(file).unwrap_or_default()
}

/// Every login; none when the file is missing.
fn read_strictly(file: &Path) -> Result<Map<String, Value>, String> {
    let failed = |why: String| format!("Could not read {}: {why}", file.display());
    match std::fs::read_to_string(file) {
        Ok(text) => serde_json::from_str(&text).map_err(|error| failed(error.to_string())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
        Err(error) => Err(failed(error.to_string())),
    }
}

fn write(file: &Path, all: &Map<String, Value>) -> Result<(), String> {
    let failed = |error: std::io::Error| format!("Could not save {}: {error}", file.display());
    let text = serde_json::to_string_pretty(all).map_err(|error| error.to_string())?;
    // Written whole and then moved: a crash never leaves half a file.
    let mut new = file.as_os_str().to_owned();
    new.push(format!(".{}.{}.tmp", std::process::id(), random()));
    let new = PathBuf::from(new);
    let written = create(&new, &text).and_then(|()| std::fs::rename(&new, file));
    written.map_err(|error| {
        let _gone = std::fs::remove_file(&new);
        failed(error)
    })
}

/// Creates a file that only this user can read, unless there is one.
fn create(file: &Path, text: &str) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(file)?.write_all(text.as_bytes())
}

fn create_folder(folder: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(folder)
}

/// 128 random bits as text.
fn random() -> String {
    let mut bytes = [0; 16];
    // Its process and time still tell one from another.
    let _ = aws_lc_rs::rand::fill(&mut bytes);
    format!("{:032x}", u128::from_ne_bytes(bytes))
}

/// The time in milliseconds since 1970.
pub fn now() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |since| {
        u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
    })
}

/// How long a lock is waited for, and how old one is that was left behind.
#[derive(Clone, Copy)]
struct Patience {
    wait: Duration,
    stale: Duration,
}

impl Patience {
    /// For as long as it takes to write a file. One that was left behind is
    /// waited out.
    const STORE: Self = Self {
        wait: Duration::from_secs(12),
        stale: Duration::from_secs(10),
    };
    /// For as long as an authorization server may take to answer.
    const REFRESH: Self = Self {
        wait: Duration::from_secs(65),
        stale: Duration::from_secs(60),
    };
}

/// A file that only one process can have. It is gone once this is dropped.
#[derive(Debug)]
pub struct Lock {
    file: PathBuf,
    owner: String,
}

impl Lock {
    /// Nothing when someone has it.
    fn take(file: PathBuf) -> std::io::Result<Option<Self>> {
        let owner = random();
        let holder = json!({ "pid": std::process::id(), "timestamp": now(), "owner": owner });
        match create(&file, &holder.to_string()) {
            Ok(()) => Ok(Some(Self { file, owner })),
            Err(error) if is_taken(&error) => Ok(None),
            Err(error) => Err(error),
        }
    }
}

/// Windows does not let anyone near a file while it is being removed.
fn is_taken(error: &std::io::Error) -> bool {
    use std::io::ErrorKind::{AlreadyExists, PermissionDenied};
    error.kind() == AlreadyExists || (cfg!(windows) && error.kind() == PermissionDenied)
}

impl Drop for Lock {
    fn drop(&mut self) {
        // It is someone else's by now if this took too long.
        remove_of(&self.file, &self.owner);
    }
}

fn holder(file: &Path) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(file).ok()?).ok()
}

fn remove_of(file: &Path, owner: &str) {
    if holder(file).is_some_and(|holder| holder["owner"] == owner) {
        let _gone = std::fs::remove_file(file);
    }
}

/// A lock whose holder is gone.
struct LeftBehind {
    /// Whose it was, where it says so.
    owner: Option<String>,
}

fn left_behind(file: &Path, stale: Duration) -> Option<LeftBehind> {
    let old = |at: u64| u128::from(now().abs_diff(at)) >= stale.as_millis();
    let held = holder(file).unwrap_or_default();
    if let (Some(pid), Some(at)) = (held["pid"].as_u64(), held["timestamp"].as_u64()) {
        let gone = old(at) || !is_alive(pid);
        return gone.then(|| LeftBehind {
            owner: held["owner"].as_str().map(str::to_owned),
        });
    }
    // Whoever made it may be about to write into it.
    let changed = std::fs::symlink_metadata(file).ok()?.modified().ok()?;
    let changed = changed.duration_since(UNIX_EPOCH).unwrap_or_default();
    old(u64::try_from(changed.as_millis()).unwrap_or_default())
        .then_some(LeftBehind { owner: None })
}

#[cfg(unix)]
fn is_alive(pid: u64) -> bool {
    let pid = i32::try_from(pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw);
    pid.is_some_and(|pid| rustix::process::test_kill_process(pid) != Err(rustix::io::Errno::SRCH))
}

/// There its age alone has to tell.
#[cfg(not(unix))]
fn is_alive(_pid: u64) -> bool {
    true
}

fn remove_left_behind(file: &Path, lock: &LeftBehind) {
    match &lock.owner {
        Some(owner) => remove_of(file, owner),
        None => {
            let _gone = std::fs::remove_file(file);
        }
    }
}

/// Removes a lock that was left behind. Of two who do so at once, one could
/// remove the lock the other has just taken; so this needs a lock of its own.
fn reclaim(file: &Path, stale: Duration) -> std::io::Result<()> {
    let own = with_ending(file, ".reclaim");
    if let Some(_held) = Lock::take(own.clone())? {
        if let Some(lock) = left_behind(file, stale) {
            remove_left_behind(file, &lock);
        }
    } else if let Some(lock) = left_behind(&own, stale) {
        remove_left_behind(&own, &lock);
    }
    Ok(())
}

fn with_ending(file: &Path, ending: &str) -> PathBuf {
    let mut name = file.as_os_str().to_owned();
    name.push(ending);
    name.into()
}

async fn lock(file: &Path, patience: Patience) -> Result<Lock, String> {
    let path = with_ending(file, ".lock");
    let failed = |error: std::io::Error| format!("Could not lock {}: {error}", file.display());
    create_folder(path.parent().unwrap_or(Path::new("."))).map_err(failed)?;
    let until = tokio::time::Instant::now() + patience.wait;
    let mut pause = Duration::from_millis(10);
    loop {
        if let Some(lock) = Lock::take(path.clone()).map_err(failed)? {
            return Ok(lock);
        }
        if left_behind(&path, patience.stale).is_some() {
            reclaim(&path, patience.stale).map_err(failed)?;
        }
        if tokio::time::Instant::now() >= until {
            return Err(format!(
                "Could not lock the MCP token store ({}) within {} ms.",
                file.display(),
                patience.wait.as_millis()
            ));
        }
        // Not in step with the others that wait.
        let more = u32::from(random().as_bytes()[0] % 8) + 8;
        tokio::time::sleep(pause * more / 8).await;
        pause = (pause * 2).min(Duration::from_millis(100));
    }
}

#[cfg(test)]
mod tests;
