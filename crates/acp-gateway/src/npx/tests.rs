#![allow(clippy::unwrap_used, reason = "a test's panic is its failure report")]

use super::*;

#[test]
fn a_package_has_a_name_without_its_version() {
    for (package, short) in [
        ("p", "p"),
        ("p@1.2", "p"),
        ("@s/p", "@s/p"),
        ("@s/p@latest", "@s/p"),
    ] {
        assert_eq!(name(package), short);
    }
}

/// What is found of a package that describes itself like this and has `files`,
/// relative to its own folder.
fn found(described: &str, files: &[&str]) -> Option<String> {
    let temp = tempfile::TempDir::new().unwrap();
    let modules = temp.path().join("_npx").join("1").join("node_modules");
    let package = modules.join("@s").join("p");
    let commands = modules.join(".bin");
    for folder in [&package, &commands] {
        std::fs::create_dir_all(folder).unwrap();
    }
    std::fs::write(package.join("package.json"), described).unwrap();
    for file in files {
        std::fs::write(package.join(file), "").unwrap();
    }
    let path = std::env::join_paths([Path::new("/other/.bin"), &commands]).unwrap();
    let program = program(path.to_str().unwrap(), "@s/p@1")?;
    let inside = program.strip_prefix(&package).unwrap();
    Some(inside.to_string_lossy().into_owned())
}

#[test]
fn a_program_is_looked_for_where_the_package_says() {
    for (described, program) in [
        (r#"{"bin":"./a.js"}"#, Some("a.js")),
        (r#"{"bin":{"p":"a.js","q":"b.js"}}"#, Some("a.js")),
        (r#"{"bin":{"other":"a.js"}}"#, Some("a.js")),
        // Which of two is the agent cannot be told.
        (r#"{"bin":{"q":"a.js","r":"a.js"}}"#, None),
        (r#"{"bin":"gone.js"}"#, None),
        (r#"{"bin":"../p/a.js"}"#, None),
        (r#"{"bin":{"p":1}}"#, None),
        ("{}", None),
        ("no json", None),
    ] {
        let found = found(described, &["a.js", "b.js"]);
        assert_eq!(found.as_deref(), program, "{described}");
    }
    // Its command is there, so npx can run it.
    for ending in ["", ".cmd", ".ps1"] {
        let linked = format!("../../.bin/p{ending}");
        assert_eq!(found(r#"{"bin":"a.js"}"#, &["a.js", &linked]), None);
    }
    assert_eq!(program("/bin", "p"), None);
}

#[test]
fn node_runs_what_is_written_for_it() {
    let temp = tempfile::TempDir::new().unwrap();
    for (name, text, script) in [
        ("a.js", "", true),
        ("a.mjs", "", true),
        ("a", "#!/usr/bin/env node\n", true),
        ("b", "#!/usr/bin/env -S node --x\n", true),
        ("c", "#!/bin/nodeish\n", false),
        ("d", "\x7fELF node", false),
        ("e", "", false),
    ] {
        let file = temp.path().join(name);
        std::fs::write(&file, text).unwrap();
        assert_eq!(is_script(&file), script, "{name}");
    }
    assert!(!is_script(&temp.path().join("none")));
}
