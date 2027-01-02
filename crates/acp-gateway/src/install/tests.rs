#![allow(clippy::unwrap_used)]

use super::*;

#[test]
fn agents_are_kept_where_each_system_keeps_such_things() {
    let home = std::env::home_dir().unwrap();
    let set = |_: &str| Some("/base".into());
    let end = Path::new("acp-gateway").join("agents");
    for (windows, base) in [
        (false, home.join(".cache")),
        (true, home.join("AppData").join("Local")),
    ] {
        assert_eq!(cache_of(windows, |_| None), base.join(&end));
        assert_eq!(cache_of(windows, set), Path::new("/base").join(&end));
    }
    assert!(cache().ends_with(end));
}

#[test]
fn an_archive_is_known_by_its_ending() {
    for (url, kind) in [
        ("https://x/a.ZIP?token=1#x", Kind::Zip),
        ("https://x/a.tar.gz", Kind::Tar),
        ("https://x/a.tgz", Kind::Tar),
        ("https://x/a.tar.bz2", Kind::Tar),
        ("https://x/a.tbz2", Kind::Tar),
        ("https://x/a.exe", Kind::Program),
        ("https://x/a?as=.zip", Kind::Program),
    ] {
        assert_eq!(Kind::of(url), kind, "{url}");
    }
}

#[test]
fn a_strangers_path_stays_inside() {
    let folder = Path::new("f");
    for (name, path) in [
        ("./bin/a", Some("f/bin/a")),
        ("bin/../a", Some("f/a")),
        ("../a", None),
        ("bin/../../f2/a", None),
        ("/a", None),
        (".", None),
        ("", None),
    ] {
        assert_eq!(inside(folder, name), path.map(PathBuf::from), "{name}");
    }
}

fn registry(id: &str, version: &str) -> Registry {
    let build = r#"{ "archive": "http://127.0.0.1:1/a", "cmd": "a", "sha256": "00" }"#;
    let text = format!(
        r#"{{ "agents": [{{ "id": "{id}", "version": "{version}", "distribution": {{ "binary": {{ "t": {build} }} }} }}] }}"#
    );
    Registry::read(&text).unwrap()
}

fn terms(cache: &Path) -> Terms {
    Terms {
        target: Some("t".into()),
        cache: cache.to_owned(),
        unverified: false,
        install: true,
    }
}

#[tokio::test]
async fn a_name_that_leads_elsewhere_is_refused() {
    let cache = tempfile::TempDir::new().unwrap();
    for (id, version) in [("../x", "1"), ("x", "1/../../y"), ("x", "1/2")] {
        let found = find(&registry(id, version), id, &terms(cache.path())).await;
        assert!(
            found.unwrap_err().ends_with("is no name for a folder."),
            "{id} {version}"
        );
    }
}

#[tokio::test]
async fn a_server_that_is_not_there_leaves_nothing() {
    let cache = tempfile::TempDir::new().unwrap();
    let found = find(&registry("x", "1"), "x", &terms(cache.path())).await;
    let why = found.unwrap_err();
    assert!(
        why.starts_with("Failed to download http://127.0.0.1:1/a: "),
        "{why}"
    );
    assert_eq!(
        std::fs::read_dir(cache.path().join("x@1")).unwrap().count(),
        0
    );

    // Nor does a folder that cannot be written to.
    let file = cache.path().join("file");
    std::fs::write(&file, "").unwrap();
    let found = find(&registry("x", "1"), "x", &terms(&file)).await;
    let why = found.unwrap_err();
    assert!(why.starts_with("Could not install the agent to "), "{why}");
}

#[tokio::test]
async fn a_machine_without_a_build_is_named() {
    let mut terms = terms(Path::new("/"));
    terms.target = None;
    let why = find(&registry("x", "1"), "x", &terms).await.unwrap_err();
    let machine = node_platform(std::env::consts::OS, std::env::consts::ARCH);
    assert!(why.ends_with(&format!("for {machine} (it publishes: binary).")));
    let none = Registry::read(r#"{ "agents": [{ "id": "x" }] }"#).unwrap();
    let why = find(&none, "x", &terms).await.unwrap_err();
    assert!(why.ends_with("(it publishes: nothing)."), "{why}");
}

#[tokio::test]
async fn the_first_to_install_wins() {
    let temp = tempfile::TempDir::new().unwrap();
    let in_temp = |name: &str| temp.path().join(name);
    let (ready, folder, aside) = (in_temp("ready"), in_temp("folder"), in_temp("aside"));
    // What another gateway left half done is replaced, what it finished is not.
    std::fs::create_dir(&folder).unwrap();
    std::fs::write(folder.join("half"), "").unwrap();
    for text in ["first", "second"] {
        std::fs::create_dir(&ready).unwrap();
        std::fs::write(ready.join("a"), text).unwrap();
        put(&ready, &folder, "a", &aside).await.unwrap();
        assert_eq!(std::fs::read_to_string(folder.join("a")).unwrap(), "first");
        assert!(!folder.join("half").exists());
        assert!(aside.join("half").exists());
        let _gone = std::fs::remove_dir_all(&ready);
    }
}

#[tokio::test]
async fn many_gateways_install_at_once() {
    for _ in 0..50 {
        let temp = tempfile::TempDir::new().unwrap();
        let folder = temp.path().join("folder");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("half"), "").unwrap();
        let start = std::sync::Arc::new(std::sync::Barrier::new(4));
        let gateways = ["1", "2", "3", "4"].map(|name| {
            let (own, folder) = (temp.path().join(name), folder.clone());
            let start = std::sync::Arc::clone(&start);
            std::thread::spawn(move || {
                let ready = own.join("ready");
                std::fs::create_dir_all(&ready).unwrap();
                std::fs::write(ready.join("a"), "").unwrap();
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_time()
                    .build()
                    .unwrap();
                start.wait();
                runtime.block_on(async { put(&ready, &folder, "a", &own.join("aside")).await })
            })
        });
        for gateway in gateways {
            gateway.join().unwrap().unwrap();
        }
        assert!(folder.join("a").exists());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_lock_nobody_holds_is_taken_away() {
    let temp = tempfile::TempDir::new().unwrap();
    let in_temp = |name: &str| temp.path().join(name);
    let (ready, folder, aside) = (in_temp("ready"), in_temp("folder"), in_temp("aside"));
    for file in [ready.join("a"), folder.join("half")] {
        std::fs::create_dir(file.parent().unwrap()).unwrap();
        std::fs::write(file, "").unwrap();
    }
    let lock = in_temp("folder.lock");
    std::fs::create_dir(&lock).unwrap();
    let failed = put(&ready, &folder, "a", &aside).await;
    assert!(failed.is_err() && folder.join("half").exists());
    age(&lock, Duration::from_secs(60));
    put(&ready, &folder, "a", &aside).await.unwrap();
    assert!(folder.join("a").exists() && !lock.exists());
}

/// Makes a folder look this old.
#[cfg(unix)]
fn age(folder: &Path, age: Duration) {
    let folder = std::fs::File::open(folder).unwrap();
    folder
        .set_modified(std::time::SystemTime::now() - age)
        .unwrap();
}

#[cfg(unix)]
#[test]
fn what_was_left_is_removed_in_time() {
    let cache = tempfile::TempDir::new().unwrap();
    let at = |name: &str| cache.path().join("x@1").join(name);
    for name in ["t", "t.old", "t.new", "t2.old"] {
        std::fs::create_dir_all(at(name)).unwrap();
        if name != "t.new" {
            age(&at(name), ABANDONED * 2);
        }
    }
    sweep(cache.path(), "t");
    let left = ["t", "t.old", "t.new", "t2.old"].map(|name| at(name).exists());
    assert_eq!(left, [true, false, true, true]);
}

#[cfg(unix)]
#[tokio::test]
async fn a_tool_is_not_waited_for_once_it_is_gone() {
    // What it started holds its stream open.
    let started = Instant::now();
    let why = run_tool(
        Path::new("sh"),
        &["-c", "echo no >&2; sleep 30 & exit 3"],
        Path::new("/"),
    );
    let why = why.await.unwrap_err();
    assert!(why.ends_with("(code=3): no"), "{why}");
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[cfg(unix)]
#[tokio::test]
async fn a_tool_that_is_stopped_writes_nothing_more() {
    let temp = tempfile::TempDir::new().unwrap();
    let busy = ["-c", "trap '' TERM; while :; do echo >> busy; done"];
    let run = run_tool(Path::new("sh"), &busy, temp.path());
    let stopped = tokio::time::timeout(Duration::from_millis(300), run).await;
    assert!(stopped.is_err());
    let length = || std::fs::metadata(temp.path().join("busy")).unwrap().len();
    let before = length();
    assert!(before > 0);
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(length(), before);
}

#[tokio::test]
async fn a_tool_that_is_not_there_is_named() {
    let run = run_tool(Path::new("no-such-tool"), &[], Path::new("."));
    let why = run.await.unwrap_err();
    assert!(
        why.starts_with("Could not run \"no-such-tool\" to unpack the agent archive: ")
            && why.ends_with("Install it, or install the agent yourself and pass it after --."),
        "{why}"
    );
}
