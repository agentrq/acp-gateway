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
fn installed(program: impl AsRef<[u8]>) -> TempDir {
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
        std::fs::write(programs.join(name), &program).unwrap();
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
    command.env("LOCALAPPDATA", folder.path().join("local"));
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

/// What npx has installed, with a program for these platforms only.
fn by_npx(platforms: &[&str]) -> (TempDir, PathBuf) {
    let folder = installed("there");
    let npx = folder.path().join("_npx").join("0123");
    std::fs::create_dir_all(&npx).unwrap();
    let scope = folder.path().join("node_modules/@agentrq");
    for platform in PLATFORMS.iter().filter(|other| !platforms.contains(other)) {
        std::fs::remove_dir_all(scope.join(format!("acp-gateway-{platform}"))).unwrap();
    }
    std::fs::rename(folder.path().join("node_modules"), npx.join("node_modules")).unwrap();
    std::fs::write(npx.join("package-lock.json"), "{}").unwrap();
    (folder, npx)
}

/// Starts it on a linux-arm64 machine, after `first`. It is not to get as far as
/// to run a program.
fn start_by_npx(npx: &Path, first: &str) -> Command {
    let scope = npx.join("node_modules/@agentrq");
    let code = format!(
        "const fs = require('fs'), scope = {}, npx = {}; const own = scope + '/acp-gateway-linux-arm64'; \
         for (const [name, value] of [['platform', 'linux'], ['arch', 'arm64']]) \
           Object.defineProperty(process, name, {{ value }}); \
         process.execve = (file) => {{ console.log(fs.readFileSync(file, 'utf8')); process.exit(0); }}; \
         {first}; require(scope + '/acp-gateway/bin/acp-gateway.js');",
        Value::from(scope.to_str().unwrap()),
        Value::from(npx.to_str().unwrap()),
    );
    let mut command = Command::new("node");
    command.args(["-e", &code]);
    command
}

#[test]
fn npx_fetches_again_what_it_could_not_fetch() {
    let long_ago = "const old = new Date(Date.now() - 120000)";
    for first in [
        String::new(),
        // npm makes the folders before it fills them, and may be cut off.
        format!(
            "{long_ago}; fs.mkdirSync(own + '/bin', {{ recursive: true }}); fs.utimesSync(own, old, old)"
        ),
        format!(
            "{long_ago}; fs.mkdirSync(npx + '/concurrency.lock'); fs.utimesSync(npx + '/concurrency.lock', old, old)"
        ),
    ] {
        let (_folder, npx) = by_npx(&[]);
        let output = start_by_npx(&npx, &first).output().unwrap();
        let why = told(&output);
        assert_eq!(output.status.code(), Some(1), "{why}");
        assert!(why.contains("npx fetches it anew"), "{first}: {why}");
        // Another npx that waits for the lock needs the folder itself.
        assert_eq!(std::fs::read_dir(&npx).unwrap().count(), 0, "{first}");
    }
}

/// Two kinds of machine may share a home folder, and so what npx keeps there.
#[test]
fn another_machines_program_is_left_alone() {
    let (_folder, npx) = by_npx(&["linux-x64"]);
    let output = start_by_npx(&npx, "").output().unwrap();
    let why = told(&output);
    assert_eq!(output.status.code(), Some(1), "{why}");
    assert!(why.contains("npm_config_cache"), "{why}");
    assert_eq!(std::fs::read_dir(&npx).unwrap().count(), 2);
}

#[test]
fn an_install_that_goes_on_is_waited_for() {
    let (_folder, npx) = by_npx(&[]);
    let lock = npx.join("concurrency.lock");
    std::fs::create_dir(&lock).unwrap();
    let waiting = start_by_npx(&npx, "")
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_secs(1));
    let bin = npx.join("node_modules/@agentrq/acp-gateway-linux-arm64/bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(bin.join("acp-gateway"), "fetched").unwrap();
    std::fs::remove_dir(&lock).unwrap();
    let output = waiting.wait_with_output().unwrap();
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "fetched");

    // An npm without the lock: all there is to see is that it has just begun.
    let (_folder, npx) = by_npx(&[]);
    let output = start_by_npx(&npx, "fs.mkdirSync(own)").output().unwrap();
    assert!(told(&output).contains("in a minute"), "{}", told(&output));
    assert_eq!(std::fs::read_dir(&npx).unwrap().count(), 2);
}

/// Windows refuses the lock for a moment while another one gives it back, and of
/// several that find one left behind only the first can remove it.
#[test]
fn a_lock_that_others_take_too_is_no_failure() {
    let refuse = |times: &str| {
        format!(
            "const refuse = (code) => {{ throw Object.assign(new Error(code), {{ code }}); }}; \
             const make = fs.mkdirSync; let asked = 0; \
             fs.mkdirSync = (at, ...rest) => asked++ < {times} ? refuse('EPERM') : make(at, ...rest); \
             fs.rmdirSync = () => refuse('ENOENT')"
        )
    };
    let fetched = "; make(own + '/bin', { recursive: true }); \
         const show = fs.existsSync; fs.existsSync = (at) => { \
           if (asked > 3) fs.writeFileSync(own + '/bin/acp-gateway', 'fetched'); return show(at); }";
    let (_folder, npx) = by_npx(&[]);
    let output = start_by_npx(&npx, &(refuse("3") + fetched))
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&output.stdout);
    assert_eq!(said.trim(), "fetched", "{}", told(&output));

    // One that is refused for good is not tried for ever.
    let (_folder, npx) = by_npx(&[]);
    let output = start_by_npx(&npx, &refuse("Infinity")).output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(told(&output).contains("Delete "), "{}", told(&output));
}

/// npm moves a package away before it puts the next version there, which only
/// Windows would refuse.
#[test]
fn a_gateway_that_runs_is_not_in_npms_way() {
    let folder = installed(std::fs::read(gateway_tests::fake_agent()).unwrap());
    let test = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let as_if = if cfg!(windows) {
        ""
    } else {
        "as('platform', 'win32')"
    };
    let mut running = start(&folder, as_if)
        .env("FAKE_AGENT_ADDR", test.local_addr().unwrap().to_string())
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let (connection, _) = test.accept().unwrap();
    let scope = folder.path().join("node_modules/@agentrq");
    for platform in PLATFORMS {
        let package = scope.join(format!("acp-gateway-{platform}"));
        std::fs::rename(&package, scope.join(format!(".{platform}"))).unwrap();
    }
    assert!(running.try_wait().unwrap().is_none());
    drop(running.stdin.take());
    drop(connection);
    running.wait().unwrap();
}

/// What Windows does, as far as another system can show it.
#[cfg(unix)]
#[test]
fn on_windows_a_copy_runs() {
    let folder = installed("#!/bin/sh\necho \"$0\"\n");
    let copies = folder.path().join("local/acp-gateway/programs");
    let copy = copies.join("acp-gateway-1.2.3-next.4.exe");
    std::fs::create_dir_all(&copies).unwrap();
    std::fs::write(&copy, "broken").unwrap();
    let old = copies.join("acp-gateway-1.0.0.exe");
    let long_ago = std::time::SystemTime::UNIX_EPOCH;
    let file = std::fs::File::create(&old).unwrap();
    file.set_modified(long_ago).unwrap();
    for _ in 0..2 {
        let output = start(&folder, "as('platform', 'win32')").output().unwrap();
        let said = String::from_utf8_lossy(&output.stdout);
        assert_eq!(said.trim(), copy.to_str().unwrap(), "{}", told(&output));
    }
    assert!(!old.exists());
    // Its use shows, so that no other version takes it for an old one.
    let file = std::fs::File::options().write(true).open(&copy).unwrap();
    file.set_modified(long_ago).unwrap();
    drop(file);
    let output = start(&folder, "as('platform', 'win32')").output().unwrap();
    assert!(output.status.success(), "{}", told(&output));
    let used = std::fs::metadata(&copy).unwrap().modified().unwrap();
    assert!(used.elapsed().unwrap().as_secs() < 3600);
    // Where it may not run, npm's own does. Node throws some errors, others not.
    let thrown = "const own = require('child_process'), { spawn } = own; \
         own.spawn = (file, ...rest) => { \
           if (file.includes('acp-gateway/programs')) throw new Error('forbidden'); \
           return spawn(file, ...rest); \
         }; as('platform', 'win32')";
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o644);
    std::fs::set_permissions(&copy, mode).unwrap();
    for as_if in ["as('platform', 'win32')", thrown] {
        let output = start(&folder, as_if).output().unwrap();
        let said = String::from_utf8_lossy(&output.stdout);
        assert!(said.contains("node_modules"), "{}", told(&output));
    }
    // Without a place for it, npm's own runs.
    std::fs::remove_dir_all(folder.path().join("local")).unwrap();
    std::fs::write(folder.path().join("local"), "").unwrap();
    let output = start(&folder, "as('platform', 'win32')").output().unwrap();
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("node_modules"),
        "{output:?}"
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
    for signal in ["TERM", "INT", "HUP"] {
        ends_by(signal);
    }
}

#[cfg(unix)]
fn ends_by(signal: &str) {
    use std::io::{BufRead as _, BufReader};
    let folder = installed(format!(
        "#!/bin/sh\ntrap 'echo ended; exit 3' {signal}\necho ready\nwhile :; do sleep 0.05; done\n"
    ));
    for way in WAYS {
        let mut script = start(&folder, way)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(script.stdout.take().unwrap()).lines();
        assert_eq!(lines.next().unwrap().unwrap(), "ready");
        let id = script.id().to_string();
        let sent = Command::new("kill").args(["-s", signal, &id]).status();
        let sent = sent.unwrap();
        assert!(sent.success());
        assert_eq!(lines.next().unwrap().unwrap(), "ended");
        assert_eq!(script.wait().unwrap().code(), Some(3));
    }
}
