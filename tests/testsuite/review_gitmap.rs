//! Review fixes for `review`'s diff parsing and `move`'s text report: paths Git
//! quotes and paths with control characters.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use tempfile::TempDir;

use crate::common::{BIN, git, has, lacks, text};

fn justless(root: &Path, home: &Path, args: &[&str]) -> Output {
    Command::new(BIN)
        .arg("--root")
        .arg(root)
        .args(args)
        .current_dir(root)
        .env("HOME", home)
        .env("XDG_STATE_HOME", home.join("state"))
        .env_remove("CLAUDE_PROJECT_DIR")
        .output()
        .unwrap()
}

fn write(root: &Path, path: &str, body: &str) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

#[cfg(unix)]
#[test]
fn review_keeps_changed_files_whose_names_git_quotes() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().join("repo");
    let home = dir.path().join("home");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&home).unwrap();
    let root = root.canonicalize().unwrap();
    let names = [
        "plain.rs",
        "tab\there.rs",
        "quo\"te.rs",
        "back\\slash.rs",
        "new\nline.rs",
        "dir b/x b/y.rs",
    ];
    for (n, name) in names.iter().enumerate() {
        write(&root, name, &format!("pub fn f{n}() {{}}\n"));
    }
    git(&root, &["init", "-q", "."]);
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-qm", "init"]);
    for (n, name) in names.iter().enumerate() {
        write(
            &root,
            name,
            &format!("pub fn f{n}() {{}}\npub fn g{n}() {{}}\npub fn h{n}() {{}}\n"),
        );
    }
    // A rename whose new name Git quotes and whose old name it does not.
    write(&root, "before.rs", "pub fn moved() {}\n");
    git(&root, &["add", "before.rs"]);
    git(&root, &["commit", "-qm", "before"]);
    git(&root, &["mv", "before.rs", "after\tname.rs"]);

    let output = justless(&root, &home, &["review", "--json"]);
    let stdout = text(&output.stdout);
    assert!(output.status.success(), "{}", text(&output.stderr));
    let report: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let files: Vec<(String, String, Option<u64>)> = report["diff_summary"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| {
            (
                entry["file"].as_str().unwrap().to_owned(),
                entry["status"].as_str().unwrap().to_owned(),
                entry["added"].as_u64(),
            )
        })
        .collect();
    assert_eq!(files.len(), names.len() + 1, "{files:?}");
    for name in names {
        assert!(
            files.iter().any(|(file, status, added)| file == name
                && status == "modified"
                && *added == Some(2)),
            "{name:?} missing or miscounted in {files:?}\n{stdout}"
        );
    }
    assert!(
        files
            .iter()
            .any(|(file, status, _)| file == "after\tname.rs"
                && (status == "pure_rename" || status == "renamed")),
        "rename missing in {files:?}\n{stdout}"
    );

    let output = justless(&root, &home, &["review"]);
    let stdout = text(&output.stdout);
    assert!(output.status.success(), "{}", text(&output.stderr));
    has(&stdout, "\"tab\\there.rs\"");
    has(&stdout, "\"new\\nline.rs\"");
    has(&stdout, "quo\"te.rs");
    has(&stdout, "back\\slash.rs");
    has(&stdout, "dir b/x b/y.rs");
    lacks(&stdout, "new\nline.rs");
}

#[cfg(unix)]
#[test]
fn move_report_escapes_control_characters_in_paths() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().join("repo");
    let home = dir.path().join("home");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&home).unwrap();
    let root = root.canonicalize().unwrap();
    write(&root, "notes.txt", "hello\n");

    for dry in [true, false] {
        let mut args = vec!["move", "notes.txt", "new\tdir/line\nbreak.txt"];
        if dry {
            args.push("--dry-run");
        }
        let output = justless(&root, &home, &args);
        let stdout = text(&output.stdout);
        assert!(output.status.success(), "{}", text(&output.stderr));
        has(&stdout, "\"new\\tdir/line\\nbreak.txt\"");
        has(&stdout, "creates \"new\\tdir\"/");
        lacks(&stdout, "line\nbreak");
        lacks(&stdout, "new\tdir");
    }
    assert!(root.join("new\tdir/line\nbreak.txt").is_file());
}

#[test]
fn review_reads_diffs_whatever_the_diff_settings() {
    for (setting, value) in [
        ("diff.noprefix", "true"),
        ("diff.mnemonicPrefix", "true"),
        ("color.diff", "always"),
    ] {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("repo");
        let home = dir.path().join("home");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&home).unwrap();
        let root = root.canonicalize().unwrap();
        write(&root, "lib.rs", "pub fn one() {}\n");
        git(&root, &["init", "-q", "."]);
        git(&root, &["config", setting, value]);
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-qm", "init"]);
        write(&root, "lib.rs", "pub fn one() {}\npub fn two() {}\n");

        let output = justless(&root, &home, &["review", "--json"]);
        let stdout = text(&output.stdout);
        assert!(output.status.success(), "{}", text(&output.stderr));
        let report: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        let files: Vec<&str> = report["diff_summary"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|entry| entry["file"].as_str())
            .collect();
        assert_eq!(files, ["lib.rs"], "{setting}: {stdout}");
    }
}

#[test]
fn review_lists_a_submodule_whatever_diff_submodule_says() {
    let dir = TempDir::new().unwrap();
    let home = dir.path().join("home");
    let sub = dir.path().join("sub");
    let root = dir.path().join("repo");
    for path in [&home, &sub, &root] {
        fs::create_dir_all(path).unwrap();
    }
    let root = root.canonicalize().unwrap();
    write(&sub, "a.txt", "one\n");
    git(&sub, &["init", "-q", "."]);
    git(&sub, &["add", "-A"]);
    git(&sub, &["commit", "-qm", "one"]);
    write(&root, "lib.rs", "pub fn one() {}\n");
    git(&root, &["init", "-q", "."]);
    git(
        &root,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            sub.to_str().unwrap(),
            "vendored",
        ],
    );
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-qm", "init"]);
    write(&root, "vendored/a.txt", "two\n");
    git(&root.join("vendored"), &["commit", "-qam", "two"]);

    for value in ["short", "log", "diff"] {
        git(&root, &["config", "diff.submodule", value]);
        let output = justless(&root, &home, &["review", "--json"]);
        let stdout = text(&output.stdout);
        assert!(output.status.success(), "{}", text(&output.stderr));
        let report: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        let files: Vec<&str> = report["diff_summary"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|entry| entry["file"].as_str())
            .collect();
        assert_eq!(files, ["vendored"], "diff.submodule={value}: {stdout}");
    }
}
