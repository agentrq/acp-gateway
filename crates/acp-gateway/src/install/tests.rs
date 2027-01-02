#![allow(clippy::unwrap_used, reason = "a test's panic is its failure report")]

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
    for (id, version) in [
        ("../x", "1"),
        ("x", "1/../../y"),
        ("x", "1/2"),
        ("x", "1/../y@3"),
    ] {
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

/// A folder with this file in it.
fn folder_with(folder: PathBuf, file: &str) -> PathBuf {
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join(file), "").unwrap();
    folder
}

#[tokio::test]
async fn the_first_to_install_wins() {
    let temp = tempfile::TempDir::new().unwrap();
    let in_temp = |name: &str| temp.path().join(name);
    // What was left half done stays, and the agent goes beside it.
    let folder = folder_with(in_temp("t"), "half");
    for name in ["first", "second"] {
        let ready = folder_with(in_temp(name), "a");
        let program = put(&ready, &folder, "a").await.unwrap();
        assert_eq!(program, in_temp("t-2").join("a"));
    }
    assert!(folder.join("half").exists() && in_temp("second").exists());
    assert!(!in_temp("first").exists());

    // With no place left there is nothing to do.
    let ready = folder_with(in_temp("ready"), "b");
    for place in places(&folder) {
        std::fs::create_dir_all(place).unwrap();
    }
    let why = put(&ready, &folder, "b");
    if cfg!(unix) {
        let why = why.await.unwrap_err().to_string();
        assert_eq!(why, "only broken installs are there; delete them");
    }
}

#[tokio::test]
async fn a_folder_in_use_is_waited_for_on_windows() {
    let temp = tempfile::TempDir::new().unwrap();
    let ready = folder_with(temp.path().join("ready"), "a");
    let at = temp.path().join("later");
    let folder = at.join("t");
    let moving = put(&ready, &folder, "a");
    if cfg!(windows) {
        let free = async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            std::fs::create_dir(&at).unwrap();
        };
        let (program, ()) = tokio::join!(moving, free);
        assert_eq!(program.unwrap(), folder.join("a"));
    } else {
        // Elsewhere nothing is in use, and why it failed is said at once.
        let why = moving.await.unwrap_err();
        assert_eq!(why.kind(), std::io::ErrorKind::NotFound);
    }
}

#[tokio::test]
async fn many_gateways_install_at_once() {
    for round in 0..50 {
        let temp = tempfile::TempDir::new().unwrap();
        let mut folder = temp.path().join("t");
        if round % 2 == 0 {
            folder = folder_with(folder, "half");
        }
        let start = std::sync::Arc::new(std::sync::Barrier::new(4));
        let gateways = ["1", "2", "3", "4"].map(|name| {
            let ready = folder_with(temp.path().join(name), "a");
            let (start, folder) = (std::sync::Arc::clone(&start), folder.clone());
            std::thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_time()
                    .build()
                    .unwrap();
                start.wait();
                runtime.block_on(put(&ready, &folder, "a"))
            })
        });
        let programs = gateways.map(|gateway| gateway.join().unwrap().unwrap());
        assert!(programs.iter().all(|program| *program == programs[0]));
        assert!(programs[0].exists());
        // Only one of them is kept, as an agent may be large.
        let folder = temp.path().join("t");
        let kept = places(&folder)
            .filter(|place| place.join("a").exists())
            .count();
        assert_eq!(kept, 1, "round {round}");
    }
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
fn a_folder_that_cannot_be_removed_does_not_hold_the_end_up() {
    use std::os::unix::fs::PermissionsExt as _;
    let cache = tempfile::TempDir::new().unwrap();
    let allow = |mode| {
        std::fs::set_permissions(cache.path(), std::fs::Permissions::from_mode(mode)).unwrap();
    };
    let staging = Staging::new(&cache.path().join("t")).unwrap();
    let folder = staging.0.clone();
    allow(0o555);
    let begun = Instant::now();
    drop(staging);
    allow(0o755);
    assert!(folder.exists() && begun.elapsed() < Duration::from_secs(5));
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
    // Only for `unzip` is this a mere warning.
    let why = run_tool(Path::new("sh"), &["-c", "exit 1"], Path::new("/"));
    assert!(why.await.unwrap_err().contains("(code=1)"));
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
