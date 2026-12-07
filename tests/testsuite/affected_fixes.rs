//! `test --affected` counts a subset as passed only when every selected test
//! file ran.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use tempfile::TempDir;

use crate::common::{BIN, executable, git, has, text};

/// Jest that reports one suite whatever it is given, as when a selected path
/// matches no test file.
const ONE_SUITE_JEST: &str = r#"#!/bin/sh
echo jest "$@" >> "$CALLS"
echo "PASS src/a.test.js" >&2
echo "Test Suites: 1 passed, 1 total" >&2
echo "Tests:       1 passed, 1 total" >&2
exit 0
"#;

fn write(root: &Path, files: &[(&str, &str)]) {
    for (name, body) in files {
        let path = root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }
}

fn affected(root: &Path, command: &[&str]) -> Output {
    let path = std::env::var("PATH").unwrap_or_default();
    Command::new(BIN)
        .args(["test", "--affected", "--"])
        .args(command)
        .current_dir(root)
        .env("PATH", format!("{}:{path}", root.join("tools").display()))
        .env("CALLS", root.join("calls.log"))
        .output()
        .unwrap()
}

#[cfg(unix)]
#[test]
fn a_selected_test_file_that_did_not_run_is_not_a_pass() {
    let repo = TempDir::new().unwrap();
    let root = repo.path();
    write(
        root,
        &[
            (".gitignore", "tools/\ncalls.log\n"),
            ("package.json", "{\"name\":\"demo\"}\n"),
            ("src/a.js", "export function a() { return 1; }\n"),
            (
                "src/a.test.js",
                "import { a } from './a';\ntest('a', () => a());\n",
            ),
            (
                "src/b.test.js",
                "import { a } from './a';\ntest('b', () => a());\n",
            ),
            ("src/c.test.js", "test('c', () => {});\n"),
            ("src/d.test.js", "test('d', () => {});\n"),
            ("src/e.test.js", "test('e', () => {});\n"),
            ("src/f.test.js", "test('f', () => {});\n"),
        ],
    );
    fs::create_dir_all(root.join("tools")).unwrap();
    executable(&root.join("tools/jest"), ONE_SUITE_JEST);
    git(root, &["init", "-q"]);
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", "fixture"]);
    fs::write(root.join("src/a.js"), "export function a() { return 2; }\n").unwrap();

    let output = affected(root, &["jest"]);
    let err = text(&output.stderr);
    assert!(output.status.success(), "{err}");
    // Two files were selected and Jest reported one suite: the full suite runs.
    has(
        &err,
        "runner-mismatch: jest ran 1 of 2 selected test files; running the full suite",
    );
    assert_eq!(
        fs::read_to_string(root.join("calls.log")).unwrap(),
        "jest src/a.test.js src/b.test.js\njest\n"
    );
}

/// Jest that records its arguments and fails, so the exit status shows through.
const FAILING_JEST: &str = r#"#!/bin/sh
echo jest "$@" >> "$CALLS"
echo "Tests:       1 failed, 1 total" >&2
exit 3
"#;

#[cfg(unix)]
#[test]
fn a_command_runs_as_the_full_suite_when_the_index_cannot_open() {
    let repo = TempDir::new().unwrap();
    let root = repo.path();
    write(
        root,
        &[
            (".gitignore", "tools/\ncalls.log\n"),
            ("package.json", "{\"name\":\"demo\"}\n"),
            ("src/a.js", "export function a() { return 1; }\n"),
            (
                "src/a.test.js",
                "import { a } from './a';\ntest('a', () => a());\n",
            ),
        ],
    );
    // An ignore file over the 64 KiB limit stops the index from opening.
    let ignores: String = (0..5000)
        .map(|i| format!("/generated/file{i}.tmp\n"))
        .collect();
    fs::write(root.join(".justlessignore"), ignores).unwrap();
    fs::create_dir_all(root.join("tools")).unwrap();
    executable(&root.join("tools/jest"), FAILING_JEST);
    git(root, &["init", "-q"]);
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", "fixture"]);
    fs::write(root.join("src/a.js"), "export function a() { return 2; }\n").unwrap();
    let run = |args: &[&str]| {
        let path = std::env::var("PATH").unwrap_or_default();
        Command::new(BIN)
            .args(args)
            .current_dir(root)
            .env("PATH", format!("{}:{path}", root.join("tools").display()))
            .env("CALLS", root.join("calls.log"))
            .output()
            .unwrap()
    };
    let plan = |args: &[&str]| -> serde_json::Value {
        let output = run(args);
        assert!(output.status.success(), "{}", text(&output.stderr));
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let codes = |plan: &serde_json::Value| -> Vec<String> {
        plan["runners"][0]["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .map(|reason| reason["code"].as_str().unwrap().to_owned())
            .collect()
    };

    let full = plan(&["test", "--affected", "--dry-run", "--json", "--", "jest"]);
    assert_eq!(full["runners"][0]["mode"], "full");
    assert_eq!(codes(&full), ["index"]);
    let message = full["runners"][0]["reasons"][0]["message"]
        .as_str()
        .unwrap();
    has(
        message,
        "the code index could not open (.justlessignore is ",
    );
    assert_eq!(full["base"], "no code index");
    // The header says why, rather than counting changes it never read.
    let output = run(&["test", "--affected", "--dry-run", "--", "jest"]);
    has(
        &text(&output.stdout),
        "Affected tests · no code index, so the full suite runs",
    );
    // --no-fallback has no subset to keep.
    let kept = plan(&[
        "test",
        "--affected",
        "--no-fallback",
        "--dry-run",
        "--json",
        "--",
        "jest",
    ]);
    assert_eq!(kept["runners"][0]["mode"], "full");
    // A mistyped --base is reported as it is with an index.
    let output = run(&[
        "test",
        "--affected",
        "--base",
        "no-such-ref",
        "--dry-run",
        "--",
        "jest",
    ]);
    assert_eq!(output.status.code(), Some(2), "{}", text(&output.stderr));
    // A command that selects tests still runs as given, with the reason after.
    let given = plan(&[
        "test",
        "--affected",
        "--dry-run",
        "--json",
        "--",
        "jest",
        "--onlyFailures",
    ]);
    assert_eq!(given["runners"][0]["mode"], "command");
    assert_eq!(codes(&given), ["command-selects", "index"]);

    // The runner's own exit status comes back, from the whole suite.
    let output = run(&["test", "--affected", "--", "jest"]);
    let err = text(&output.stderr);
    assert_eq!(output.status.code(), Some(3), "{err}");
    has(&err, "Full suite (fallback from --affected: index)");
    let output = run(&["test", "--", "jest"]);
    assert_eq!(output.status.code(), Some(3), "{}", text(&output.stderr));
    has(
        &text(&output.stdout),
        "jest · full suite · the code index could not open (",
    );
    assert_eq!(
        fs::read_to_string(root.join("calls.log")).unwrap(),
        "jest\njest\n"
    );

    // Without a command there is nothing to run, and the error says what to give.
    let output = run(&["test", "--affected"]);
    let err = text(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{err}");
    has(&err, "give the command after --");
    has(&err, ".justlessignore is ");
}
