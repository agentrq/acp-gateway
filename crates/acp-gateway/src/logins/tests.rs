use super::*;

use crate::config::Transport;

fn folder() -> (tempfile::TempDir, PathBuf) {
    let folder = tempfile::TempDir::new().unwrap();
    let file = folder.path().join("new").join("logins.json");
    (folder, file)
}

fn place(file: &Path, key: &str) -> Place {
    Place {
        file: file.to_owned(),
        key: key.into(),
    }
}

fn login(token: &str) -> Login {
    Login {
        client_id: "me".into(),
        token_endpoint: "https://as/token".into(),
        access_token: token.into(),
        ..Login::default()
    }
}

#[test]
fn the_file_is_with_the_settings() {
    let home = std::env::home_dir().unwrap();
    let own = |name: &str| Some(format!("/{name}").into());
    let end = Path::new("acp-gateway").join("mcp-oauth.json");
    assert_eq!(file_of(true, own), Path::new("/APPDATA").join(&end));
    assert_eq!(
        file_of(false, own),
        Path::new("/XDG_CONFIG_HOME").join(&end)
    );
    let none = |_: &str| None;
    let windows = home.join("AppData").join("Roaming").join(&end);
    assert_eq!(file_of(true, none), windows);
    assert_eq!(file_of(false, none), home.join(".config").join(&end));
    assert!(file().is_absolute() && file().ends_with(&end));
}

#[test]
fn a_login_is_kept_under_its_address_but_for_agentrqs_one() {
    let server = |url: &str| McpServer {
        name: "web".into(),
        transport: Transport::Http,
        url: Some(url.into()),
        source: "/w/.mcp.json".into(),
        ..McpServer::default()
    };
    for url in ["https://h/mcp/", "https://h/mcp/workspace/2", "no url"] {
        assert_eq!(key(&server(url)), url);
    }
    for url in ["https://h/mcp/workspace", "http://x:1/mcp/workspace//?a=b"] {
        let expected = format!(r#"["{url}","/w/.mcp.json","web"]"#);
        assert_eq!(key(&server(url)), expected);
    }
}

#[test]
fn an_entry_is_read_as_far_as_it_makes_sense() {
    let entry = json!({
        "clientId": "c", "clientSecret": "s", "authMethod": "m", "tokenEndpoint": "e",
        "resource": "r", "accessToken": "a", "refreshToken": "f", "expiresAt": 5.5,
    });
    let read = Login::read(&entry).unwrap();
    assert_eq!(read.expires_at, Some(5));
    let mut again = json!(read);
    again["expiresAt"] = json!(5.5);
    assert_eq!(again, entry);
    assert_eq!(
        Login::read(&json!({ "accessToken": "a", "expiresAt": "x" })),
        Some(Login {
            access_token: "a".into(),
            ..Login::default()
        })
    );
    for nothing in [
        json!(null),
        json!({ "accessToken": "" }),
        json!({ "clientId": "c" }),
        json!("a"),
    ] {
        assert_eq!(Login::read(&nothing), None);
    }
}

#[tokio::test]
async fn logins_are_kept_beside_what_others_wrote() {
    let (_folder, file) = folder();
    let (a, b) = (place(&file, "a"), place(&file, "b"));
    assert_eq!(a.login(), None);
    a.save(&login("1")).await.unwrap();
    b.save(&login("2")).await.unwrap();
    assert_eq!((a.login(), b.login()), (Some(login("1")), Some(login("2"))));
    // Only who knows what is there may replace it.
    assert_eq!(a.replace(&login("old"), &login("3")).await, Ok(false));
    assert_eq!(a.replace(&login("1"), &login("3")).await, Ok(true));
    assert_eq!(a.login(), Some(login("3")));
    assert_eq!(a.forget(Some("none")).await, Ok((true, false)));
    assert_eq!(a.replace(&login("3"), &login("4")).await, Ok(false));
    assert_eq!(a.forget(Some("b")).await, Ok((false, true)));
    assert_eq!(a.forget(None).await, Ok((false, false)));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "{}");
    let left = std::fs::read_dir(file.parent().unwrap()).unwrap().count();
    assert_eq!(left, 1);
}

#[tokio::test]
async fn what_cannot_be_written_says_why() {
    let (_folder, file) = folder();
    std::fs::create_dir_all(&file).unwrap();
    let why = place(&file, "a").save(&login("1")).await.unwrap_err();
    assert!(why.starts_with("Could not read "), "{why}");
    // Nor does what was written beside it stay, as there are tokens in it.
    let why = write(&file, &Map::new()).unwrap_err();
    assert!(why.starts_with("Could not save "), "{why}");
    assert_eq!(
        std::fs::read_dir(file.parent().unwrap()).unwrap().count(),
        1
    );
    let file = file.parent().unwrap().join("file");
    std::fs::write(&file, "").unwrap();
    let why = place(&file.join("x"), "a").save(&login("1")).await;
    assert!(why.unwrap_err().starts_with("Could not lock "));
}

#[cfg(unix)]
#[tokio::test]
async fn a_folder_that_cannot_be_written_to_is_not_waited_for() {
    use std::os::unix::fs::PermissionsExt as _;
    let (_folder, file) = folder();
    place(&file, "a").save(&login("1")).await.unwrap();
    let at = file.parent().unwrap();
    let allow = |mode| {
        std::fs::set_permissions(at, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    let mode = std::fs::metadata(at).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700, "it is this user's alone");
    let begun = std::time::Instant::now();
    for left_behind in [false, true] {
        if left_behind {
            // No process has this number.
            write_lock(&file, i32::MAX as u32, now());
        }
        allow(0o500);
        let why = place(&file, "a").save(&login("2")).await.unwrap_err();
        allow(0o700);
        assert!(why.ends_with("Permission denied (os error 13)"), "{why}");
    }
    assert!(begun.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn what_was_written_while_it_waited_is_not_lost() {
    let (_folder, file) = folder();
    let (a, b) = (place(&file, "a"), place(&file, "b"));
    for what in ["save", "replace", "forget"] {
        b.save(&login("old")).await.unwrap();
        let held = lock(&file, SHORT).await.unwrap();
        let b = b.clone();
        let waiting = tokio::spawn(async move {
            match what {
                "save" => b.save(&login("new")).await.unwrap(),
                "replace" => _ = b.replace(&login("old"), &login("new")).await.unwrap(),
                _ => _ = b.forget(None).await.unwrap(),
            }
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        let all = json!({ "a": login(what), "b": login("old") });
        std::fs::write(&file, all.to_string()).unwrap();
        drop(held);
        waiting.await.unwrap();
        assert_eq!(a.login(), Some(login(what)), "{what}");
        let expected = (what != "forget").then(|| login("new"));
        assert_eq!(b_of(&file), expected, "{what}");
    }
}

fn b_of(file: &Path) -> Option<Login> {
    place(file, "b").login()
}

#[test]
fn many_gateways_save_their_logins_at_once() {
    let (_folder, file) = folder();
    let gateways = [0, 1, 2, 3].map(|gateway| {
        let file = file.clone();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .unwrap();
            for round in 0..5 {
                let place = place(&file, &format!("{gateway} {round}"));
                runtime.block_on(place.save(&login("1"))).unwrap();
            }
        })
    });
    for gateway in gateways {
        gateway.join().unwrap();
    }
    assert_eq!(read(&file).len(), 20);
}

const SHORT: Patience = Patience {
    wait: Duration::from_millis(60),
    stale: Duration::from_secs(10),
};

fn write_lock(file: &Path, pid: u32, at: u64) -> PathBuf {
    let lock = with_ending(file, ".lock");
    std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
    let holder = json!({ "pid": pid, "timestamp": at, "owner": "someone" });
    std::fs::write(&lock, holder.to_string()).unwrap();
    lock
}

#[tokio::test]
async fn only_one_has_the_lock() {
    let (_folder, file) = folder();
    let first = lock(&file, SHORT).await.unwrap();
    let why = lock(&file, SHORT).await.unwrap_err();
    assert!(why.ends_with("within 60 ms."), "{why}");
    drop(first);
    lock(&file, SHORT).await.unwrap();
    // One who took too long does not take it from who has it now.
    let slow = lock(&file, SHORT).await.unwrap();
    let held = write_lock(&file, std::process::id(), now());
    drop(slow);
    assert!(held.exists());
}

#[tokio::test]
async fn a_lock_that_was_left_behind_is_taken() {
    let (_folder, file) = folder();
    let this = std::process::id();
    let mut left = vec![(this, now() - 11_000), (this, now() + 60_000)];
    if cfg!(unix) {
        // No process has this number.
        left.push((i32::MAX as u32, now()));
    }
    for (pid, at) in left {
        write_lock(&file, pid, at);
        lock(&file, SHORT).await.unwrap();
    }
    // Someone else may be at it, or have left that behind too.
    let held = write_lock(&file, this, 0);
    let other = with_ending(&held, ".reclaim");
    let holder = |at: u64| json!({ "pid": this, "timestamp": at, "owner": "x" }).to_string();
    std::fs::write(&other, holder(now())).unwrap();
    lock(&file, SHORT).await.unwrap_err();
    std::fs::write(&other, holder(0)).unwrap();
    lock(&file, SHORT).await.unwrap();
    assert!(!other.exists() && !held.exists());
}

#[tokio::test]
async fn a_lock_that_says_nothing_is_left_until_it_is_old() {
    let (_folder, file) = folder();
    let held = write_lock(&file, 0, 0);
    std::fs::write(&held, "{").unwrap();
    lock(&file, SHORT).await.unwrap_err();
    let old = SystemTime::now() - Duration::from_secs(20);
    let written = std::fs::File::options().write(true).open(&held).unwrap();
    written.set_modified(old).unwrap();
    lock(&file, SHORT).await.unwrap();
}

#[tokio::test]
async fn each_login_is_renewed_by_one_at_a_time() {
    let (_folder, file) = folder();
    let _a = place(&file, "a").refreshing().await.unwrap();
    let _b = place(&file, "b").refreshing().await.unwrap();
    // The name that the gateway on Node gives it too.
    assert!(with_ending(&file, ".ca978112ca1bbdca.lock").exists());
    place(&file, "a").save(&login("1")).await.unwrap();
}

#[tokio::test]
async fn a_file_with_a_mistake_is_left_as_it_is() {
    let (_folder, file) = folder();
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, "{,}").unwrap();
    let place = place(&file, "a");
    for why in [
        place.save(&login("1")).await.unwrap_err(),
        place.forget(None).await.unwrap_err(),
    ] {
        assert!(why.starts_with("Could not read "), "{why}");
    }
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "{,}");
}
