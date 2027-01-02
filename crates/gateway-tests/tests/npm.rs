//! The npm packages: how they are put together, and the script that starts the
//! gateway's program from them.
#![allow(clippy::unwrap_used, reason = "a test's panic is its failure report")]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::TempDir;

const PLATFORMS: [&str; 5] = [
    "linux-x64",
    "linux-arm64",
    "darwin-arm64",
    "win32-x64",
    "win32-arm64",
];

fn script(name: &str) -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    root.join("npm").join(name)
}

/// The packages as npm would install them, with this text as each program.
fn installed(program: &str) -> TempDir {
    let folder = TempDir::new().unwrap();
    let (programs, scope) = (
        folder.path().join("programs"),
        folder.path().join("node_modules/@agentrq"),
    );
    std::fs::create_dir_all(&programs).unwrap();
    for platform in PLATFORMS {
        let end = if platform.starts_with("win") {
            ".exe"
        } else {
            ""
        };
        let name = format!("acp-gateway-{platform}{end}");
        std::fs::write(programs.join(name), program).unwrap();
    }
    let packed = Command::new("node")
        .arg(script("pack.cjs"))
        .arg("1.2.3-next.4")
        .args([&programs, &scope])
        .output()
        .unwrap();
    assert!(packed.status.success(), "{packed:?}");
    for platform in PLATFORMS {
        let to = scope.join(format!("acp-gateway-{platform}"));
        std::fs::rename(scope.join(platform), to).unwrap();
    }
    std::fs::rename(scope.join("main"), scope.join("acp-gateway")).unwrap();
    folder
}

fn read(folder: &TempDir, package: &str) -> Value {
    let file = format!("node_modules/@agentrq/{package}/package.json");
    let text = std::fs::read_to_string(folder.path().join(file)).unwrap();
    serde_json::from_str(&text).unwrap()
}

/// Starts the gateway on a machine that `as_if` makes of this one.
fn start(folder: &TempDir, as_if: &str) -> Command {
    let start = folder
        .path()
        .join("node_modules/@agentrq/acp-gateway/bin/acp-gateway.js");
    let code = format!(
        "const as = (name, value) => Object.defineProperty(process, name, {{ value }}); {as_if}; \
         process.argv.splice(1, 0, 'start'); require({});",
        Value::from(start.to_str().unwrap())
    );
    let mut command = Command::new("node");
    command.args(["-e", &code, "--", "a b", "--c"]);
    command
}

fn told(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn each_platform_has_its_package() {
    let folder = installed("");
    let main = read(&folder, "acp-gateway");
    assert_eq!(main["version"], "1.2.3-next.4");
    assert_eq!(main["bin"]["acp-gateway"], "bin/acp-gateway.js");
    let others = main["optionalDependencies"].as_object().unwrap();
    assert_eq!(others.len(), PLATFORMS.len());
    for platform in PLATFORMS {
        let name = format!("acp-gateway-{platform}");
        assert_eq!(others[&format!("@agentrq/{name}")], "1.2.3-next.4");
        let own = read(&folder, &name);
        let (os, cpu) = platform.split_once('-').unwrap();
        assert_eq!((&own["os"][0], &own["cpu"][0]), (&os.into(), &cpu.into()));
        assert_eq!(own["version"], "1.2.3-next.4");
    }
}

#[test]
fn a_machine_without_a_program_learns_what_runs_there() {
    let folder = installed("");
    for (as_if, says) in [
        (
            "as('platform', 'darwin'); as('arch', 'x64')",
            "for Intel Macs",
        ),
        (
            "as('platform', 'freebsd'); as('arch', 'x64')",
            "for freebsd-x64",
        ),
    ] {
        let output = start(&folder, as_if).output().unwrap();
        let why = told(&output);
        assert_eq!(output.status.code(), Some(1), "{why}");
        assert!(why.contains(says), "{why}");
        assert!(why.contains("npx @agentrq/acp-gateway@0.5"), "{why}");
    }
}

#[test]
fn a_package_that_npm_left_out_is_named() {
    let folder = installed("");
    let scope = folder.path().join("node_modules/@agentrq");
    for platform in PLATFORMS {
        std::fs::remove_dir_all(scope.join(format!("acp-gateway-{platform}"))).unwrap();
    }
    let output = start(&folder, "").output().unwrap();
    let why = told(&output);
    assert_eq!(output.status.code(), Some(1), "{why}");
    assert!(
        why.contains("npm did not install @agentrq/acp-gateway-"),
        "{why}"
    );
}

/// With and without the means to take the script's place.
#[cfg(unix)]
const WAYS: [&str; 2] = ["", "process.execve = undefined"];

#[cfg(unix)]
#[test]
fn the_program_gets_everything_and_its_end_shows() {
    use std::os::unix::process::ExitStatusExt as _;
    let folder = installed("#!/bin/sh\nprintf '%s|' \"$@\" \"$KEY\"\nexit 7\n");
    for way in WAYS {
        let output = start(&folder, way).env("KEY", "v").output().unwrap();
        assert_eq!(output.stdout, b"a b|--c|v|", "{}", told(&output));
        assert_eq!(output.status.code(), Some(7));
    }
    let folder = installed("#!/bin/sh\nkill -TERM $$\n");
    for way in WAYS {
        let status = start(&folder, way).status().unwrap();
        assert_eq!(status.signal(), Some(15));
    }
}

#[cfg(unix)]
#[test]
fn what_ends_the_script_reaches_the_program() {
    use std::io::{BufRead as _, BufReader};
    let folder = installed(
        "#!/bin/sh\ntrap 'echo ended; exit 3' TERM\necho ready\nwhile :; do sleep 0.05; done\n",
    );
    for way in WAYS {
        let mut script = start(&folder, way)
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(script.stdout.take().unwrap()).lines();
        assert_eq!(lines.next().unwrap().unwrap(), "ready");
        let id = script.id().to_string();
        let sent = Command::new("kill").args(["-TERM", &id]).status().unwrap();
        assert!(sent.success());
        assert_eq!(lines.next().unwrap().unwrap(), "ended");
        assert_eq!(script.wait().unwrap().code(), Some(3));
    }
}
