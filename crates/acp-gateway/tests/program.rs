//! The program itself: that it reads its command line and ends with its code.

use std::process::Command;

#[test]
fn the_program_prints_its_help() {
    let program = env!("CARGO_BIN_EXE_acp-gateway");
    let help = Command::new(program).arg("--help").output().unwrap();
    assert!(help.status.success());
    assert!(
        String::from_utf8(help.stdout)
            .unwrap()
            .starts_with("acp-gateway ")
    );
    assert_eq!(
        Command::new(program).output().unwrap().status.code(),
        Some(1)
    );
}

/// It was killed while the gateway did not listen to signals yet.
#[cfg(unix)]
#[test]
fn the_program_ends_when_its_script_is_gone() {
    use std::io::{Read as _, Write as _};
    use std::process::Stdio;
    let registry = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", registry.local_addr().unwrap());
    let home = tempfile::TempDir::new().unwrap();
    let program = env!("CARGO_BIN_EXE_acp-gateway");
    let mut script = Command::new("sh")
        .args(["-c", "ACP_GATEWAY_SCRIPT=$$ \"$@\" & wait", "sh", program])
        .args(["--agent-info", "--agent", "x", "--registry-url", &url])
        .env("HOME", home.path())
        .env("XDG_CACHE_HOME", home.path())
        .env("NO_PROXY", "127.0.0.1")
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let (mut asked, _) = registry.accept().unwrap();
    let mut request = Vec::new();
    while !request.ends_with(b"\r\n\r\n") {
        let mut byte = [0];
        asked.read_exact(&mut byte).unwrap();
        request.extend(byte);
    }
    script.kill().unwrap();
    script.wait().unwrap();
    // The agent takes longer to fetch than the test may take.
    let target = format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH);
    let target = target.replace("macos", "darwin");
    let body = format!(
        r#"{{"version":"1","agents":[{{"id":"x","name":"X","version":"1","distribution":{{"binary":{{"{target}":{{"archive":"{url}x.tar.gz","cmd":"x","sha256":"00"}}}}}}}}]}}"#
    );
    let length = body.len();
    write!(
        asked,
        "HTTP/1.1 200 OK\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{body}"
    )
    .unwrap();
    drop(asked);
    // It holds stderr open as long as it runs.
    let (over, is_over) = std::sync::mpsc::channel();
    let mut stderr = script.stderr.take().unwrap();
    std::thread::spawn(move || {
        let mut said = String::new();
        let _ = stderr.read_to_string(&mut said);
        over.send(said)
    });
    let said = is_over.recv_timeout(std::time::Duration::from_secs(20));
    assert!(!said.expect("it runs on").contains("Checksum"));
}
