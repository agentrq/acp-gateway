//! What npm's `npx` has, and what it got wrong.

use std::path::{Component, Path, PathBuf};
use std::process::Stdio;

use serde_json::Value;

use crate::install;
use crate::json;
use crate::launch::{Launch, Owned};
use crate::process;

/// Prints the `PATH` that npx gives a package's command.
const PRINT_PATH: &str = "process.stdout.write(process.env.PATH || '')";

/// Whether npx has the package already. With `--no` it refuses one it would
/// have to install.
pub async fn holds(package: &str) -> bool {
    run(&["--no", "-p", package, "--", "node", "-e", ""])
        .await
        .is_some()
}

/// How to start a package whose command npm left out, as it does for some: npx
/// then says "not found" however often it is started. Nothing when the command
/// is there. With `-y` for `way` it installs the package, as its first start would.
pub async fn unlinked(way: &str, package: &str) -> Option<Vec<String>> {
    let path = run(&[way, "-p", package, "--", "node", "-e", PRINT_PATH]).await?;
    let program = program(&path, package)?;
    let program_text = program.to_string_lossy().into_owned();
    Some(if is_script(&program) {
        vec!["node".into(), program_text]
    } else {
        vec![program_text]
    })
}

/// What npx prints, when it ends well.
async fn run(args: &[&str]) -> Option<String> {
    // What is only asked about runs in a folder of the gateway's own, where a
    // copy that belongs to the project here is out of reach.
    let own = Some(install::cache())
        .filter(|folder| args.first() == Some(&"--no") && std::fs::create_dir_all(folder).is_ok());
    let folder = own.or_else(|| std::env::current_dir().ok())?;
    let npx = ["npx"].iter().chain(args);
    let launch = Launch {
        command: npx.map(|&word| word.to_owned()).collect(),
        env: Vec::new(),
        folder,
    };
    let mut command = launch.command().ok()?;
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = command.spawn().ok()?;
    let stdout = child.stdout.take();
    let mut child = Owned::new(child);
    let (status, printed) = process::hear(stdout, child.wait()).await;
    let printed = || String::from_utf8_lossy(&printed).into_owned();
    status.ok()?.success().then(printed)
}

/// The package's name, without its version.
fn name(package: &str) -> &str {
    let at = package.char_indices().skip(1).find(|(_, c)| *c == '@');
    at.map_or(package, |(at, _)| &package[..at])
}

/// The program of `package` in the folder npx put first in `path`, unless its
/// command is there.
fn program(path: &str, package: &str) -> Option<PathBuf> {
    let commands = std::env::split_paths(path)
        .find(|folder| folder.ends_with(".bin") && folder.to_string_lossy().contains("_npx"))?;
    let name = name(package);
    let short = name.rsplit('/').next().unwrap_or(name);
    let folder = commands.parent()?.join(name);
    let described = std::fs::read_to_string(folder.join("package.json")).ok()?;
    let described: Value = json::read(&described)?;
    let (command, file) = match &described["bin"] {
        Value::String(file) => (short, file.as_str()),
        Value::Object(all) => {
            let (command, file) = all
                .get_key_value(short)
                .or_else(|| all.iter().next().filter(|_| all.len() == 1))?;
            (command.as_str(), file.as_str()?)
        }
        _ => return None,
    };
    let linked = |ending: &&str| commands.join(format!("{command}{ending}")).exists();
    if ["", ".cmd", ".ps1"].iter().any(linked) {
        return None;
    }
    let steps = Path::new(file).components();
    let stays = steps
        .clone()
        .all(|step| matches!(step, Component::Normal(_) | Component::CurDir));
    let file = steps.filter(|step| *step != Component::CurDir);
    let program = folder.join(file.collect::<PathBuf>());
    (stays && program.exists()).then_some(program)
}

/// Whether Node has to run it.
fn is_script(program: &Path) -> bool {
    let ending = program.extension().and_then(|ending| ending.to_str());
    if matches!(ending, Some("js" | "cjs" | "mjs")) {
        return true;
    }
    let mut start = Vec::new();
    if let Ok(program) = std::fs::File::open(program) {
        use std::io::Read as _;
        let _length = program.take(200).read_to_end(&mut start);
    }
    let first = start.split(|&byte| byte == b'\n').next();
    let first = String::from_utf8_lossy(first.unwrap_or_default()).into_owned();
    first.strip_prefix("#!").is_some_and(|runs| {
        runs.split(|c: char| !c.is_alphanumeric() && c != '_')
            .any(|word| word == "node")
    })
}

#[cfg(test)]
mod tests;
