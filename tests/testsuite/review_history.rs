//! History review: regressions for run history state files that are named
//! pipes. Each blocked a hook or the status line for good. Each test failed
//! before its fix, and kills the command at a deadline so a regression fails
//! instead of hanging. Named pipes are Unix's, so these run on Unix.
#![cfg(unix)]
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::json;
use tempfile::TempDir;

use crate::common::{BIN, text};

fn mkfifo(path: &Path) {
    assert!(
        Command::new("mkfifo").arg(path).status().unwrap().success(),
        "mkfifo {}",
        path.display()
    );
}

/// Runs Justless with `args` in `dir` and `input` on stdin, killed if it is
/// still running after 30 seconds.
fn bounded(dir: &Path, args: &[&str], input: &[u8], case: &str) -> Output {
    let mut child = Command::new(BIN)
        .args(args)
        .current_dir(dir)
        .env("CLAUDE_CONFIG_DIR", dir.join(".no-claude-config"))
        .env_remove("CLAUDE_PROJECT_DIR")
        .env_remove("JUSTLESS_DISABLE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if child.try_wait().unwrap().is_some() {
            return child.wait_with_output().unwrap();
        }
        if Instant::now() > deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("{case}: blocked on a named pipe");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn antigravity_session_start_skips_a_run_record_that_is_a_named_pipe() {
    let base = TempDir::new().unwrap();
    let root = base.path().join("project");
    fs::create_dir_all(&root).unwrap();
    let ran = Command::new(BIN)
        .args(["run", "--", "echo", "hi"])
        .current_dir(&root)
        .output()
        .unwrap();
    assert!(ran.status.success(), "{}", text(&ran.stderr));
    // `history::summary` and the check for any earlier run opened this.
    let run = root.join(".justless/runs/run-fifo");
    fs::create_dir_all(&run).unwrap();
    mkfifo(&run.join("record.json"));
    let input = json!({"workspacePaths":[root]}).to_string();
    let output = bounded(
        base.path(),
        &["hook-agy", "session-start"],
        input.as_bytes(),
        "runs/run-fifo/record.json",
    );
    assert!(output.status.success(), "{}", text(&output.stderr));
    let answer: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(answer["injectSteps"].is_array(), "{answer}");
}

#[test]
fn status_line_skips_an_archive_recall_log_that_is_a_named_pipe() {
    let base = TempDir::new().unwrap();
    let root = base.path();
    fs::create_dir_all(root.join(".justless")).unwrap();
    // `history::archive_recalls` opened this for every status line.
    mkfifo(&root.join(".justless/archive-recalls.jsonl"));
    let input = json!({"session_id":"s1","cwd":root,
        "workspace":{"current_dir":root,"project_dir":root},
        "cost":{"total_duration_ms":1000}})
    .to_string();
    let output = bounded(
        root,
        &["statusline"],
        input.as_bytes(),
        "archive-recalls.jsonl",
    );
    // Claude Code blanks the status line on a non-zero exit or empty output.
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert_eq!(text(&output.stdout).lines().count(), 1, "{output:?}");
}

#[test]
fn run_and_resume_skip_run_state_that_is_a_named_pipe() {
    let base = TempDir::new().unwrap();
    let root = base.path();
    let ran = bounded(root, &["run", "--", "echo", "hi"], b"", "first run");
    assert!(ran.status.success(), "{}", text(&ran.stderr));
    // Pruning after each run read every rerun baseline.
    fs::create_dir_all(root.join(".justless/baselines")).unwrap();
    mkfifo(&root.join(".justless/baselines/fifo"));
    let output = bounded(root, &["run", "--", "echo", "again"], b"", "baselines/fifo");
    assert!(output.status.success(), "{}", text(&output.stderr));
    // `resume` listed runs through this record.
    let run = root.join(".justless/runs/run-fifo");
    fs::create_dir_all(&run).unwrap();
    mkfifo(&run.join("record.json"));
    let output = bounded(root, &["resume"], b"", "runs/run-fifo/record.json");
    assert!(output.status.success(), "{}", text(&output.stderr));
}

#[test]
fn run_and_stats_skip_adaptive_state_that_is_a_named_pipe() {
    let base = TempDir::new().unwrap();
    let root = base.path();
    let ran = bounded(root, &["run", "--", "echo", "hi"], b"", "first run");
    assert!(ran.status.success(), "{}", text(&ran.stderr));
    // `adaptive::refresh` reads every unseen run record, and `load_index` /
    // `read_state` read `budget-runs.json` and `budgets.json`.
    let run = root.join(".justless/runs/run-fifo");
    fs::create_dir_all(&run).unwrap();
    mkfifo(&run.join("record.json"));
    let budget_runs = root.join(".justless/budget-runs.json");
    let _ = fs::remove_file(&budget_runs);
    mkfifo(&budget_runs);
    let budgets = root.join(".justless/budgets.json");
    let _ = fs::remove_file(&budgets);
    mkfifo(&budgets);
    let output = bounded(
        root,
        &["run", "--", "echo", "after-fifo"],
        b"",
        "run with adaptive FIFOs",
    );
    assert!(output.status.success(), "{}", text(&output.stderr));
    let output = bounded(root, &["stats"], b"", "stats with adaptive FIFOs");
    assert!(output.status.success(), "{}", text(&output.stderr));
}

#[test]
fn status_line_skips_run_record_and_transcript_named_pipes() {
    let base = TempDir::new().unwrap();
    let root = base.path();
    let run = root.join(".justless/runs/run-fifo");
    fs::create_dir_all(&run).unwrap();
    mkfifo(&run.join("record.json"));
    let transcript = base.path().join("transcript.jsonl");
    mkfifo(&transcript);
    let input = json!({
        "session_id": "s1",
        "transcript_path": transcript,
        "cwd": root,
        "workspace": {"current_dir": root, "project_dir": root},
        "cost": {"total_duration_ms": 1000}
    })
    .to_string();
    let output = bounded(
        root,
        &["statusline"],
        input.as_bytes(),
        "statusline with record.json and transcript FIFOs",
    );
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert_eq!(text(&output.stdout).lines().count(), 1, "{output:?}");
}

#[test]
fn recall_and_hooks_skip_session_and_tool_use_named_pipes() {
    let base = TempDir::new().unwrap();
    let root = base.path();
    fs::create_dir_all(root.join(".justless/tool-uses")).unwrap();
    mkfifo(&root.join(".justless/tool-uses/fifo.json"));
    mkfifo(&root.join(".justless/archive-recalls.jsonl"));
    let output = bounded(
        root,
        &["recall", "--list", "anything"],
        b"",
        "recall --list with tool-use FIFO",
    );
    assert!(output.status.success(), "{}", text(&output.stderr));
}

#[test]
fn stream_readers_refuse_a_run_stdout_that_is_a_named_pipe() {
    let base = TempDir::new().unwrap();
    let root = base.path();
    let ran = bounded(
        root,
        &["run", "--", "sh", "-c", "echo upload failed"],
        b"",
        "first run",
    );
    assert!(ran.status.success(), "{}", text(&ran.stderr));
    let runs = root.join(".justless/runs");
    let id = fs::read_dir(&runs)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .find(|name| name.starts_with("run-"))
        .unwrap();
    let stdout = runs.join(&id).join("stdout");
    fs::remove_file(&stdout).unwrap();
    mkfifo(&stdout);
    // `log` and `search` name the one run, so they fail; `history` and `lookup
    // --logs` read every run and pass over this one.
    for (args, succeeds) in [
        (vec!["log", id.as_str()], false),
        (vec!["search", id.as_str(), "upload"], false),
        (vec!["history", "upload"], true),
        (vec!["lookup", "upload", "--logs"], true),
    ] {
        let output = bounded(root, &args, b"", &format!("{args:?} on runs/RUN/stdout"));
        assert_eq!(
            output.status.success(),
            succeeds,
            "{args:?}: {}",
            text(&output.stderr)
        );
    }
}

#[test]
fn index_lock_and_ignore_files_that_are_named_pipes_never_block() {
    let base = TempDir::new().unwrap();
    let root = base.path();
    fs::create_dir_all(root.join("src/held")).unwrap();
    fs::write(
        root.join("src/app.py"),
        "def retry_upload():\n    return 1\n",
    )
    .unwrap();
    fs::write(root.join("src/held/h.py"), "def held_fn():\n    return 2\n").unwrap();
    let ran = bounded(root, &["query", "retry_upload"], b"", "first query");
    assert!(ran.status.success(), "{}", text(&ran.stderr));
    // `index::read_bin_if_active` read the source index whole.
    let bin = root.join(".justless/index.bin");
    fs::remove_file(&bin).unwrap();
    mkfifo(&bin);
    let output = bounded(root, &["query", "retry_upload"], b"", ".justless/index.bin");
    assert!(!output.status.success());
    fs::remove_file(&bin).unwrap();
    // `history::prune` checked each run's lock through `capture::recording`.
    let run = root.join(".justless/runs/run-fifo");
    fs::create_dir_all(&run).unwrap();
    mkfifo(&run.join("active.lock"));
    let output = bounded(
        root,
        &["run", "--", "echo", "hi"],
        b"",
        "runs/RUN/active.lock",
    );
    assert!(output.status.success(), "{}", text(&output.stderr));
    // Outside Git, the walker read each folder's ignore files.
    mkfifo(&root.join("src/held/.gitignore"));
    let output = bounded(root, &["query", "retry_upload"], b"", "src/held/.gitignore");
    assert!(output.status.success(), "{}", text(&output.stderr));
    let output = bounded(root, &["query", "held_fn"], b"", "src/held/.gitignore");
    assert!(
        !output.status.success(),
        "a folder with a piped ignore file is left out"
    );
    mkfifo(&root.join(".gitignore"));
    let output = bounded(root, &["query", "retry_upload"], b"", ".gitignore");
    assert_eq!(
        text(&output.stderr),
        "justless: .gitignore is not a regular file\n"
    );
}
