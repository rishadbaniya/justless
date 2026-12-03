//! Review fixes for task packs: credentials stay out of `pack` excerpts.
use std::fs;
use std::process::Command;

use tempfile::TempDir;

use crate::common::{BIN, text};

#[test]
fn pack_leaves_credentials_files_and_secret_lines_out() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let value = concat!("zq8v-fake-", "value-71x");
    fs::write(root.join(".env"), format!("SECRET_KEY={value}\nDEBUG=1\n")).unwrap();
    fs::write(
        root.join("notes.md"),
        format!("# Env secret key\n\nThe env secret key rotates.\nsecret_key: {value}9\n"),
    )
    .unwrap();
    let output = Command::new(BIN)
        .arg("--root")
        .arg(root)
        .args(["pack", "env secret key"])
        .output()
        .unwrap();
    let stdout = text(&output.stdout);
    assert!(output.status.success(), "{stdout}{}", text(&output.stderr));
    assert!(!stdout.contains(value), "{stdout}");
    assert!(stdout.contains("notes.md"), "{stdout}");
}

#[test]
fn find_leaves_credentials_files_out() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let value = concat!("zq8v-fake-", "value-71x");
    fs::write(root.join(".env"), format!("SECRET_KEY={value}\n")).unwrap();
    fs::write(
        root.join("notes.md"),
        "SECRET_KEY comes from the environment.\n",
    )
    .unwrap();
    let output = Command::new(BIN)
        .arg("--root")
        .arg(root)
        .args(["find", "SECRET_KEY"])
        .output()
        .unwrap();
    let stdout = text(&output.stdout);
    assert!(output.status.success(), "{stdout}{}", text(&output.stderr));
    assert!(!stdout.contains(value), "{stdout}");
    assert!(stdout.contains("notes.md:1"), "{stdout}");
}
