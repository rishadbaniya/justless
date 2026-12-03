//! Review fixes for source reads and verified edits.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use tempfile::TempDir;

use crate::common::{BIN, piped, text};

fn justless(root: &Path, args: &[&str], input: &[u8]) -> Output {
    piped(
        Command::new(BIN)
            .current_dir(root)
            .args(["--root", root.to_str().unwrap()])
            .args(args),
        input,
    )
}

/// The revision `read --outline` prints for `file`.
fn revision(root: &Path, file: &str) -> String {
    let output = justless(root, &["read", file, "--outline", "--fresh"], b"");
    assert!(output.status.success(), "{}", text(&output.stderr));
    let outline = text(&output.stdout);
    outline
        .strip_prefix("revision ")
        .and_then(|rest| rest.split_whitespace().next())
        .unwrap_or_else(|| panic!("no revision in {outline}"))
        .to_owned()
}

/// `--after` the last line of a file without a final newline starts the
/// inserted text on a line of its own, in the file's own line ending, rather
/// than gluing it onto that line.
#[test]
fn insert_after_a_last_line_without_newline_starts_a_new_line() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    for (name, before, inserted, after) in [
        ("lf.py", "x = 1\ny = 2", "z = 3\n", "x = 1\ny = 2\nz = 3\n"),
        (
            "crlf.py",
            "x = 1\r\ny = 2",
            "z = 3\r\n",
            "x = 1\r\ny = 2\r\nz = 3\r\n",
        ),
        ("one.txt", "only", "next", "only\nnext"),
        // Text that brings its own line ending keeps it, as before.
        ("own.txt", "only", "\nnext", "only\nnext"),
    ] {
        fs::write(root.join(name), before).unwrap();
        let last = before.lines().count();
        let selector = format!("{}#L{last}", revision(root, name));
        let output = justless(
            root,
            &["edit", name, &selector, "--after"],
            inserted.as_bytes(),
        );
        assert!(output.status.success(), "{name}: {}", text(&output.stderr));
        assert_eq!(
            fs::read_to_string(root.join(name)).unwrap(),
            after,
            "{name}"
        );
    }

    // The same holds for an `after` edit in a batch, next to a replacement,
    // and a replacement of the last line that ends in a newline adds no
    // blank line before the insertion.
    for (replaced, after) in [
        (
            r#"{"selector":"L1","replacement":"a = 0\n"}"#,
            "a = 0\nb = 2\nc = 3\n",
        ),
        (
            r#"{"selector":"L2","replacement":"b = 0\n"}"#,
            "a = 1\nb = 0\nc = 3\n",
        ),
        (
            r#"{"selector":"L2","replacement":"b = 0"}"#,
            "a = 1\nb = 0\nc = 3\n",
        ),
    ] {
        fs::write(root.join("batch.py"), "a = 1\nb = 2").unwrap();
        let rev = revision(root, "batch.py");
        let batch =
            format!(r#"[{replaced},{{"selector":"L2","mode":"after","replacement":"c = 3\n"}}]"#);
        let output = justless(
            root,
            &["edit", "batch.py", "--batch", "--revision", &rev],
            batch.as_bytes(),
        );
        assert!(output.status.success(), "{}", text(&output.stderr));
        assert_eq!(
            fs::read_to_string(root.join("batch.py")).unwrap(),
            after,
            "{replaced}"
        );
    }

    // Inserting nothing leaves the file, final newline and all, as it was.
    fs::write(root.join("empty.txt"), "a\nb").unwrap();
    let selector = format!("{}#L2", revision(root, "empty.txt"));
    let output = justless(root, &["edit", "empty.txt", &selector, "--after"], b"");
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert_eq!(fs::read_to_string(root.join("empty.txt")).unwrap(), "a\nb");
}
