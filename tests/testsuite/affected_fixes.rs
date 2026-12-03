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
