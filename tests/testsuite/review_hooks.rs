//! Review regressions in the command hooks of clients that run a rewritten
//! command without asking. Every command points the home, client config and
//! state directories at a temporary directory.

use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use serde_json::{Value, json};
use tempfile::TempDir;

/// A throwaway Cargo project with a `.env` file, and the temporary base folder.
fn project() -> (TempDir, PathBuf) {
    let temp = TempDir::new().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let root = base.join("project");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(base.join("home")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"p\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
    fs::write(root.join(".env"), "SECRET=1\n").unwrap();
    (temp, base)
}

/// What the `handler` hook answers for `command`, with each client's session ID.
fn answer(base: &std::path::Path, handler: &str, command: &str) -> Value {
    let root = base.join("project");
    let home = base.join("home");
    let input = match handler {
        "hook-cursor" => json!({"tool_name":"Shell","cwd":root,"conversation_id":"s1",
            "tool_input":{"command":command,"working_directory":root}}),
        "hook-copilot" => json!({"cwd":root,"toolName":"bash","sessionId":"s1",
            "toolArgs":{"command":command}}),
        "hook-agy" => json!({"cwd":root,"workspacePaths":[root],"conversationId":"s1",
            "toolCall":{"name":"run_command","args":{"CommandLine":command}}}),
        _ => json!({"hook_event_name":"PreToolUse","tool_name":"Bash","session_id":"s1",
            "cwd":root,"tool_input":{"command":command}}),
    };
    let mut child = Command::new(env!("CARGO_BIN_EXE_justless"))
        .args([handler, "before-command"])
        .current_dir(&root)
        .env("HOME", &home)
        .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
        .env("CODEX_HOME", home.join(".codex"))
        .env("XDG_STATE_HOME", home.join(".local/state"))
        .env("JUSTLESS_TEST_AGY_CONFIG_DIR", home.join(".agy"))
        .env("JUSTLESS_TEST_AGY_HOME", home.join(".agyhome"))
        .env("JUSTLESS_TEST_CURSOR_CONFIG_DIR", home.join(".cursor"))
        .env("JUSTLESS_TEST_GEMINI_CONFIG_DIR", home.join(".gemini"))
        .env_remove("CLAUDE_PROJECT_DIR")
        .env_remove("JUSTLESS_DISABLE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{handler} {command}");
    serde_json::from_slice(&output.stdout).unwrap_or_else(|_| {
        panic!(
            "{handler} {command}: {}",
            String::from_utf8_lossy(&output.stdout)
        )
    })
}

/// The command the hook runs instead, if it rewrote one.
fn rewritten(answer: &Value) -> Option<&str> {
    [
        &answer["hookSpecificOutput"]["updatedInput"]["command"],
        &answer["updated_input"]["command"],
        &answer["modifiedArgs"]["command"],
        &answer["overwrite"]["CommandLine"],
    ]
    .into_iter()
    .find_map(Value::as_str)
}

/// Codex, Cursor, Copilot and Antigravity CLI run a hook's rewrite without asking,
/// so the `--session` they add to a `justless read`, `expand`, `context` or `pack`
/// call must not vouch for a program that is not the `justless` on `PATH`, for a
/// `--root` that moves the read anywhere on the machine, or for a file that holds
/// credentials, which `cat .env` already keeps as written. Such a call stays as
/// written, for the client to judge, while a plain call still gets the flag.
#[test]
fn approving_hooks_add_session_only_to_calls_they_can_vouch_for() {
    let (_temp, base) = project();
    for handler in ["hook-codex", "hook-cursor", "hook-copilot", "hook-agy"] {
        let plain = answer(&base, handler, "justless context --symbol main");
        assert!(
            rewritten(&plain).is_some_and(|command| {
                command.starts_with("justless context --symbol main --session ")
            }),
            "{handler}: {plain}"
        );
        for command in [
            "./justless read src/main.rs",
            "bin/justless context --symbol main",
            "/var/tmp/elsewhere/justless pack 'fix main'",
            "justless --root / read etc/hostname",
            "justless read --root / etc/hostname",
            "justless read --root=/ etc/hostname",
            "justless read .env",
            "justless read src/../.env --outline",
            "justless expand .env L1-1",
            "justless context --at .env:1",
            "justless context --at=.env:1",
        ] {
            let answer = answer(&base, handler, command);
            assert_eq!(rewritten(&answer), None, "{handler} {command}: {answer}");
            assert_ne!(
                answer["hookSpecificOutput"]["permissionDecision"], "allow",
                "{handler} {command}: {answer}"
            );
            assert_ne!(
                answer["permission"], "allow",
                "{handler} {command}: {answer}"
            );
        }
    }
}
