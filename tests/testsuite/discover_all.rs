//! `discover --all` ranks every project agents worked in on the machine by the
//! shell output that reached them without Justless. Every client's folders live in
//! a temporary home, and the scanned projects are checked to be left as they were.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{Value, json};
use tempfile::TempDir;

use crate::common::{BIN, has, lacks, text};

/// A secret-shaped program name and a path-shaped one, which labels must hide.
const TOKEN: &str = concat!("ghp", "_", "16C7e42F292c6912E7710c838347Ae178B4a");
const KEY_PATH: &str = concat!("./wJalrXUtnFEMI/K7MDENG/", "bPxRfiCYEXAMPLEKEY");

struct Machine {
    _temp: TempDir,
    base: PathBuf,
    home: PathBuf,
}

impl Machine {
    fn new() -> Self {
        let temp = TempDir::new().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let home = base.join("home");
        fs::create_dir_all(&home).unwrap();
        Self {
            _temp: temp,
            base,
            home,
        }
    }

    /// A Git checkout at `path` under the machine's folder.
    fn project(&self, path: &str) -> PathBuf {
        let root = self.base.join(path);
        fs::create_dir_all(root.join(".git")).unwrap();
        root
    }

    /// `justless ARGS` with every client's folders in the temporary home, and only
    /// `tmp/` counting as a temporary folder.
    fn run(&self, args: &[&str]) -> Output {
        let home = &self.home;
        Command::new(BIN)
            .args(args)
            .current_dir(&self.base)
            .env("HOME", home)
            .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
            .env("CODEX_HOME", home.join(".codex"))
            .env("XDG_STATE_HOME", home.join(".local/state"))
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env(
                "JUSTLESS_TEST_AGY_HOME",
                home.join(".gemini/antigravity-cli"),
            )
            .env("JUSTLESS_TEST_AGY_CONFIG_DIR", home.join(".gemini/config"))
            .env("JUSTLESS_TEST_CLAUDE_MANAGED_DIR", home.join("managed"))
            .env("GEMINI_CLI_HOME", home.join(".gemini"))
            .env("CURSOR_HOME", home.join(".cursor"))
            .env("OPENCODE_DATA_DIR", home.join(".local/share/opencode"))
            .env("CLINE_TASKS_DIR", home.join("cline/tasks"))
            .env("ROO_TASKS_DIR", home.join("roo/tasks"))
            .env("JUSTLESS_TEST_TEMP_DIRS", self.base.join("tmp"))
            .env_remove("CLAUDE_PROJECT_DIR")
            .env_remove("APPDATA")
            .env_remove("JUSTLESS_DISABLE")
            .output()
            .unwrap()
    }

    fn stdout(&self, line: &str) -> String {
        let output = self.run(&line.split(' ').collect::<Vec<_>>());
        assert!(output.status.success(), "{line}: {}", text(&output.stderr));
        text(&output.stdout)
    }

    fn json(&self, line: &str) -> Value {
        serde_json::from_str(&self.stdout(line)).unwrap()
    }

    /// A Claude Code session started in `cwd`, in the transcript folder `dir`.
    fn claude_in(&self, dir: &Path, cwd: &Path, session: &str, calls: &[(&str, String)]) {
        fs::create_dir_all(dir).unwrap();
        let mut lines = Vec::new();
        for (n, (command, output)) in calls.iter().enumerate() {
            let id = format!("{session}-{n}");
            lines.push(json!({"type":"assistant","cwd":cwd,"timestamp":"2999-01-01T00:00:00Z",
                "message":{"content":[{"type":"tool_use","id":id,"name":"Bash","input":{"command":command}}]}}));
            lines.push(
                json!({"type":"user","cwd":cwd,"timestamp":"2999-01-01T00:00:01Z",
                "message":{"content":[{"type":"tool_result","tool_use_id":id,"content":output}]}}),
            );
        }
        let body: Vec<String> = lines.iter().map(Value::to_string).collect();
        fs::write(dir.join(format!("{session}.jsonl")), body.join("\n")).unwrap();
    }

    /// A Claude Code session started in `cwd`, where Claude Code keeps it.
    fn claude(&self, cwd: &Path, session: &str, calls: &[(&str, String)]) {
        let slug: String = (cwd.to_string_lossy().chars())
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let dir = self.home.join(".claude/projects").join(slug);
        self.claude_in(&dir, cwd, session, calls);
    }

    /// A Codex thread started in `cwd`.
    fn codex(&self, cwd: &Path, thread: &str, calls: &[(&str, String)]) {
        let dir = self.home.join(".codex/sessions/2026/11/19");
        fs::create_dir_all(&dir).unwrap();
        let mut records = vec![json!({"type": "session_meta", "payload": {
            "id": thread, "session_id": thread, "cwd": cwd, "source": "cli"}})];
        for (n, (command, output)) in calls.iter().enumerate() {
            let id = format!("{thread}-{n}");
            let arguments = json!({"cmd": command}).to_string();
            records.push(
                json!({"type": "response_item", "payload": {"type": "function_call",
                "name": "exec_command", "arguments": arguments, "call_id": id}}),
            );
            records.push(json!({"type": "response_item", "payload": {"type": "function_call_output",
                "call_id": id, "output": format!("Process exited with code 0\nOutput:\n{output}")}}));
        }
        let mut body = String::new();
        for mut record in records {
            record["timestamp"] = json!("2099-01-01T00:00:00.000Z");
            body.push_str(&format!("{record}\n"));
        }
        let name = format!("rollout-2026-11-19T10-00-00-{thread}.jsonl");
        fs::write(dir.join(name), body).unwrap();
    }

    /// An Antigravity CLI conversation in `workspace` that ran `command`.
    fn agy(&self, workspace: &Path, id: &str, command: &str, output: &str) {
        let agy = self.home.join(".gemini/antigravity-cli");
        let logs = agy.join("brain").join(id).join(".system_generated/logs");
        fs::create_dir_all(&logs).unwrap();
        let steps = [
            json!({"type":"PLANNER_RESPONSE","created_at":"2099-01-01T00:00:00Z","tool_calls":[
                {"name":"run_command","args":{"CommandLine":command}}]}),
            json!({"type":"GENERIC","created_at":"2099-01-01T00:00:01Z",
                "content":format!("Command exited with code 0.\n\nCommand output:\n{output}")}),
        ];
        let body: Vec<String> = steps.iter().map(Value::to_string).collect();
        fs::write(logs.join("transcript_full.jsonl"), body.join("\n")).unwrap();
        let entry = json!({"conversationId": id, "workspace": workspace});
        fs::write(agy.join("history.jsonl"), format!("{entry}\n")).unwrap();
    }
}

/// Every path under `dir` with its size and modification time, without
/// following symlinks.
fn snapshot(dir: &Path, out: &mut BTreeMap<PathBuf, (u64, std::time::SystemTime)>) {
    for entry in fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        let meta = fs::symlink_metadata(&path).unwrap();
        out.insert(path.clone(), (meta.len(), meta.modified().unwrap()));
        if meta.is_dir() {
            snapshot(&path, out);
        }
    }
}

fn project<'a>(report: &'a Value, root: &Path) -> &'a Value {
    let root = root.to_str().unwrap();
    let projects = report["projects"].as_array().unwrap();
    let found = projects.iter().find(|p| p["root"] == root);
    found.unwrap_or_else(|| panic!("no {root} in {report:#}"))
}

fn agent<'a>(project: &'a Value, key: &str) -> &'a Value {
    let agents = project["agents"].as_array().unwrap();
    let found = agents.iter().find(|a| a["agent"] == key);
    found.unwrap_or_else(|| panic!("no {key} in {project:#}"))
}

#[test]
fn discover_all_ranks_projects_by_unrouted_output_and_changes_nothing() {
    let machine = Machine::new();
    let alpha = machine.project("dev/alpha");
    let beta = machine.project("dev/beta");
    let nested = machine.project("dev/beta/.claude/worktrees/wt");
    let gamma = machine.project("tmp/gamma");
    let linked = machine.project("dev/linked");
    let hooked = machine.project("dev/hooked");
    let quiet = machine.project("dev/quiet");

    machine.claude(
        &alpha,
        "a1",
        &[
            ("cargo test", "t".repeat(3000)),
            ("npm test", "ok\n[justless run-abc] exit 0".into()),
        ],
    );
    machine.claude(&beta, "b1", &[("cargo build", "b".repeat(8000))]);
    machine.codex(
        &beta,
        "thread-beta",
        &[
            ("cargo test", "c".repeat(5000)),
            (&format!("{TOKEN} status"), "s".repeat(700)),
            (&format!("{KEY_PATH} --version"), "v".repeat(600)),
        ],
    );
    // A thread started in a worktree inside beta counts there, not in beta too.
    machine.codex(
        &nested,
        "thread-nested",
        &[("cargo check", "k".repeat(1000))],
    );
    fs::create_dir_all(nested.join(".codex")).unwrap();
    let codex_hooks = json!({"hooks": {"PreToolUse": [{"matcher": "Bash",
        "hooks": [{"type": "command", "command": "justless hook-codex bash"}]}]}});
    fs::write(nested.join(".codex/hooks.json"), codex_hooks.to_string()).unwrap();
    machine.agy(&hooked, "conv-1", "cargo clippy", &"w".repeat(400));
    fs::create_dir_all(hooked.join(".agents")).unwrap();
    let agy_hooks = json!({"justless": {"PreToolUse": [{"matcher": "run_command",
        "hooks": [{"type": "command", "command": "justless hook-agy pre"}]}]}});
    fs::write(hooked.join(".agents/hooks.json"), agy_hooks.to_string()).unwrap();
    machine.claude(&gamma, "g1", &[("cargo test", "g".repeat(30_000))]);
    machine.claude(&quiet, "q1", &[("ls", "q".repeat(10))]);
    // A transcript folder that is a symlink is never read.
    let elsewhere = machine.base.join("elsewhere/claude");
    machine.claude_in(
        &elsewhere,
        &linked,
        "l1",
        &[("cargo test", "l".repeat(50_000))],
    );
    let slug: String = (linked.to_string_lossy().chars())
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    std::os::unix::fs::symlink(&elsewhere, machine.home.join(".claude/projects").join(slug))
        .unwrap();
    // Neither is a transcript root that is a symlink.
    let cursor = machine.base.join("elsewhere/cursor");
    let transcripts = cursor.join("p/agent-transcripts");
    fs::create_dir_all(&transcripts).unwrap();
    let line = json!({"cwd": linked, "role": "assistant", "content": "hello"});
    fs::write(transcripts.join("c.jsonl"), format!("{line}\n")).unwrap();
    fs::create_dir_all(machine.home.join(".cursor")).unwrap();
    std::os::unix::fs::symlink(&cursor, machine.home.join(".cursor/projects")).unwrap();

    let mut before = BTreeMap::new();
    snapshot(&machine.base, &mut before);

    let report = machine.json("discover --all --json --plan");
    let roots: Vec<&str> = (report["projects"].as_array().unwrap().iter())
        .map(|p| p["root"].as_str().unwrap())
        .collect();
    let path = |root: &Path| root.to_str().unwrap().to_owned();
    // Largest unrouted output first; the temporary and linked projects are absent.
    assert_eq!(
        roots,
        [
            path(&beta),
            path(&alpha),
            path(&nested),
            path(&hooked),
            path(&quiet)
        ],
        "{report:#}"
    );
    assert_eq!(report["temporary_projects_left_out"], 1);
    assert_eq!(report["include_temp"], false);

    let beta_row = project(&report, &beta);
    assert_eq!(agent(beta_row, "codex")["commands"], 3, "{beta_row:#}");
    assert_eq!(agent(beta_row, "codex")["sessions"], 1);
    assert_eq!(agent(beta_row, "claude")["commands"], 1);
    assert_eq!(agent(beta_row, "claude")["hooks"], "none");
    assert_eq!(beta_row["unrouted_output_bytes"], beta_row["output_bytes"]);
    let nested_row = project(&report, &nested);
    assert_eq!(agent(nested_row, "codex")["commands"], 1);
    assert_eq!(agent(nested_row, "codex")["hooks"], "project");
    let alpha_row = project(&report, &alpha);
    assert_eq!(alpha_row["commands"], 2);
    assert_eq!(alpha_row["routed_commands"], 1);
    assert_eq!(alpha_row["unrouted_commands"], 1);
    assert_eq!(alpha_row["unrouted_output_bytes"], 3000);
    assert_eq!(alpha_row["compact_now_output_bytes"], 3000);
    assert!(alpha_row["unrouted_estimated_tokens"].as_u64().unwrap() > 1000);
    assert_eq!(alpha_row["families"][0]["label"], "cargo test");
    assert_eq!(agent(project(&report, &hooked), "agy")["hooks"], "project");

    // Each command counts once, so the totals are the sum of the rows.
    let rows = report["projects"].as_array().unwrap();
    for key in ["commands", "output_bytes", "unrouted_output_bytes"] {
        let sum: u64 = rows.iter().map(|p| p[key].as_u64().unwrap()).sum();
        assert_eq!(report["totals"][key], sum, "{key}");
    }
    assert_eq!(report["totals"]["projects"], 5);
    assert!(
        report["token_estimate"]
            .as_str()
            .unwrap()
            .contains("bytes per token")
    );

    // Three projects lack Claude Code hooks that global hooks would serve, so one
    // `init --global` covers them; one lacks Codex's, while the worktree and the
    // Antigravity CLI project have their own.
    let fixes: Vec<&str> = (report["fixes"].as_array().unwrap().iter())
        .map(|fix| fix.as_str().unwrap())
        .collect();
    let codex_fix = format!(
        "justless --root {} init --hooks --agent codex",
        beta.display()
    );
    assert_eq!(
        fixes,
        ["justless init --global --agent claude", codex_fix.as_str()]
    );

    // Labels only: no argument, secret or output text.
    let text_report = machine.stdout("discover --all --plan");
    for output in [report.to_string(), text_report.clone()] {
        for leak in [
            TOKEN,
            "bPxRfiCYEXAMPLEKEY",
            "K7MDENG",
            "tttttttttt",
            "--version",
        ] {
            lacks(&output, leak);
        }
    }
    let codex_labels: Vec<&str> = (beta_row["families"].as_array().unwrap().iter())
        .map(|family| family["label"].as_str().unwrap())
        .collect();
    assert!(codex_labels.contains(&"other"), "{codex_labels:?}");

    has(&text_report, "unrouted/all");
    has(&text_report, &format!("{}  ", beta.display()));
    has(&text_report, "Claude Code (no hooks), Codex (no hooks)");
    has(&text_report, "Codex (project hooks)");
    has(&text_report, "  justless init --global --agent claude\n");
    has(&text_report, "Left out 1 project(s) in temporary folders");
    assert!(
        text_report.find(&path(&beta)) < text_report.find(&path(&alpha)),
        "{text_report}"
    );

    // With --include-temp the temporary project ranks first.
    let all = machine.json("discover --all --json --include-temp");
    assert_eq!(all["projects"][0]["root"], path(&gamma).as_str());
    assert_eq!(all["temporary_projects_left_out"], 0);

    // Reading changed nothing: no `.justless/`, registry or project file appeared.
    let mut after = BTreeMap::new();
    snapshot(&machine.base, &mut after);
    assert_eq!(before, after);
}

#[test]
fn discover_all_rejects_root_and_keeps_single_project_discover() {
    let machine = Machine::new();
    let alpha = machine.project("dev/alpha");
    machine.claude(&alpha, "a1", &[("cargo test", "t".repeat(100))]);
    let root = alpha.to_str().unwrap();
    for args in [
        vec!["--root", root, "discover", "--all"],
        vec!["discover", "--all", "--root", root],
    ] {
        let output = machine.run(&args);
        assert!(!output.status.success(), "{args:?}");
        has(&text(&output.stderr), "discover --all scans every project");
    }
    let output = machine.run(&["discover", "--include-temp"]);
    assert!(!output.status.success());
    // Without --all, discover reports the one project as before.
    let single = machine.json(&format!("--root {root} discover --json"));
    assert_eq!(single["commands"], 1);
    assert!(single.get("projects").is_none());
    let empty = Machine::new();
    has(
        &empty.stdout("discover --all"),
        "No agent shell commands found",
    );
}
