//! Gets a registry agent onto this machine, and says how to start it.
//!
//! This is the one place where a stranger's program is downloaded and run, so
//! it is strict: one is only installed when the registry has a checksum for it
//! that the download matches, unless the person says otherwise.

use std::io::Write as _;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use aws_lc_rs::digest;

use crate::endpoint::node_platform;
use crate::http;
use crate::log::{debug, say};
use crate::npx;
use crate::process;
use crate::progress::Progress;
use crate::registry::{Agent, Binary, Package, Registry};

/// How long the folders may be in use: by another gateway that installs the
/// same, and on Windows by a virus scanner that reads a file in one.
const IN_USE: Duration = Duration::from_secs(if cfg!(windows) { 20 } else { 1 });
/// How old a lock is that nobody holds any more: it is needed for two renames.
const LOCKED: Duration = Duration::from_secs(10);
/// How old a folder is that no gateway gets an agent ready in any more.
const ABANDONED: Duration = Duration::from_secs(24 * 60 * 60);

/// How an agent of the registry is started.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    /// The program and its arguments.
    pub command: Vec<String>,
    /// Its environment.
    pub env: Vec<(String, String)>,
}

/// How an agent may be got.
#[derive(Clone, Debug)]
pub struct Terms {
    /// The machine it has to run on, as the registry names it.
    pub target: Option<String>,
    /// Where downloaded agents are kept.
    pub cache: PathBuf,
    /// Whether one without a checksum may be installed.
    pub unverified: bool,
    /// Whether anything may be installed.
    pub install: bool,
}

/// Where downloaded agents are kept on this machine.
pub fn cache() -> PathBuf {
    let cache = cache_of(cfg!(windows), |name| {
        std::env::var_os(name).filter(|value| !value.is_empty())
    });
    // The agent may run in another folder than this does.
    std::path::absolute(&cache).unwrap_or(cache)
}

fn cache_of(windows: bool, env: impl Fn(&str) -> Option<std::ffi::OsString>) -> PathBuf {
    let home = || std::env::home_dir().unwrap_or_default();
    let base = if windows {
        env("LOCALAPPDATA").map_or_else(|| home().join("AppData").join("Local"), PathBuf::from)
    } else {
        env("XDG_CACHE_HOME").map_or_else(|| home().join(".cache"), PathBuf::from)
    };
    base.join("acp-gateway").join("agents")
}

/// Says how to start the agent `id`, and installs it first where that is
/// needed. Nothing comes back for one that is not here and may not be installed.
///
/// A package goes before a download: npm and `PyPI` check what they serve, and
/// keep it themselves.
pub async fn find(registry: &Registry, id: &str, terms: &Terms) -> Result<Option<Found>, String> {
    let agent = registry.find(id).ok_or_else(|| {
        format!(
            "No agent \"{id}\" in the ACP registry. Run --list-agents to see what it publishes."
        )
    })?;
    let ways = &agent.distribution;
    if let Some(package) = &ways.npx {
        if !terms.install && !npx::holds(&package.package).await {
            return Ok(None);
        }
        let way = if terms.install { "-y" } else { "--no" };
        let unlinked = if terms.install {
            npx::unlinked(&package.package).await
        } else {
            None
        };
        if let Some(program) = unlinked {
            say(&format!(
                "[registry] npm installed \"{}\" without its command; running its program directly: {}",
                package.package,
                program.last().map_or("", String::as_str)
            ));
            return Ok(Some(Found {
                command: [program, package.args.clone()].concat(),
                env: pairs(&package.env),
            }));
        }
        return Ok(Some(run_package(&["npx", way], package)));
    }
    if let Some(package) = &ways.uvx {
        let offline: &[&str] = if terms.install {
            &["uvx"]
        } else {
            &["uvx", "--offline"]
        };
        return Ok(Some(run_package(offline, package)));
    }
    let build = terms.target.as_ref().and_then(|target| {
        let build = ways.binary.get(target)?;
        Some((target, build))
    });
    let Some((target, build)) = build else {
        let machine = terms
            .target
            .clone()
            .unwrap_or_else(|| node_platform(std::env::consts::OS, std::env::consts::ARCH));
        let published = if ways.binary.is_empty() {
            "nothing"
        } else {
            "binary"
        };
        return Err(format!(
            "The ACP registry publishes no build of \"{id}\" for {machine} (it publishes: {published})."
        ));
    };
    download(agent, target, build, terms).await
}

fn run_package(runner: &[&str], package: &Package) -> Found {
    let runner = runner.iter().map(|&word| word.to_owned());
    let all = runner.chain([package.package.clone()]);
    Found {
        command: all.chain(package.args.iter().cloned()).collect(),
        env: pairs(&package.env),
    }
}

fn pairs(env: &std::collections::BTreeMap<String, String>) -> Vec<(String, String)> {
    let pairs = env.iter();
    pairs
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

/// Makes the program for this machine ready to run.
async fn download(
    agent: &Agent,
    target: &str,
    build: &Binary,
    terms: &Terms,
) -> Result<Option<Found>, String> {
    let Agent { id, version, .. } = agent;
    // The version is part of the name, so that a new one goes beside the old.
    let folder = inside(&terms.cache, &format!("{id}@{version}"))
        .filter(|folder| folder.parent() == Some(&terms.cache))
        .ok_or_else(|| format!("The registry's name for \"{id}\" is no name for a folder."))?
        .join(target);
    let outside = || {
        format!(
            "Agent command \"{}\" points outside its install directory; refusing to run it.",
            build.cmd
        )
    };
    let program = inside(&folder, &build.cmd).ok_or_else(outside)?;
    let found = Found {
        command: [
            vec![program.to_string_lossy().into_owned()],
            build.args.clone(),
        ]
        .concat(),
        env: pairs(&build.env),
    };
    if program.exists() {
        debug(|| {
            format!(
                "[registry] Using cached {id} {version} from {}",
                folder.display()
            )
        });
        return Ok(Some(found));
    }
    if !terms.install {
        return Ok(None);
    }
    if build.sha256.is_none() && !terms.unverified {
        return Err(format!(
            "The ACP registry publishes no sha256 for \"{id}\" on this platform, so the download cannot be verified. Re-run with --allow-unverified-agent to install it anyway, or install the agent yourself and pass it after --."
        ));
    }

    say(&format!(
        "[registry] Downloading {id} {version} from {}",
        build.archive
    ));
    sweep(&terms.cache, target);
    // Beside its place, so that one step puts it there, whole or not at all.
    let staging = Staging::new(&folder).map_err(|why| cannot_write(&folder, &why))?;
    let kind = Kind::of(&build.archive);
    let archive = staging.0.join(kind.file());
    let sum = fetch(
        &build.archive,
        &archive,
        format!("[registry] {id} {version}"),
    )
    .await?;
    match &build.sha256 {
        Some(expected) if !expected.eq_ignore_ascii_case(&sum) => {
            return Err(format!(
                "Checksum mismatch for \"{id}\": the registry expects {} but {} produced {sum}. Refusing to run it.",
                expected.to_ascii_lowercase(),
                build.archive
            ));
        }
        Some(_) => {}
        None => say(&format!(
            "[registry] ⚠️  {id} publishes no checksum; installing it unverified at your request."
        )),
    }
    let unpacked = staging.0.join("agent");
    let staged = inside(&unpacked, &build.cmd).ok_or_else(outside)?;
    std::fs::create_dir(&unpacked).map_err(|why| cannot_write(&unpacked, &why))?;
    unpack(kind, &archive, &unpacked, &staged).await?;
    if !staged.exists() {
        return Err(format!(
            "The archive for \"{id}\" does not contain \"{}\" where the registry says it should.",
            build.cmd
        ));
    }
    make_runnable(&unpacked, &staged).map_err(|why| cannot_write(&staged, &why))?;
    put(&unpacked, &folder, &build.cmd, &staging.0.join("aside"))
        .await
        .map_err(|why| cannot_write(&folder, &why))?;
    say(&format!(
        "[registry] Installed {id} {version} to {}",
        folder.display()
    ));
    Ok(Some(found))
}

fn cannot_write(path: &Path, why: &std::io::Error) -> String {
    format!("Could not install the agent to {}: {why}", path.display())
}

/// The path `name` has in `folder`; nothing when it leads out of it, as it is a
/// stranger's text.
fn inside(folder: &Path, name: &str) -> Option<PathBuf> {
    let mut path = PathBuf::new();
    for part in Path::new(name).components() {
        match part {
            Component::Normal(part) => path.push(part),
            Component::CurDir => {}
            Component::ParentDir => {
                if !path.pop() {
                    return None;
                }
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    (path != Path::new("")).then(|| folder.join(path))
}

/// A folder to get an agent ready in, gone with this.
struct Staging(PathBuf);

impl Staging {
    fn new(place: &Path) -> std::io::Result<Self> {
        let mut random = [0; 8];
        let _ = aws_lc_rs::rand::fill(&mut random);
        let folder = beside(place, &format!("{:016x}", u64::from_ne_bytes(random)));
        std::fs::create_dir_all(&folder)?;
        Ok(Self(folder))
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        // Windows may need a moment until nothing in it is open.
        for _ in 0..20 {
            if std::fs::remove_dir_all(&self.0).is_ok() || !self.0.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// How a download is packed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Zip,
    /// Compressed in a way `tar` finds out itself.
    Tar,
    /// It is the program.
    Program,
}

impl Kind {
    fn of(url: &str) -> Self {
        let path = url.split(['?', '#']).next().unwrap_or_default();
        let path = path.to_ascii_lowercase();
        let ends = |endings: &[&str]| endings.iter().any(|ending| path.ends_with(ending));
        if ends(&[".zip"]) {
            Self::Zip
        } else if ends(&[".tar.gz", ".tgz", ".tar.bz2", ".tbz2"]) {
            Self::Tar
        } else {
            Self::Program
        }
    }

    fn file(self) -> &'static str {
        match self {
            Self::Zip => "archive.zip",
            Self::Tar => "archive.tar",
            Self::Program => "program",
        }
    }
}

/// Downloads `url` to `file`, and returns its SHA-256.
#[allow(clippy::format_collect)]
async fn fetch(url: &str, file: &Path, label: String) -> Result<String, String> {
    let failed = |error: reqwest::Error| {
        format!(
            "Failed to download {url}: {}",
            http::because(&error.without_url())
        )
    };
    let mut response = http::client()?.get(url).send().await.map_err(failed)?;
    if !response.status().is_success() {
        return Err(format!("Failed to download {url}: {}", response.status()));
    }
    let total = response.content_length();
    let mut progress = Progress::new(label);
    let mut sum = digest::Context::new(&digest::SHA256);
    let mut received = 0;
    let cannot = |why: std::io::Error| cannot_write(file, &why);
    let mut to = std::fs::File::create(file).map_err(cannot)?;
    progress.update(0, total);
    while let Some(chunk) = response.chunk().await.map_err(failed)? {
        to.write_all(&chunk).map_err(cannot)?;
        sum.update(&chunk);
        received += chunk.len() as u64;
        progress.update(received, total);
    }
    progress.finish(received);
    let sum = sum.finish();
    Ok(sum
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

/// Unpacks `archive` into `folder` with the system's own tools.
async fn unpack(kind: Kind, archive: &Path, folder: &Path, program: &Path) -> Result<(), String> {
    if kind == Kind::Program {
        let place = program.parent().unwrap_or(folder);
        return std::fs::create_dir_all(place)
            .and_then(|()| std::fs::rename(archive, program))
            .map_err(|why| cannot_write(program, &why));
    }
    // Named from where it runs: some tars take `C:` for another computer.
    let archive = Path::new("..").join(kind.file());
    let archive = archive.to_string_lossy();
    // Where `tar` is GNU's it cannot read a zip. Elsewhere it is bsdtar.
    let (tool, args) = if kind == Kind::Zip && cfg!(target_os = "linux") {
        ("unzip".into(), vec!["-q", "-o", &archive])
    } else {
        (tar(), vec!["-xf", &archive])
    };
    run_tool(&tool, &args, folder).await
}

/// The system's `tar`. On Windows another may come first that cannot read zips.
fn tar() -> PathBuf {
    let system = std::env::var_os("SystemRoot").filter(|_| cfg!(windows));
    system
        .map(|root| Path::new(&root).join("System32").join("tar.exe"))
        .filter(|tar| tar.exists())
        .unwrap_or_else(|| "tar".into())
}

/// A tool that is gone when this is, so that it puts nothing more into the
/// folder that is taken away next.
struct Unpacking(tokio::process::Child);

impl Drop for Unpacking {
    fn drop(&mut self) {
        let _gone = self.0.start_kill();
        for _ in 0..200 {
            if !matches!(self.0.try_wait(), Ok(None)) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

async fn run_tool(tool: &Path, args: &[&str], folder: &Path) -> Result<(), String> {
    let name = tool.file_stem().unwrap_or_default().to_string_lossy();
    let cannot = |why: std::io::Error| {
        format!(
            "Could not run \"{name}\" to unpack the agent archive: {why}. Install it, or install the agent yourself and pass it after --."
        )
    };
    let mut child = tokio::process::Command::new(tool)
        .args(args)
        .current_dir(folder)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(cannot)?;
    let stderr = child.stderr.take();
    let mut child = Unpacking(child);
    let (status, said) = process::hear(stderr, child.0.wait()).await;
    let status = status.map_err(cannot)?;
    if status.success() {
        return Ok(());
    }
    let code = status
        .code()
        .map_or_else(|| "null".into(), |code| code.to_string());
    Err(format!(
        "\"{name}\" failed to unpack the agent archive (code={code}): {}",
        String::from_utf8_lossy(&said).trim()
    ))
}

/// Not every archive says that a program is one, and some say that nothing may
/// be changed, which a folder that is to be moved must allow.
#[cfg(unix)]
fn make_runnable(folder: &Path, program: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    for path in [folder, program] {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
    }
    // It counts as installed from when it is in its place, whatever happens to
    // the machine then.
    std::fs::File::open(program)?.sync_all()
}

/// Windows has nothing that says so.
#[cfg(not(unix))]
#[allow(clippy::unnecessary_wraps)]
fn make_runnable(_folder: &Path, _program: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Puts what is ready in its place. Another gateway may have been faster, and
/// its agent may run already: that one stays. What has no program is no agent,
/// and goes to `aside`.
async fn put(ready: &Path, folder: &Path, cmd: &str, aside: &Path) -> std::io::Result<()> {
    let has_program = || inside(folder, cmd).is_some_and(|program| program.exists());
    let lock = beside(folder, "lock");
    let until = Instant::now() + IN_USE;
    loop {
        let Err(why) = std::fs::rename(ready, folder) else {
            return Ok(());
        };
        if has_program() {
            return Ok(());
        }
        // One at a time: what is moved away must not be what another gateway
        // has put there just now.
        if std::fs::create_dir(&lock).is_ok() {
            if folder.exists() && !has_program() {
                let _moved = std::fs::rename(folder, aside);
            }
            let put = std::fs::rename(ready, folder).is_ok();
            let _unlocked = std::fs::remove_dir(&lock);
            if put || has_program() {
                return Ok(());
            }
        } else if is_older(&lock, LOCKED) {
            let _unlocked = std::fs::remove_dir(&lock);
        }
        if Instant::now() >= until {
            return Err(why);
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The path of `folder` with `.` and this after it.
fn beside(folder: &Path, ending: &str) -> PathBuf {
    let mut name = folder.as_os_str().to_owned();
    name.push(".");
    name.push(ending);
    name.into()
}

fn is_older(folder: &Path, age: Duration) -> bool {
    let changed = std::fs::metadata(folder).and_then(|about| about.modified());
    changed.is_ok_and(|changed| changed.elapsed().is_ok_and(|elapsed| elapsed > age))
}

/// Removes what gateways left that were killed while they installed something.
fn sweep(cache: &Path, target: &str) {
    let entries = |folder: &Path| std::fs::read_dir(folder).into_iter().flatten().flatten();
    for left in entries(cache).flat_map(|agent| entries(&agent.path())) {
        let name = left.file_name();
        let ending = name.to_str().and_then(|name| name.strip_prefix(target));
        if ending.is_some_and(|ending| ending.starts_with('.')) && is_older(&left.path(), ABANDONED)
        {
            let _gone = std::fs::remove_dir_all(left.path());
        }
    }
}

#[cfg(test)]
mod tests;
