//! Finding the program an agent's command names, and starting it.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};

use tokio::process::{Child, Command};

use crate::endpoint::MACHINE_SESSION_ENV;

/// What Windows adds to a program's name, when the machine does not say.
const WINDOWS_ENDINGS: &str = ".COM;.EXE;.BAT;.CMD";

/// How an agent is started.
#[derive(Clone, Debug, Default)]
pub struct Launch {
    /// The program and its arguments.
    pub command: Vec<String>,
    /// Its environment, on top of this process's own.
    pub env: Vec<(String, String)>,
    /// The directory it works in.
    pub folder: PathBuf,
}

impl Launch {
    /// Starts the agent with its three streams to this process.
    pub(crate) fn start(&self) -> std::io::Result<Child> {
        let mut command = self.command()?;
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
    }

    /// Runs it with this process's own terminal until it ends.
    pub async fn at_terminal(&self) -> std::io::Result<ExitStatus> {
        Owned::new(self.command()?.spawn()?).wait().await
    }

    pub(crate) fn command(&self) -> std::io::Result<Command> {
        let (program, args) = self.command.split_first().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "there is no command")
        })?;
        // On Windows a name can stand for a batch file, which only its full
        // name starts. Elsewhere the system looks the name up itself.
        let found = if cfg!(windows) { find(program) } else { None };
        let mut command = Command::new(found.unwrap_or_else(|| program.into()));
        command
            .args(args)
            .envs(self.env.iter().map(|(name, value)| (name, value)))
            .env_remove(MACHINE_SESSION_ENV)
            .current_dir(&self.folder);
        Ok(command)
    }
}

/// Refuses a command that cannot be run. `from_registry` is whether the
/// registry says so, rather than whoever typed it.
pub fn check(command: &str, from_registry: bool) -> Result<(), String> {
    if find(command).is_some() {
        return Ok(());
    }
    let hint = if from_registry {
        format!("The registry says to run it as \"{command}\", which is not installed.")
    } else {
        format!(
            "If \"{command}\" is an ACP registry agent id, run it with --agent {command} (--list-agents shows what is published)."
        )
    };
    Err(format!("Agent command \"{command}\" was not found. {hint}"))
}

/// The file a command names: a path as it is, a name along `PATH`.
pub fn find(command: &str) -> Option<PathBuf> {
    let is_path = command.contains('/') || (cfg!(windows) && command.contains('\\'));
    if is_path {
        return Some(PathBuf::from(command)).filter(|path| path.exists());
    }
    along(&std::env::var_os("PATH")?, command, &endings())
}

/// The program called `name` in the folder that `program` is in.
pub fn beside(program: &Path, name: &str) -> Option<PathBuf> {
    along(program.parent()?.as_os_str(), name, &endings())
}

/// What this machine adds to a program's name.
fn endings() -> String {
    if !cfg!(windows) {
        return String::new();
    }
    std::env::var("PATHEXT").unwrap_or_else(|_| WINDOWS_ENDINGS.into())
}

/// Looks for `command` in the folders of `path`, with each of `endings` unless
/// it has one of them already.
fn along(path: &OsStr, command: &str, endings: &str) -> Option<PathBuf> {
    let lower = command.to_lowercase();
    let all = || endings.split(';').filter(|ending| !ending.is_empty());
    let mut endings: Vec<&str> = all().collect();
    if endings.is_empty() || all().any(|ending| lower.ends_with(&ending.to_lowercase())) {
        endings = vec![""];
    }
    std::env::split_paths(path)
        .filter(|folder| folder != Path::new(""))
        .flat_map(|folder| {
            endings
                .iter()
                .map(move |ending| folder.join(format!("{command}{ending}")))
                .collect::<Vec<_>>()
        })
        .find(|file| file.is_file())
}

/// How often to look whether the killer is done.
#[cfg(windows)]
const A_MOMENT: std::time::Duration = std::time::Duration::from_millis(10);

/// A program that is asked to end when nobody needs it any more, however that
/// comes about. One that ignores its closed stdin, or reads the terminal, would
/// go on for ever.
pub(crate) struct Owned {
    child: Child,
    asked: bool,
    /// What ends it, with everything it started, and until when that may take.
    #[cfg(windows)]
    killer: Option<(std::process::Child, std::time::Instant)>,
}

impl Owned {
    pub(crate) fn new(child: Child) -> Self {
        Self {
            child,
            asked: false,
            #[cfg(windows)]
            killer: None,
        }
    }

    pub(crate) async fn wait(&mut self) -> std::io::Result<ExitStatus> {
        let status = self.child.wait().await;
        #[cfg(windows)]
        while self.is_being_ended() {
            tokio::time::sleep(A_MOMENT).await;
        }
        status
    }

    /// Whether the killer is still at work.
    #[cfg(windows)]
    fn is_being_ended(&mut self) -> bool {
        self.killer.as_mut().is_some_and(|(killer, until)| {
            matches!(killer.try_wait(), Ok(None)) && std::time::Instant::now() < *until
        })
    }

    pub(crate) fn end(&mut self) {
        // Once only: some agents take a second time for "at once".
        if !std::mem::replace(&mut self.asked, true) {
            #[cfg(unix)]
            end(&self.child);
            #[cfg(windows)]
            {
                let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
                self.killer = end(&mut self.child).map(|killer| (killer, until));
            }
        }
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        self.end();
        // Nobody waited for it, so the gateway may be about to exit: a console
        // that closes would take the killer along before it has done its work.
        #[cfg(windows)]
        while self.is_being_ended() {
            std::thread::sleep(A_MOMENT);
        }
    }
}

/// Asks a program to end.
#[cfg(unix)]
fn end(child: &Child) {
    if let Some(process) = child
        .id()
        .and_then(|id| rustix::process::Pid::from_raw(id.try_into().ok()?))
    {
        let _gone = rustix::process::kill_process(process, rustix::process::Signal::TERM);
    }
}

/// Ends a program and everything it started: a batch file runs its program as
/// a child, which would go on with nobody to talk to. Returns what does it.
#[cfg(windows)]
fn end(child: &mut Child) -> Option<std::process::Child> {
    let killer = std::process::Command::new("taskkill")
        .args(["/pid", &child.id()?.to_string(), "/T", "/F"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    if killer.is_err() {
        let _gone = child.start_kill();
    }
    killer.ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_looked_for_along_the_path() {
        let temp = tempfile::TempDir::new().unwrap();
        let [first, second] = ["first", "second"].map(|name| temp.path().join(name));
        std::fs::create_dir_all(first.join("tool")).unwrap();
        std::fs::create_dir(&second).unwrap();
        for file in ["tool", "run.cmd", "run.exe", "both"] {
            std::fs::write(second.join(file), "").unwrap();
        }
        std::fs::write(first.join("both"), "").unwrap();
        let path = std::env::join_paths([Path::new(""), &first, &second]).unwrap();
        for (command, endings, found) in [
            ("tool", "", Some("tool")),
            ("gone", "", None),
            ("run", ".exe;;.cmd", Some("run.exe")),
            ("run.cmd", ".EXE;.CMD", Some("run.cmd")),
            ("run", "", None),
        ] {
            let found = found.map(|name| second.join(name));
            assert_eq!(along(&path, command, endings), found, "{command}");
        }
        assert_eq!(along(&path, "both", ""), Some(first.join("both")));
    }

    #[test]
    fn a_command_that_cannot_run_is_refused() {
        let this = std::env::current_exe().unwrap();
        assert_eq!(check(this.to_str().unwrap(), false), Ok(()));
        let typed = check("no-such-agent", false).unwrap_err();
        assert!(typed.contains("was not found. If \"no-such-agent\" is an ACP registry agent id, run it with --agent no-such-agent"));
        let listed = check("./gone", true).unwrap_err();
        assert!(
            listed.ends_with("The registry says to run it as \"./gone\", which is not installed.")
        );
        assert!(Launch::default().start().is_err());
    }
}
