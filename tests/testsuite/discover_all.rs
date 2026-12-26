//! `discover --all` ranks every project agents worked in on the machine by the
//! shell output that reached them without Justless. Every client's folders live in
//! a temporary home, and the scanned projects are checked to be left as they were.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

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
        self.command(BIN).args(args).output().unwrap()
    }

    /// `program` in the machine's folder with every client's folders in the
    /// temporary home, and only `tmp/` counting as a temporary folder.
    fn command(&self, program: &str) -> Command {
        let home = &self.home;
        let mut command = Command::new(program);
        command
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
            .env_remove("JUSTLESS_DISABLE");
        command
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
        let meta = json!({"id": thread, "session_id": thread, "cwd": cwd, "source": "cli"});
        let calls: Vec<(&str, Option<&Path>, String)> = (calls.iter())
            .map(|(command, output)| (*command, None, output.clone()))
            .collect();
        self.rollout(thread, meta, &calls);
    }

    /// A Codex rollout named after `name` whose `session_meta` payload is `meta`,
    /// with each call run where the thread is or in its own `workdir`.
    fn rollout(&self, name: &str, meta: Value, calls: &[(&str, Option<&Path>, String)]) {
        let dir = self.home.join(".codex/sessions/2026/11/19");
        fs::create_dir_all(&dir).unwrap();
        let mut records = vec![json!({"type": "session_meta", "payload": meta})];
        for (n, (command, workdir, output)) in calls.iter().enumerate() {
            let id = format!("{name}-{n}");
            let mut arguments = json!({"cmd": command});
            if let Some(workdir) = workdir {
                arguments["workdir"] = json!(workdir);
            }
            records.push(
                json!({"type": "response_item", "payload": {"type": "function_call",
                "name": "exec_command", "arguments": arguments.to_string(), "call_id": id}}),
            );
            records.push(json!({"type": "response_item", "payload": {"type": "function_call_output",
                "call_id": id, "output": format!("Process exited with code 0\nOutput:\n{output}")}}));
        }
        let mut body = String::new();
        for mut record in records {
            record["timestamp"] = json!("2099-01-01T00:00:00.000Z");
            body.push_str(&format!("{record}\n"));
        }
        let name = format!("rollout-2026-11-19T10-00-00-{name}.jsonl");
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
        let history = agy.join("history.jsonl");
        let before = fs::read_to_string(&history).unwrap_or_default();
        fs::write(history, format!("{before}{entry}\n")).unwrap();
    }

    /// A Gemini CLI chat `name` in the project folder `root` that ran `command`.
    fn gemini(&self, root: &Path, name: &str, command: &str, output: &str) {
        let project = self.home.join(".gemini/tmp").join(name);
        fs::create_dir_all(project.join("chats")).unwrap();
        fs::write(project.join(".project_root"), root.to_str().unwrap()).unwrap();
        let call = json!({"name": "run_shell_command", "args": {"command": command},
            "result": [{"functionResponse": {"response": {"output": output}}}]});
        let chat = json!({"sessionId": name, "startTime": "2099-01-01T00:00:00Z",
            "lastUpdated": "2099-01-01T00:00:00Z",
            "messages": [{"type": "gemini", "timestamp": "2099-01-01T00:00:00Z", "toolCalls": [call]}]});
        let file = project.join(format!("chats/session-{name}.json"));
        fs::write(file, chat.to_string()).unwrap();
    }

    /// A Cline (`client` "cline") or Roo Code ("roo") task `id` holding `messages`,
    /// whose metadata names `folder` when there is one.
    fn task(&self, client: &str, id: &str, folder: Option<&Path>, messages: &Value) -> PathBuf {
        let dir = self.home.join(client).join("tasks").join(id);
        fs::create_dir_all(&dir).unwrap();
        if let Some(folder) = folder {
            let meta = json!({"cwd": folder});
            fs::write(dir.join("task_metadata.json"), meta.to_string()).unwrap();
        }
        let history = dir.join("api_conversation_history.json");
        fs::write(&history, messages.to_string()).unwrap();
        history
    }
}

/// A Cline or Roo Code conversation in `folder` that ran `command`.
fn task_messages(folder: &str, command: &str, output: &str) -> Value {
    let started = format!(
        "<environment_details>\n# Current Working Directory ({folder})\n</environment_details>"
    );
    let call = format!("<execute_command>\n<command>{command}</command>\n</execute_command>");
    let result =
        format!("[execute_command for '{command}'] Result:\nCommand executed.\nOutput:\n{output}");
    json!([
        {"role": "user", "content": [{"type": "text", "text": started}]},
        {"role": "assistant", "content": [{"type": "text", "text": call}]},
        {"role": "user", "content": [{"type": "text", "text": result}]},
    ])
}

/// A named pipe at `path`, which blocks whoever opens it for reading.
fn fifo(path: &Path) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let made = Command::new("mkfifo").arg(path).status().unwrap();
    assert!(made.success(), "mkfifo {}", path.display());
}

/// `command`'s output, or `None` when it still runs after `seconds`, then killed.
fn finished(command: &mut Command, seconds: u64) -> Option<Output> {
    let mut child = (command.stdin(Stdio::null()))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(seconds);
    while Instant::now() < deadline {
        if child.try_wait().unwrap().is_some() {
            return Some(child.wait_with_output().unwrap());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    child.kill().ok();
    child.wait().ok();
    None
}

/// The client keys of a `discover --all` row, in order.
fn keys(project: &Value) -> Vec<&str> {
    let agents = project["agents"].as_array().unwrap();
    agents
        .iter()
        .map(|a| a["agent"].as_str().unwrap())
        .collect()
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

#[test]
fn discover_all_leaves_out_sessions_in_left_out_folders() {
    let machine = Machine::new();
    // The machine's folder is a project around its temporary folder, `tmp/`.
    fs::create_dir_all(machine.base.join(".git")).unwrap();
    let outer = machine.base.clone();
    machine.claude(&outer, "o1", &[("ls", "o".repeat(10))]);
    let gamma = machine.project("tmp/gamma");
    machine.codex(&gamma, "t-gamma", &[("cargo test", "g".repeat(30_000))]);
    machine.agy(&gamma, "conv-gamma", "cargo clippy", &"a".repeat(7000));
    machine.gemini(&gamma, "gamma", "cargo build", &"m".repeat(9000));
    // A checkout deleted since its thread ran.
    let gone = machine.base.join("gone/proj");
    machine.codex(&gone, "t-gone", &[("cargo test", "x".repeat(12_000))]);
    // A thread started in the outer project ran one command in the temporary one.
    let meta = json!({"id": "t-outer", "session_id": "t-outer", "cwd": outer});
    let calls = [
        ("make", None, "k".repeat(500)),
        ("npm test", Some(gamma.as_path()), "n".repeat(3000)),
    ];
    machine.rollout("t-outer", meta, &calls);

    let report = machine.json("discover --all --json");
    let row = project(&report, &outer);
    // Only the clients that ran in the outer project itself, and only its commands.
    assert_eq!(keys(row), ["claude", "codex"], "{report:#}");
    assert_eq!(agent(row, "codex")["commands"], 1, "{report:#}");
    assert_eq!(agent(row, "codex")["output_bytes"], 535);
    assert_eq!(report["totals"]["commands"], 2);
    assert_eq!(report["projects"].as_array().unwrap().len(), 1);
    assert_eq!(report["temporary_projects_left_out"], 1);
    let fixes = report["fixes"].to_string();
    lacks(&fixes, "--agent agy");
    lacks(&fixes, "--agent gemini");

    // With --include-temp, the temporary project gets its own commands, wherever
    // the thread that ran them started; the deleted checkout's stay left out.
    let all = machine.json("discover --all --json --include-temp");
    let gamma_row = project(&all, &gamma);
    assert_eq!(keys(gamma_row), ["codex", "agy", "gemini"], "{all:#}");
    assert_eq!(agent(gamma_row, "codex")["commands"], 2, "{all:#}");
    assert_eq!(agent(project(&all, &outer), "codex")["commands"], 1);
    assert_eq!(all["totals"]["commands"], 6, "{all:#}");
}

#[test]
fn discover_all_credits_each_command_to_the_project_it_ran_in() {
    let machine = Machine::new();
    let mono = machine.project("dev/mono");
    let wt = machine.project("dev/mono/.worktrees/wt");
    machine.claude(&mono, "m1", &[("ls", "l".repeat(10))]);
    // A thread started in the worktree ran one command in the checkout around it,
    let meta = |cwd: &Path, id: &str| json!({"id": id, "session_id": id, "cwd": cwd});
    let calls = [
        ("cargo test", None, "w".repeat(1000)),
        ("cargo build", Some(mono.as_path()), "m".repeat(50_000)),
    ];
    machine.rollout("t-wt", meta(&wt, "t-wt"), &calls);
    // and one started in the checkout ran one in the worktree.
    let calls = [
        ("make", None, "k".repeat(2000)),
        ("npm test", Some(wt.as_path()), "n".repeat(4000)),
    ];
    machine.rollout("t-mono", meta(&mono, "t-mono"), &calls);
    // Two threads of one session in two projects, and two threads without ids.
    let a = machine.project("dev/a");
    let b = machine.project("dev/b/nested");
    let shared = |cwd: &Path, id: &str| json!({"id": id, "session_id": "shared", "cwd": cwd});
    let calls = [("cargo test", None, "a".repeat(30_000))];
    machine.rollout("t-a", shared(&a, "t-a"), &calls);
    machine.rollout(
        "t-b",
        shared(&b, "t-b"),
        &[("npm test", None, "b".repeat(1000))],
    );
    let c = machine.project("dev/c");
    let d = machine.project("dev/d/deeper");
    let calls = [("make", None, "c".repeat(25_000))];
    machine.rollout("t-c", json!({"cwd": c}), &calls);
    machine.rollout(
        "t-d",
        json!({"cwd": d}),
        &[("go test", None, "d".repeat(500))],
    );

    let report = machine.json("discover --all --json");
    // Every command counts once, in the project it ran in.
    assert_eq!(report["totals"]["commands"], 9, "{report:#}");
    let output = 10 + 50_035 + 2035 + 1035 + 4035 + 30_035 + 1035 + 25_035 + 535;
    assert_eq!(report["totals"]["output_bytes"], output);
    let codex = |root: &Path| agent(project(&report, root), "codex").clone();
    assert_eq!(codex(&mono)["commands"], 2);
    assert_eq!(codex(&mono)["output_bytes"], 50_035 + 2035);
    assert_eq!(codex(&mono)["sessions"], 2);
    assert_eq!(codex(&wt)["commands"], 2);
    assert_eq!(codex(&wt)["output_bytes"], 1035 + 4035);
    assert_eq!(codex(&a)["output_bytes"], 30_035);
    assert_eq!(codex(&b)["output_bytes"], 1035);
    assert_eq!(codex(&c)["output_bytes"], 25_035);
    assert_eq!(codex(&d)["output_bytes"], 535);
}

#[test]
fn discover_all_counts_every_thread_of_a_session_where_it_ran() {
    let machine = Machine::new();
    let mono = machine.project("dev/mono");
    let wt = machine.project("dev/mono/.worktrees/wt");
    // Two threads of one session, started in the checkout and in the worktree
    // inside it, each ran a command in the worktree. Only the checkout's scan
    // reads the thread started there.
    let meta = |cwd: &Path, id: &str| json!({"id": id, "session_id": "split", "cwd": cwd});
    let calls = [("cargo test", Some(wt.as_path()), "a".repeat(3000))];
    machine.rollout("t-mono", meta(&mono, "t-mono"), &calls);
    let calls = [("cargo build", None, "b".repeat(1000))];
    machine.rollout("t-wt", meta(&wt, "t-wt"), &calls);

    let report = machine.json("discover --all --json");
    let codex = agent(project(&report, &wt), "codex");
    assert_eq!(codex["commands"], 2, "{report:#}");
    assert_eq!(codex["output_bytes"], 3035 + 1035);
    assert_eq!(codex["sessions"], 1);
    assert_eq!(report["totals"]["commands"], 2);
}

#[test]
fn discover_all_counts_a_session_that_names_two_projects_once() {
    let machine = Machine::new();
    let a = machine.project("dev/a");
    let b = machine.project("dev/b");
    machine.claude(&a, "a1", &[("ls", "a".repeat(10))]);
    machine.claude(&b, "b1", &[("ls", "b".repeat(10))]);
    // A Cline task that records working in both projects,
    let mut messages = task_messages(a.to_str().unwrap(), "cargo test", &"c".repeat(2000));
    let later = format!(
        "<environment_details>\n# Current Working Directory ({})\n</environment_details>",
        b.display()
    );
    let later = json!({"role": "user", "content": [{"type": "text", "text": later}]});
    messages.as_array_mut().unwrap().push(later);
    machine.task("cline", "1999999999000", None, &messages);
    // an Antigravity CLI conversation recorded in both workspaces,
    machine.agy(&a, "conv-both", "cargo clippy", &"g".repeat(700));
    machine.agy(&b, "conv-both", "cargo clippy", &"g".repeat(700));
    // a Gemini CLI chat whose folders name both,
    let chats = machine.home.join(".gemini/tmp/both/chats");
    fs::create_dir_all(&chats).unwrap();
    let call = json!({"name": "run_shell_command", "args": {"command": "make"},
        "result": [{"functionResponse": {"response": {"output": "m".repeat(900)}}}]});
    let chat = json!({"sessionId": "both", "cwd": a, "projectRoot": b,
        "startTime": "2099-01-01T00:00:00Z", "lastUpdated": "2099-01-01T00:00:00Z",
        "messages": [{"type": "gemini", "timestamp": "2099-01-01T00:00:00Z", "toolCalls": [call]}]});
    fs::write(chats.join("session-both.json"), chat.to_string()).unwrap();
    // and an OpenCode session whose folder and worktree are the two.
    let storage = machine.home.join(".local/share/opencode/storage");
    let session = json!({"id": "ses_both", "directory": a, "worktree": b});
    fs::create_dir_all(storage.join("session/global")).unwrap();
    fs::write(
        storage.join("session/global/ses_both.json"),
        session.to_string(),
    )
    .unwrap();
    fs::create_dir_all(storage.join("message/ses_both")).unwrap();
    fs::write(storage.join("message/ses_both/msg_1.json"), "{}").unwrap();
    let part = json!({"type": "tool", "tool": "bash", "sessionID": "ses_both",
        "state": {"status": "completed", "input": {"command": "npm test"}, "output": "o".repeat(500),
            "time": {"start": 4_102_444_800_000_u64, "end": 4_102_444_800_001_u64}}});
    fs::create_dir_all(storage.join("part/msg_1")).unwrap();
    fs::write(storage.join("part/msg_1/prt_1.json"), part.to_string()).unwrap();

    let report = machine.json("discover --all --json");
    let projects = report["projects"].as_array().unwrap();
    let total = |key: &str| -> u64 {
        let agents = projects
            .iter()
            .flat_map(|p| p["agents"].as_array().unwrap());
        let found = agents.filter(|agent| agent["agent"] == key);
        found.map(|agent| agent["commands"].as_u64().unwrap()).sum()
    };
    for key in ["cline", "agy", "gemini", "opencode"] {
        assert_eq!(total(key), 1, "{key}: {report:#}");
    }
    assert_eq!(report["totals"]["commands"], 6, "{report:#}");
}

#[test]
fn discover_all_compares_recorded_folders_by_their_real_paths() {
    let machine = Machine::new();
    let real = machine.project("dev/real");
    fs::create_dir_all(real.join("sub")).unwrap();
    let other = machine.project("dev/other");
    fs::create_dir_all(machine.base.join("links")).unwrap();
    std::os::unix::fs::symlink(&real, machine.base.join("links/r")).unwrap();
    // A Claude Code session started through a symlinked parent folder,
    let via_link = machine.base.join("links/r/sub");
    machine.claude(&via_link, "via-link", &[("cargo test", "c".repeat(20_000))]);
    machine.claude(&real, "r1", &[("ls", "r".repeat(5))]);
    // and a Codex thread started in `real/../other`.
    let dotted = real.join("../other");
    machine.codex(&dotted, "t-dots", &[("cargo test", "x".repeat(30_000))]);

    let report = machine.json("discover --all --json");
    let real_row = project(&report, &real);
    assert_eq!(keys(real_row), ["claude"], "{report:#}");
    assert_eq!(agent(real_row, "claude")["commands"], 2, "{report:#}");
    assert_eq!(agent(real_row, "claude")["output_bytes"], 20_005);
    assert_eq!(agent(project(&report, &other), "codex")["commands"], 1);
    // One project's discover compares the same real paths.
    let single = |root: &Path| machine.json(&format!("--root {} discover --json", root.display()));
    assert_eq!(single(&other)["codex"]["commands"], 1);
    assert_eq!(single(&real)["codex"]["commands"], 0);
}

#[test]
fn discover_all_skips_hook_files_that_are_not_regular_files() {
    let machine = Machine::new();
    let piped = machine.project("dev/p");
    machine.claude(&piped, "p1", &[("cargo test", "p".repeat(100))]);
    fifo(&piped.join(".claude/settings.json"));
    let zero = machine.project("dev/q");
    machine.codex(&zero, "t-q", &[("cargo test", "q".repeat(100))]);
    fs::create_dir_all(zero.join(".codex")).unwrap();
    std::os::unix::fs::symlink("/dev/zero", zero.join(".codex/hooks.json")).unwrap();
    let rules = machine.project("dev/r");
    let messages = task_messages(rules.to_str().unwrap(), "cargo test", &"r".repeat(100));
    machine.task("roo", "1999999999000", Some(&rules), &messages);
    fifo(&rules.join(".roo/rules/justless.md"));
    // A settings file that links to a regular file still holds the project's hooks.
    let linked = machine.project("dev/s");
    machine.claude(&linked, "s1", &[("cargo test", "s".repeat(100))]);
    let hooks = json!({"hooks": {"PreToolUse": [{"matcher": "Bash", "hooks": [
        {"type": "command", "command": "justless hook-claude before-command"}]}]}});
    fs::write(machine.base.join("settings.json"), hooks.to_string()).unwrap();
    fs::create_dir_all(linked.join(".claude")).unwrap();
    let settings = linked.join(".claude/settings.json");
    std::os::unix::fs::symlink(machine.base.join("settings.json"), settings).unwrap();

    // Under a memory limit where supported (macOS rejects `ulimit -v` with
    // EINVAL), so reading /dev/zero whole fails rather than filling memory.
    let mut command = if cfg!(target_vendor = "apple") {
        let mut command = machine.command(BIN);
        command.args(["discover", "--all", "--json"]);
        command
    } else {
        let mut command = machine.command("/bin/sh");
        let script = "ulimit -v 2000000 && exec \"$0\" discover --all --json";
        command.args(["-c", script, BIN]);
        command
    };
    let output = finished(&mut command, 20).expect("discover --all blocked on a FIFO");
    assert!(output.status.success(), "{}", text(&output.stderr));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(agent(project(&report, &piped), "claude")["hooks"], "none");
    assert_eq!(agent(project(&report, &zero), "codex")["hooks"], "none");
    assert_eq!(agent(project(&report, &rules), "roo")["hooks"], "none");
    assert_eq!(
        agent(project(&report, &linked), "claude")["hooks"],
        "project"
    );
}

#[test]
fn discover_all_quotes_control_characters_in_fix_lines() {
    let machine = Machine::new();
    let bad = machine.project("dev/bad\u{1b}[2J\u{7}name");
    machine.codex(&bad, "t-bad", &[("cargo test", "b".repeat(300))]);
    let spaced = machine.project("dev/with space");
    machine.claude(&spaced, "s1", &[("cargo test", "s".repeat(100))]);

    let text_report = machine.stdout("discover --all");
    let fixes: Vec<&str> = (text_report.lines())
        .filter(|line| line.trim_start().starts_with("justless "))
        .collect();
    assert!(
        fixes.iter().all(|fix| !fix.chars().any(char::is_control)),
        "{fixes:?}"
    );
    let bad_fix = format!(
        "justless --root $'{}/dev/bad\\x1b[2J\\x07name' init --hooks --agent codex",
        machine.base.display()
    );
    // Every other path keeps its ordinary quoting.
    let spaced_fix = format!(
        "justless --root '{}' init --hooks --agent claude",
        spaced.display()
    );
    assert_eq!(
        fixes,
        ["  ".to_owned() + &bad_fix, "  ".to_owned() + &spaced_fix]
    );
    let report = machine.json("discover --all --json");
    assert_eq!(report["fixes"], json!([bad_fix, spaced_fix]));
    assert_eq!(project(&report, &bad)["fixes"], json!([bad_fix]));
}

#[test]
fn discover_all_does_not_need_the_current_folder() {
    let machine = Machine::new();
    let alpha = machine.project("dev/alpha");
    machine.claude(&alpha, "a1", &[("cargo test", "t".repeat(100))]);
    // Started in a folder deleted before it ran.
    let mut command = machine.command("/bin/sh");
    let script = "mkdir gone && cd gone && rmdir ../gone && exec \"$0\" discover --all --json";
    command.args(["-c", script, BIN]);
    let output = command.output().unwrap();
    assert!(output.status.success(), "{}", text(&output.stderr));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        report["projects"][0]["root"],
        alpha.to_str().unwrap(),
        "{report:#}"
    );
    assert_eq!(report["totals"]["commands"], 1);
}

/// Bytes the processes `sh` waited for read, from its `/proc/<pid>/io`.
#[cfg(target_os = "linux")]
fn bytes_read(output: &Output) -> u64 {
    let report = text(&output.stdout);
    let line = report.lines().find_map(|line| line.strip_prefix("rchar: "));
    line.unwrap_or_else(|| panic!("no rchar in {report}"))
        .parse()
        .unwrap()
}

#[cfg(target_os = "linux")]
#[test]
fn discover_all_reads_each_cline_history_once() {
    let machine = Machine::new();
    for n in 0..6 {
        let root = machine.project(&format!("dev/p{n}"));
        machine.claude(&root, &format!("s{n}"), &[("ls", "x".repeat(10))]);
    }
    // One long Cline task, in a folder outside every project.
    let mut messages = task_messages("/nowhere/at/all", "cargo test", "ok");
    let filler =
        json!({"role": "user", "content": [{"type": "text", "text": "f".repeat(3 << 20)}]});
    messages.as_array_mut().unwrap().push(filler);
    let history = machine.task("cline", "1999999999000", None, &messages);
    let size = fs::metadata(history).unwrap().len();

    let mut command = machine.command("/bin/sh");
    let script = "\"$0\" discover --all --json >/dev/null && cat /proc/$$/io";
    command.args(["-c", script, BIN]);
    let output = command.output().unwrap();
    assert!(output.status.success(), "{}", text(&output.stderr));
    // Each project's scan reused the task read for the first.
    let read = bytes_read(&output);
    assert!(
        read < 3 * size,
        "read {read} bytes for a {size}-byte history"
    );
}
