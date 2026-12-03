//! Q19 audit: regressions for the bugs found in hooks that approve a rewritten
//! read of a file that may hold a credential, `move` paths that end like a
//! directory, project hooks started in a removed folder, `query --exclude` with a
//! leading `./`, and named pipes in a linked worktree's state for `stats`. Each
//! test failed before its fix. Command hooks pass every command through on
//! Windows, and named pipes are Unix's, so these run on Unix.
#![cfg(unix)]
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;

use crate::common::{BIN, git, piped, text};

/// The answer of the `before-command` hook `handler` to `command` run in `root`.
fn hook(root: &Path, handler: &str, command: &str) -> Value {
    let input = match handler {
        "hook-cursor" => json!({"tool_name":"Shell","cwd":root,"tool_input":{"command":command}}),
        "hook-copilot" => json!({"cwd":root,"toolName":"bash","toolArgs":{"command":command}}),
        "hook-agy" => json!({"workspacePaths":[root],
            "toolCall":{"name":"run_command","args":{"CommandLine":command,"Cwd":root}}}),
        _ => json!({"hook_event_name":"PreToolUse","tool_name":"Bash","cwd":root,
            "tool_input":{"command":command}}),
    };
    let output = piped(
        Command::new(BIN)
            .args([handler, "before-command"])
            .current_dir(root)
            .env_remove("CLAUDE_PROJECT_DIR")
            .env_remove("JUSTLESS_DISABLE"),
        input.to_string().as_bytes(),
    );
    assert!(
        output.status.success(),
        "{handler}: {}",
        text(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

/// The rewritten command that the client runs without asking, as `handler`'s
/// `answer` hands it over. Copilot does not document whether it asks again for a
/// rewritten command, so its hook is held to the same rule.
fn approved(handler: &str, answer: &Value) -> Option<String> {
    let command = match handler {
        "hook-codex" => (answer["hookSpecificOutput"]["permissionDecision"] == "allow")
            .then(|| &answer["hookSpecificOutput"]["updatedInput"]["command"]),
        "hook-cursor" => {
            (answer["permission"] == "allow").then(|| &answer["updated_input"]["command"])
        }
        "hook-copilot" => Some(&answer["modifiedArgs"]["command"]),
        "hook-agy" => (answer["decision"] == "allow").then(|| &answer["overwrite"]["CommandLine"]),
        _ => None,
    }?;
    command.as_str().map(str::to_owned)
}

const APPROVING: [&str; 4] = ["hook-codex", "hook-cursor", "hook-copilot", "hook-agy"];

#[test]
fn approving_hooks_never_approve_a_read_of_a_secret_file_cut_or_not() {
    let temp = TempDir::new().unwrap();
    let root = temp.path().canonicalize().unwrap();
    git(&root, &["init", "-q"]);
    let source: String = (1..=40)
        .map(|n| format!("pub fn value_{n}() -> usize {{ {n} }} // a long enough line\n"))
        .collect();
    fs::write(root.join("a.rs"), source).unwrap();
    let dotenv = concat!("DB_PASS", "WORD=hunter2-not-real\n", "MODE=dev\n");
    fs::write(root.join(".env"), dotenv).unwrap();
    fs::write(root.join(".env.production"), dotenv).unwrap();
    let key = concat!(
        "-----BEGIN OPENSSH PRIV",
        "ATE KEY-----\n",
        "b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAAB\n",
        "-----END OPENSSH PRIV",
        "ATE KEY-----\n"
    );
    fs::write(root.join("id_ed25519"), key).unwrap();
    fs::create_dir_all(root.join("deploy")).unwrap();
    fs::write(root.join("deploy/server.pem"), "certificate body\nmore\n").unwrap();
    fs::create_dir_all(root.join(".ssh")).unwrap();
    fs::write(root.join(".ssh/config"), "Host build\n  User ci\n").unwrap();
    // No secret-looking name, but a line a run would redact.
    let token = concat!("token: gh", "p_", "Zx8Qw2Lr5Tn9Vb3Hk7Jm1Pd4Fs6Gy0Ce2Ua8\n");
    fs::write(root.join("notes.txt"), format!("plain line\n{token}")).unwrap();

    // The control: an ordinary source read piped into `cut` is still approved.
    for handler in APPROVING {
        let command = "sed -n 1,5p a.rs | cut -c1-10";
        let answer = hook(&root, handler, command);
        let rewritten = approved(handler, &answer);
        assert!(
            rewritten
                .as_deref()
                .is_some_and(|c| c.contains(" read --shell-range 1-5,raw -- a.rs | cut -c1-10")),
            "{handler}: {command} -> {answer}"
        );
    }
    for file in [
        ".env",
        ".env.production",
        "id_ed25519",
        "deploy/server.pem",
        ".ssh/config",
        ".git/config",
        "notes.txt",
    ] {
        for command in [
            format!("sed -n 1,5p {file} | cut -c1-10"),
            format!("cat {file} | cut -c1-80"),
            format!("head -n 5 {file} | cut -b -10"),
            format!("sed -n 1,5p {file}"),
            format!("head -n 3 {file}"),
        ] {
            for handler in APPROVING {
                let answer = hook(&root, handler, &command);
                assert_eq!(
                    approved(handler, &answer),
                    None,
                    "{handler}: {command} -> {answer}"
                );
                // Antigravity's no-op, a bare `allow`, would run the read without
                // asking too, so its second tier must rewrite it with `ask`.
                if handler == "hook-agy" {
                    assert_eq!(answer["decision"], "ask", "{command} -> {answer}");
                }
            }
        }
    }
    // A list that reads such a file among other reads is left whole, since these
    // clients would run every command in it without asking.
    for file in [".env", "notes.txt"] {
        for command in [
            format!("sed -n 1,5p a.rs && sed -n 1,5p {file}"),
            format!("sed -n 1,5p {file}; sed -n 1,5p a.rs"),
            format!("head -n 5 a.rs; head -n 3 {file} | cut -c1-10"),
        ] {
            for handler in APPROVING {
                let answer = hook(&root, handler, &command);
                assert_eq!(
                    approved(handler, &answer),
                    None,
                    "{handler}: {command} -> {answer}"
                );
                // Antigravity's no-op, a bare `allow`, would run the read without
                // asking too, so its second tier must rewrite it with `ask`.
                if handler == "hook-agy" {
                    assert_eq!(answer["decision"], "ask", "{command} -> {answer}");
                }
            }
        }
    }
}

/// `justless ARGS` run in `root`.
fn justless(root: &Path, args: &[&str]) -> std::process::Output {
    Command::new(BIN)
        .args(args)
        .current_dir(root)
        .output()
        .unwrap()
}

#[test]
fn move_refuses_a_path_that_ends_like_a_directory() {
    let temp = TempDir::new().unwrap();
    let root = temp.path().canonicalize().unwrap();
    git(&root, &["init", "-q"]);
    fs::write(root.join("Makefile"), "all:\n\techo hi\n").unwrap();
    fs::write(root.join("a.ts"), "export const a = 1;\n").unwrap();
    // `mv` reads a trailing `/` as a directory and refuses a file there.
    for args in [
        ["move", "Makefile", "build/"],
        ["move", "Makefile", "build/."],
        ["move", "Makefile/", "other"],
        ["move", "Makefile/.", "other"],
        ["move", "a.ts", "lib/"],
    ] {
        let output = justless(&root, &args);
        let error = text(&output.stderr);
        assert!(
            !output.status.success(),
            "{args:?} moved: {}",
            text(&output.stdout)
        );
        assert!(error.contains("names a directory"), "{args:?}: {error}");
        assert!(
            root.join("Makefile").is_file() && root.join("a.ts").is_file(),
            "{args:?}"
        );
        for made in ["build", "other", "lib"] {
            assert!(!root.join(made).exists(), "{args:?} created {made}");
        }
    }
    let output = justless(&root, &["move", "Makefile", "build/Makefile"]);
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert!(root.join("build/Makefile").is_file());
}

#[test]
fn project_hooks_started_in_a_removed_folder_answer_with_the_no_op() {
    let temp = TempDir::new().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let project = base.join("project");
    fs::create_dir_all(project.join("src")).unwrap();
    git(&project, &["init", "-q"]);
    let removed = project.join("build");
    std::os::unix::fs::symlink(&removed, base.join("link")).unwrap();
    // Each call starts in `removed`, which is deleted before the hook runs, and
    // names a `cwd` that leads nowhere: through a link whose target is gone,
    // relative, or not at all. Exit status 2 would block the tool call.
    let gone = base.join("link/sub");
    let inputs = [
        json!({"hook_event_name":"PreToolUse","tool_name":"Bash","session_id":"s",
            "cwd":gone,"tool_input":{"command":"cargo test"}}),
        json!({"hook_event_name":"PreToolUse","tool_name":"Bash","session_id":"s",
            "cwd":"relative/dir","tool_input":{"command":"cargo test"}}),
        json!({"hook_event_name":"PreToolUse","tool_name":"Bash","session_id":"s",
            "tool_input":{"command":"cargo test"}}),
        json!({"workspacePaths":[gone],
            "toolCall":{"name":"run_command","args":{"CommandLine":"cargo test","Cwd":gone}}}),
    ];
    for (handler, mode, no_op) in [
        ("hook-claude", "before-command", "{}"),
        ("hook-claude", "session-start", "{}"),
        ("hook-codex", "before-command", "{}"),
        ("hook-codex", "session-start", "{}"),
        ("hook-agy", "before-command", r#"{"decision":"allow"}"#),
        ("hook-agy", "session-start", "{}"),
    ] {
        for input in &inputs {
            fs::create_dir_all(&removed).unwrap();
            let output = piped(
                Command::new("sh")
                    .args([
                        "-c",
                        "cd \"$1\" && rmdir \"$1\" && shift && exec \"$@\"",
                        "sh",
                    ])
                    .arg(&removed)
                    .arg(BIN)
                    .args([handler, mode])
                    .current_dir(&base)
                    .env_remove("CLAUDE_PROJECT_DIR")
                    .env_remove("JUSTLESS_DISABLE"),
                input.to_string().as_bytes(),
            );
            assert!(
                output.status.success(),
                "{handler} {mode} {input}: {}",
                text(&output.stderr)
            );
            assert_eq!(
                text(&output.stdout).trim(),
                no_op,
                "{handler} {mode} {input}"
            );
        }
    }
}

#[test]
fn query_exclude_reads_a_leading_dot_slash_from_the_workspace_root() {
    let temp = TempDir::new().unwrap();
    let root = temp.path().canonicalize().unwrap();
    git(&root, &["init", "-q"]);
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::create_dir_all(root.join("src/tests")).unwrap();
    fs::create_dir_all(root.join("tests")).unwrap();
    fs::write(
        root.join("src/lib.rs"),
        "pub fn target() -> u32 { 1 }\npub mod tests;\n",
    )
    .unwrap();
    fs::write(
        root.join("src/tests/mod.rs"),
        "pub fn inner() -> u32 { crate::target() }\n",
    )
    .unwrap();
    fs::write(
        root.join("tests/it.rs"),
        "fn t() { let _ = demo::target(); }\n",
    )
    .unwrap();
    // The callers `query` still shows with each `--exclude`.
    let callers = |globs: &[&str]| {
        let mut args = vec!["query", "target", "--view", "references"];
        for glob in globs {
            args.extend(["--exclude", glob]);
        }
        let output = justless(&root, &args);
        assert!(
            output.status.success(),
            "{args:?}: {}",
            text(&output.stderr)
        );
        let report = text(&output.stdout);
        ["at src/tests/mod.rs:", "at tests/it.rs:"]
            .into_iter()
            .filter(|caller| report.contains(caller))
            .collect::<Vec<_>>()
    };
    let inner = vec!["at src/tests/mod.rs:"];
    assert_eq!(callers(&[]), ["at src/tests/mod.rs:", "at tests/it.rs:"]);
    // Without a slash, a `.gitignore` glob matches at any depth.
    assert!(callers(&["tests"]).is_empty());
    // `./` names the workspace root, as a leading `/` does.
    for glob in [
        "/tests/**",
        "./tests/**",
        "./tests",
        "././tests/**",
        ".//tests/",
    ] {
        assert_eq!(callers(&[glob]), inner, "{glob}");
    }
    assert_eq!(
        callers(&["./src/tests/mod.rs"]),
        ["at tests/it.rs:"],
        "./src/tests/mod.rs"
    );
}

#[test]
fn stats_skips_named_pipes_in_a_linked_worktree_state() {
    let temp = TempDir::new().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let primary = base.join("primary");
    fs::create_dir_all(&primary).unwrap();
    git(&primary, &["init", "-q"]);
    fs::write(primary.join("main.rs"), "fn main() {}\n").unwrap();
    git(&primary, &["add", "."]);
    git(&primary, &["commit", "-qm", "init"]);
    let linked = base.join("linked");
    git(
        &primary,
        &["worktree", "add", "-q", linked.to_str().unwrap()],
    );
    // A run in each checkout that a preview clips, so `stats` also reads the
    // start of its streams to estimate tokens.
    for root in [&primary, &linked] {
        let output = justless(root, &["run", "--", "seq", "1", "5000"]);
        assert!(output.status.success(), "{}", text(&output.stderr));
    }
    let run = fs::read_dir(linked.join(".justless/runs"))
        .unwrap()
        .flatten()
        .find(|entry| entry.file_type().unwrap().is_dir())
        .unwrap()
        .path();
    // `stats --json` from the primary checkout, killed if it is still running
    // after 30 seconds.
    let stats = |case: &str| -> Value {
        let out = base.join("stats.json");
        let mut child = Command::new(BIN)
            .args(["stats", "--json"])
            .current_dir(&primary)
            .stdin(Stdio::null())
            .stdout(fs::File::create(&out).unwrap())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() > deadline {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("stats blocked on a named pipe at {case}");
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        assert!(status.success(), "{case}");
        serde_json::from_slice(&fs::read(&out).unwrap()).unwrap()
    };
    assert_eq!(stats("no pipe")["linked_worktrees"], 1);
    // Each of these files, as a named pipe, blocked `stats` for good.
    let saved = base.join("saved");
    for path in [
        linked.join(".justless/activity.json"),
        run.join("recalls.json"),
        run.join("stdout"),
        run.join("record.json"),
    ] {
        let existed = path.exists();
        if existed {
            fs::rename(&path, &saved).unwrap();
        }
        assert!(
            Command::new("mkfifo")
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
        let case = path.strip_prefix(&base).unwrap().display().to_string();
        let report = stats(&case);
        assert_eq!(report["linked_worktrees"], 1, "{case}: {report}");
        fs::remove_file(&path).unwrap();
        if existed {
            fs::rename(&saved, &path).unwrap();
        }
    }
}
