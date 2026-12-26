//! Machine-wide setup: hook kill switches and `justless rewrite`, the project
//! registry, and user-level hooks. Every command runs with `HOME`, the state home
//! and the Claude Code and Codex config homes inside the test's own folder.
//! Command hooks pass every command through on Windows, so these run on Unix.
#![cfg(unix)]
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;

use crate::common::{BIN, executable, git, has, lacks, piped, starts, text, tree, words};

struct Lab {
    _temp: TempDir,
    base: PathBuf,
    home: PathBuf,
}

impl Lab {
    fn new() -> Self {
        let temp = TempDir::new().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let home = base.join("home");
        fs::create_dir_all(&home).unwrap();
        Lab {
            _temp: temp,
            base,
            home,
        }
    }

    /// A Cargo project under the lab, with optional `.justless.toml` settings.
    fn project(&self, name: &str, settings: &str) -> PathBuf {
        let root = self.base.join(name);
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("Cargo.toml"), "[package]\nname = \"p\"\n").unwrap();
        if !settings.is_empty() {
            fs::write(root.join(".justless.toml"), settings).unwrap();
        }
        root
    }

    fn output(
        &self,
        cwd: &Path,
        args: &[&str],
        input: Option<&Value>,
        env: &[(&str, &str)],
    ) -> Output {
        let mut command = self.command(cwd, args, env);
        let input = input.map_or(String::new(), Value::to_string);
        piped(&mut command, input.as_bytes())
    }

    /// `justless ARGS` in `cwd` with the lab's home, state and client folders.
    fn command(&self, cwd: &Path, args: &[&str], env: &[(&str, &str)]) -> Command {
        let mut command = Command::new(BIN);
        command.args(args).current_dir(cwd);
        self.isolate(&mut command, env);
        command
    }

    /// `justless ARGS` started in `dir`, which is removed before it runs, as when
    /// an agent deletes the folder its shell is in.
    fn output_in_removed(&self, dir: &Path, args: &[&str], input: Option<&Value>) -> Output {
        fs::create_dir_all(dir).unwrap();
        let mut command = Command::new("sh");
        command
            .args([
                "-c",
                "cd \"$1\" && rmdir \"$1\" && shift && exec \"$@\"",
                "sh",
            ])
            .arg(dir)
            .arg(BIN)
            .args(args)
            .current_dir(&self.base);
        self.isolate(&mut command, &[]);
        let input = input.map_or(String::new(), Value::to_string);
        piped(&mut command, input.as_bytes())
    }

    /// Gives `command` the lab's home, state and client folders, then `env`.
    fn isolate(&self, command: &mut Command, env: &[(&str, &str)]) {
        command
            .env("HOME", &self.home)
            .env("XDG_STATE_HOME", self.home.join(".local/state"))
            .env("XDG_CONFIG_HOME", self.home.join(".config"))
            .env("CLAUDE_CONFIG_DIR", self.home.join(".claude"))
            .env("CODEX_HOME", self.home.join(".codex"))
            .env_remove("OPENCODE_CONFIG_DIR")
            .env_remove("JUSTLESS_TEST_AGY_CONFIG_DIR")
            .env_remove("JUSTLESS_TEST_AGY_HOME")
            .env_remove("JUSTLESS_TEST_CURSOR_CONFIG_DIR")
            .env_remove("JUSTLESS_TEST_GEMINI_CONFIG_DIR")
            .env_remove("JUSTLESS_TEST_WINDSURF_CONFIG_DIR")
            .env_remove("GEMINI_CONFIG_DIR")
            .env_remove("GEMINI_CLI_HOME")
            .env(
                "JUSTLESS_TEST_CLAUDE_MANAGED_DIR",
                self.base.join("managed"),
            )
            .env_remove("CLAUDE_PROJECT_DIR")
            .env_remove("JUSTLESS_DISABLE")
            .envs(env.iter().copied());
    }

    /// The hook's answer to `input`, or `None` when it still runs after ten
    /// seconds, then killed.
    fn answer_within(&self, cwd: &Path, args: &[&str], input: &Value) -> Option<String> {
        let mut command = self.command(cwd, args, &[]);
        let mut child = (command.stdin(Stdio::piped()))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(input.to_string().as_bytes()).unwrap();
        drop(stdin);
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if child.try_wait().unwrap().is_some() {
                let output = child.wait_with_output().unwrap();
                assert!(output.status.success(), "{}", text(&output.stderr));
                return Some(String::from_utf8(output.stdout).unwrap());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        child.kill().ok();
        child.wait().ok();
        None
    }

    fn hook(&self, cwd: &Path, args: &[&str], input: &Value, env: &[(&str, &str)]) -> String {
        let output = self.output(cwd, args, Some(input), env);
        assert!(
            output.status.success(),
            "{args:?}: {}",
            text(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn run(&self, cwd: &Path, args: &[&str]) -> String {
        let output = self.output(cwd, args, None, &[]);
        assert!(
            output.status.success(),
            "{args:?}: {}",
            text(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }
}

fn bash(cwd: &Path, command: &str, mode: Option<&str>) -> Value {
    let mut input = json!({
        "hook_event_name": "PreToolUse", "tool_name": "Bash", "session_id": "",
        "cwd": cwd, "tool_input": {"command": command},
    });
    if let Some(mode) = mode {
        input["permission_mode"] = json!(mode);
    }
    input
}

fn routed(answer: &str) -> Option<String> {
    let answer: Value = serde_json::from_str(answer).unwrap();
    let command = answer["hookSpecificOutput"]["updatedInput"]["command"].as_str();
    command.map(str::to_owned)
}

#[test]
fn kill_switches_leave_commands_alone_and_rewrite_explains_the_hook() {
    let lab = Lab::new();
    let settings = "exclude_commands = [\"cargo bench\", \"^git (log|show)\"]\n";
    let root = lab.project("work", settings);
    let codex = |command: &str| {
        let input = bash(&root, command, None);
        lab.hook(&root, &["hook-codex", "before-command"], &input, &[])
    };
    assert_eq!(
        routed(&codex("cargo test")).as_deref(),
        Some("justless run --hook -- cargo test")
    );
    for command in [
        "cargo bench",
        "RUST_LOG=1 cargo bench --all",
        "git log -3",
        "cargo bench | tail",
    ] {
        assert_eq!(codex(command).trim(), "{}", "{command}");
    }
    // Codex runs a rewritten list without asking, so one excluded command keeps the
    // whole list as written. Claude Code checks the rewrite, so the rest is routed.
    assert_eq!(codex("cargo bench && cargo test").trim(), "{}");
    let input = bash(
        &root,
        "cargo bench && cargo test",
        Some("bypassPermissions"),
    );
    let claude = lab.hook(&root, &["hook-claude", "before-command"], &input, &[]);
    assert_eq!(
        routed(&claude).as_deref(),
        Some("cargo bench && justless run --hook -- cargo test")
    );

    // The post-run hook leaves an excluded command's output alone.
    let long: String = (0..400)
        .map(|line| format!("test case_{line} ... ok\n"))
        .collect();
    let after = |command: &str| {
        let input = json!({
            "hook_event_name": "PostToolUse", "tool_name": "Bash", "session_id": "s", "cwd": root,
            "tool_input": {"command": command},
            "tool_response": {"stdout": long, "stderr": "", "interrupted": false, "isImage": false},
        });
        lab.hook(&root, &["hook-claude", "after-bash"], &input, &[])
    };
    for (prefix, redirect) in [
        ("", " 2>&1"),
        ("cd src && ", ""),
        ("RUST_LOG=1 ", " 2>&1"),
        ("timeout 60 ", ""),
    ] {
        let test = format!("{prefix}cargo test{redirect} | tail -n 400");
        let bench = format!("{prefix}cargo bench{redirect} | tail -n 400");
        assert_ne!(after(&test).trim(), "{}", "{test}");
        assert_eq!(after(&bench).trim(), "{}", "{bench}");
    }

    // `JUSTLESS_DISABLE` answers every hook with its client's no-op.
    let off = [("JUSTLESS_DISABLE", "1")];
    let input = bash(&root, "cargo test", Some("bypassPermissions"));
    let ask =
        |args: &str, input: &Value, env: &[(&str, &str)]| lab.hook(&root, &words(args), input, env);
    assert_eq!(ask("hook-claude before-command", &input, &off).trim(), "{}");
    let compact = json!({"hook_event_name": "PreCompact"});
    assert_eq!(ask("hook-claude before-compact", &compact, &off), "");
    assert_eq!(
        ask("hook-agy before-command", &json!({}), &off).trim(),
        r#"{"decision":"allow"}"#
    );
    assert_eq!(
        ask("hook-cursor before-command", &json!({}), &off).trim(),
        "{}"
    );
    let on = [("JUSTLESS_DISABLE", "0")];
    has(
        &ask("hook-claude before-command", &input, &on),
        "justless run",
    );

    // `rewrite` prints the hook's own rewrite and records nothing.
    fs::create_dir_all(root.join(".justless")).unwrap();
    let rewrite = |args: &[&str]| lab.run(&root, &[&["rewrite"], args].concat());
    let report = rewrite(&["--agent", "codex", "cargo test"]);
    starts(
        &report,
        "Codex hook: rewritten\n  justless run --hook -- cargo test\n",
    );
    let report = rewrite(&["--agent", "codex", "cargo bench && cargo test"]);
    has(
        &report,
        "only when every command in it is supported and none is excluded",
    );
    has(&report, "Excluded: `cargo bench` matches `cargo bench`");
    let report = rewrite(&["--agent", "agy", "cargo test\ncargo bench"]);
    has(
        &report,
        "Antigravity CLI hook: rewritten\n  justless run --hook -- cargo test\ncargo bench\n",
    );
    has(&report, "Excluded: `cargo bench` matches `cargo bench`");
    has(&report, "asks Antigravity CLI to confirm the rewrite");
    let report = rewrite(&["git show HEAD"]);
    has(&report, "matches `^git (log|show)` in exclude_commands");
    let report = rewrite(&["ls", "--agent", "codex"]);
    has(&report, "no command in it is one the hook routes");
    // Claude Code's verdict: no rule allows `cargo test` in default mode.
    let report = rewrite(&["cargo test"]);
    has(&report, "unchanged\nWhy: Claude Code's permission rules");
    has(&report, "Permission: no rule allows it in default mode");
    fs::create_dir_all(root.join(".claude")).unwrap();
    fs::write(
        root.join(".claude/settings.json"),
        r#"{"permissions":{"allow":["Bash(cargo test:*)"]}}"#,
    )
    .unwrap();
    let report = rewrite(&["cargo test", "--mode", "acceptEdits"]);
    has(&report, "rewritten\n  justless run --hook -- cargo test\n");
    has(
        &report,
        "allow rules cover every command in it in acceptEdits mode, so the hook allows the rewrite",
    );
    // Auto mode leaves even an allowed command, since it refuses a call whose input
    // a hook changed.
    let report = rewrite(&["cargo test", "--mode", "auto"]);
    has(
        &report,
        "unchanged\nWhy: The hook leaves every command as written in auto mode",
    );
    has(
        &report,
        "Permission: allow rules cover every command in it in auto mode, but the hook leaves every command as written there, since auto mode refuses a call whose input a hook changed",
    );
    let report = rewrite(&["cargo build", "--mode", "auto"]);
    has(&report, "unchanged\nWhy: The hook leaves every command");
    has(
        &report,
        "Permission: no rule allows it in auto mode, but the hook leaves every command as written there",
    );
    assert!(!root.join(".justless/activity.json").exists());

    // An invalid expression is a settings error, not a silent pass.
    fs::write(root.join(".justless.toml"), "exclude_commands = [\"^(\"]\n").unwrap();
    let output = lab.output(&root, &["run", "--", "true"], None, &[]);
    has(&text(&output.stderr), "invalid exclude_commands regex");
}

#[test]
fn discover_reports_excluded_commands_in_their_own_group() {
    let lab = Lab::new();
    let settings = "exclude_commands = [\"cargo build\", \"^git log\"]\n";
    let root = lab.project("work", settings);
    let commands = [
        "cargo build",
        "git log -3",
        "cargo build | tail",
        "RUST_LOG=1 timeout 60 cargo build 2>&1 | tail",
        "cd src && cargo build | tail",
        "cargo test | tail",
        "cargo build && cargo test",
        "cargo test",
    ];
    // Claude Code transcripts, and a Codex rollout with the same commands.
    let slug: String = root
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let transcripts = lab.home.join(".claude/projects").join(slug);
    let rollouts = lab.home.join(".codex/sessions/2026/11/19");
    fs::create_dir_all(&transcripts).unwrap();
    fs::create_dir_all(&rollouts).unwrap();
    let mut claude = Vec::new();
    let mut codex = vec![json!({"type": "session_meta",
        "timestamp": "2099-01-01T00:00:00.000Z",
        "payload": {"id": "t", "session_id": "t", "cwd": root, "source": "cli"}})];
    for (id, command) in commands.iter().enumerate() {
        let (id, output) = (format!("c{id}"), "x".repeat(1000));
        claude.push(
            json!({"cwd": root, "timestamp": "2999-01-01T00:00:00Z", "message": {"content": [
            {"type": "tool_use", "id": id, "name": "Bash", "input": {"command": command}}]}}),
        );
        claude.push(
            json!({"cwd": root, "timestamp": "2999-01-01T00:00:01Z", "message": {"content": [
            {"type": "tool_result", "tool_use_id": id, "content": output}]}}),
        );
        codex.push(
            json!({"timestamp": "2099-01-01T00:00:00.000Z", "type": "event_msg",
            "payload": {"type": "item_completed", "item": {"type": "CommandExecution", "id": id,
            "command": ["/bin/zsh", "-lc", command], "cwd": format!("file://{}", root.display()),
            "exit_code": 0, "aggregated_output": output, "source": "unified_exec_startup"}}}),
        );
    }
    let lines = |records: Vec<Value>| records.iter().map(|r| format!("{r}\n")).collect::<String>();
    fs::write(transcripts.join("s.jsonl"), lines(claude)).unwrap();
    let rollout = rollouts.join("rollout-2026-11-19T10-00-00-t.jsonl");
    fs::write(rollout, lines(codex)).unwrap();

    let report = lab.run(&root, &words("discover --json --plan"));
    let report: Value = serde_json::from_str(&report).unwrap();
    let labels = |groups: &Value, route: &str| -> Vec<String> {
        let groups = groups.as_array().unwrap();
        let group = groups.iter().find(|group| group["route"] == route);
        let labels = group.map_or(&[][..], |group| group["labels"].as_array().unwrap());
        labels
            .iter()
            .map(|l| format!("{} ×{}", l["label"].as_str().unwrap(), l["commands"]))
            .collect()
    };
    // Claude Code checks a rewrite, so the rest of a list with an excluded command
    // is still routed; Codex keeps such a list as written. Claude Code's post-run
    // hook leaves an excluded pipe alone; Codex has none.
    let (claude, codex) = (&report["groups"], &report["codex"]["groups"]);
    for (groups, route, expected) in [
        (claude, "excluded", &["cargo build ×4", "git log ×1"][..]),
        (
            claude,
            "supported_not_routed",
            &["cargo build ×1", "cargo test ×1"],
        ),
        (claude, "passed_through", &["cargo test ×1"]),
        (codex, "excluded", &["cargo build ×5", "git log ×1"]),
        (codex, "passed_through", &[]),
        (codex, "supported_not_routed", &["cargo test ×2"]),
    ] {
        assert_eq!(labels(groups, route), expected, "{route}");
    }
    let plan = report["plan"].as_array().unwrap();
    assert!(plan.iter().all(|row| row["label"] != "git log"), "{plan:?}");
    let text = lab.run(&root, &["discover"]);
    has(
        &text,
        "Supported, excluded by exclude_commands: 5 command(s)",
    );
    lacks(&text, "xxxx");
}

/// The run ID a `justless run` names on stderr.
fn run_id(lab: &Lab, cwd: &Path, script: &str) -> String {
    let output = lab.output(cwd, &["run", "--", "sh", "-c", script], None, &[]);
    assert!(output.status.success());
    crate::common::run_id(&output)
}

#[test]
fn the_registry_totals_projects_by_repository_and_finds_their_runs() {
    let lab = Lab::new();
    let main = lab.project("main", "");
    git(&main, &["init", "-q"]);
    git(&main, &["add", "Cargo.toml"]);
    git(&main, &["commit", "-qm", "start"]);
    git(&main, &["worktree", "add", "-q", "../tree"]);
    let tree = lab.base.join("tree");
    let scratch = lab.project("tmp/scratch", "");
    let main_src: String = (0..30)
        .map(|i| format!("pub fn main_fn_{i}() -> usize {{ {i} }}\n"))
        .collect();
    fs::create_dir_all(main.join("src")).unwrap();
    fs::write(main.join("src/lib.rs"), &main_src).unwrap();
    let scratch_src: String = (0..30)
        .map(|i| format!("pub fn scratch_fn_{i}() -> usize {{ {i} }}\n"))
        .collect();
    fs::create_dir_all(scratch.join("src")).unwrap();
    fs::write(scratch.join("src/lib.rs"), &scratch_src).unwrap();
    lab.run(&main, &["read", "src/lib.rs", "--outline"]);
    lab.run(&main, &["expand", "src/lib.rs", "main_fn_0"]);
    lab.run(&scratch, &["read", "src/lib.rs", "--outline"]);
    run_id(&lab, &main, "seq 1 3000");
    run_id(&lab, &tree, "seq 1 3000");
    let elsewhere = run_id(&lab, &scratch, "seq 1 3000; echo needle");

    let file = lab.home.join(".local/state/justless/projects.json");
    let text = fs::read_to_string(&file).unwrap();
    lacks(&text, "seq");
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    let registry: Value = serde_json::from_str(&text).unwrap();
    let projects = registry["projects"].as_array().unwrap();
    assert_eq!(projects.len(), 3, "{text}");
    let repository = |root: &Path| {
        let entry = projects.iter().find(|entry| entry["root"] == json!(root));
        entry.unwrap()["repository"].clone()
    };
    assert_eq!(repository(&main), json!(main.join(".git")));
    assert_eq!(repository(&tree), repository(&main));
    assert_eq!(repository(&scratch), Value::Null);

    let temp = lab.base.join("tmp");
    let temp = [("JUSTLESS_TEST_TEMP_DIRS", temp.to_str().unwrap())];
    let stats = |line: &str| -> Value {
        let output = lab.output(&main, &words(line), None, &temp);
        assert!(output.status.success());
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let all = stats("stats --all --json");
    let counts = |all: &Value| (all["projects"].clone(), all["runs"].clone());
    assert_eq!(counts(&all), (json!(2), json!(2)), "{all}");
    assert_eq!(all["temporary_projects_left_out"], 1);
    assert_eq!(all["repositories"][0]["repository"], json!(main));
    assert_eq!(all["repositories"][0]["roots"].as_array().unwrap().len(), 2);
    assert_eq!(all["source_outlines"]["views"], 1, "{all}");
    assert_eq!(
        all["source_outlines"]["whole_bytes"],
        main_src.len() as u64,
        "{all}"
    );
    assert!(
        all["source_outlines"]["expanded_bytes"].as_u64().unwrap() > 0,
        "{all}"
    );
    let all = stats("stats --all --include-temp --json");
    assert_eq!(counts(&all), (json!(3), json!(3)), "{all}");
    assert_eq!(all["repositories"].as_array().unwrap().len(), 2);
    assert_eq!(all["source_outlines"]["views"], 2, "{all}");
    assert_eq!(
        all["source_outlines"]["whole_bytes"],
        (main_src.len() + scratch_src.len()) as u64,
        "{all}"
    );
    let output = lab.output(&main, &["stats", "--all"], None, &temp);
    let text = String::from_utf8_lossy(&output.stdout);
    has(&text, "main (2 checkouts)  2 run(s)");
    starts(&text, "In the last 7 day(s), kept ");
    has(&text, "Source outlines: 1 view(s) printed ");
    has(&text, "Left out 1 project(s) in temporary folders");
    // `--days` counts the runs that finished in the window.
    let old = run_id(&lab, &main, "seq 1 3000");
    let record = main.join(".justless/runs").join(&old).join("record.json");
    let mut run: Value = serde_json::from_str(&fs::read_to_string(&record).unwrap()).unwrap();
    run["completed_ms"] = json!(1_000);
    fs::write(&record, run.to_string()).unwrap();
    let all = stats("stats --all --days 30 --json");
    assert_eq!(
        (&all["days"], &all["runs"]),
        (&json!(30), &json!(2)),
        "{all}"
    );

    // A run made in another project is found through the registry.
    let replay = lab.run(&main, &["log", &elsewhere, "--from", "2", "--to", "3"]);
    assert_eq!(replay, "2\n3\n");
    has(&lab.run(&main, &["search", &elsewhere, "needle"]), "needle");
    let context = lab.run(&tree, &["context", "--run", &elsewhere]);
    starts(&context, &format!("Run {elsewhere}"));
    let unknown = lab.output(&main, &["log", "run-unknown1"], None, &[]);
    has(
        &String::from_utf8_lossy(&unknown.stderr),
        "unknown run ID: run-unknown1",
    );

    // Doctor fails here, in a project with no setup, and still lists the registry.
    let doctor = lab.output(&main, &["doctor"], None, &[]).stdout;
    has(
        &String::from_utf8_lossy(&doctor),
        "Project registry: 3 projects at ",
    );

    // `--purge` drops the project, and the registry is rebuilt as projects are used.
    lab.run(&scratch, &words("init --remove --purge"));
    lacks(&fs::read_to_string(&file).unwrap(), "scratch");
    fs::remove_file(&file).unwrap();
    run_id(&lab, &main, "true");
    has(&fs::read_to_string(&file).unwrap(), "main");
}

#[test]
fn global_hooks_serve_each_project_once_and_remove_cleanly() {
    let lab = Lab::new();
    let claude = lab.home.join(".claude/settings.json");
    let codex = lab.home.join(".codex/hooks.json");
    fs::create_dir_all(claude.parent().unwrap()).unwrap();
    let original = "{\n  \"model\": \"opus\",\n  \"env\": {\"A\": \"1\"}\n}\n";
    fs::write(&claude, original).unwrap();
    let plain = lab.project("plain", "");
    let opted = lab.project("opted", "global_hooks = false\n");
    let own = lab.project("own", "");
    lab.run(&own, &words("init --hooks --agent claude"));

    // Without --agent, setup takes the clients whose config directory exists.
    let setup = lab.run(&lab.base, &["init", "--global"]);
    assert!(setup.contains("Updated ") && !codex.exists(), "{setup}");
    let settings: Value = serde_json::from_str(&fs::read_to_string(&claude).unwrap()).unwrap();
    assert_eq!(settings["model"], "opus");
    let command = &settings["hooks"]["PreToolUse"][0]["hooks"][0]["command"];
    assert_eq!(command, "justless hook-claude before-command --global");
    let again = lab.run(&lab.base, &["init", "--global"]);
    has(&again, "already has the global");
    lab.run(&lab.base, &words("init --global --agent codex"));
    assert!(codex.is_file());
    let refused = words("init --global --agent copilot");
    assert!(!lab.output(&lab.base, &refused, None, &[]).status.success());

    // Each call finds its project from `cwd`, wherever the hook runs.
    let ask = |agent: &str, mode: &str, input: &Value, env: &[(&str, &str)]| {
        lab.hook(&lab.base, &[agent, mode, "--global"], input, env)
    };
    let before = |agent: &str, cwd: &Path| {
        let input = bash(cwd, "cargo test", Some("bypassPermissions"));
        routed(&ask(agent, "before-command", &input, &[]))
    };
    let wrapped = Some("justless run --hook -- cargo test".to_owned());
    assert_eq!(before("hook-claude", &plain), wrapped);
    assert_eq!(before("hook-codex", &plain.join("src")), wrapped);
    assert_eq!(before("hook-claude", &opted), None);
    // The project's own Claude Code hooks take precedence; it has none for Codex.
    assert_eq!(before("hook-claude", &own), None);
    assert_eq!(before("hook-codex", &own), wrapped);
    assert_eq!(before("hook-claude", &lab.home), None);
    fs::create_dir_all(lab.base.join("loose")).unwrap();
    assert_eq!(before("hook-claude", &lab.base.join("loose")), None);
    // Claude Code loads project hooks from the directory it started in.
    let input = bash(&plain, "cargo test", Some("bypassPermissions"));
    let started = [("CLAUDE_PROJECT_DIR", own.to_str().unwrap())];
    let answer = ask("hook-claude", "before-command", &input, &started);
    assert_eq!(answer.trim(), "{}");
    let off = [("JUSTLESS_DISABLE", "1")];
    let answer = ask("hook-claude", "before-command", &input, &off);
    assert_eq!(answer.trim(), "{}");
    let compact = json!({"hook_event_name": "PreCompact", "cwd": lab.home});
    assert_eq!(ask("hook-claude", "before-compact", &compact, &[]), "");

    let doctor = |cwd: &Path| {
        let stdout = lab.output(cwd, &["doctor"], None, &[]).stdout;
        String::from_utf8(stdout).unwrap()
    };
    let report = doctor(&plain);
    has(&report, "Global hooks for Claude Code: 8 handlers in ");
    has(&report, "The global Codex hooks serve this project");
    has(&doctor(&own), "own Claude Code hooks take precedence");
    has(&doctor(&opted), "sets global_hooks = false");
    // The global hooks count as each client's hooks where they serve the project.
    // They write no instructions, and plain `init` adds those without hooks.
    has(&report, "✓ Hooks: the global Claude Code hooks in ");
    has(&report, "✗ Instructions: CLAUDE.md does not exist");
    has(&report, "\n  justless init --agent claude --agent codex\n");
    lacks(&report, "not set up in this project");
    lacks(&report, "Hooks: none");
    has(&doctor(&opted), "not set up in this project");
    // A folder outside any project gets the outside report, as the hooks skip it.
    let loose = doctor(&lab.base.join("loose"));
    has(&loose, "has no Justless setup");
    lacks(&loose, "serve this project");
    lab.run(&plain, &words("init --agent claude --agent codex"));
    let report = doctor(&plain);
    has(
        &report,
        "Instructions: CLAUDE.md has the current Justless block",
    );
    has(&report, "✓ Hooks: the global Codex hooks in ");
    lacks(&report, "Instructions: AGENTS.md has no");
    assert!(!plain.join(".claude").exists());
    let json = lab.output(&plain, &["doctor", "--json"], None, &[]).stdout;
    let json: Value = serde_json::from_slice(&json).unwrap();
    let agents = json["agents"].as_array().unwrap();
    assert_eq!(agents[0]["hooks"], true, "{json}");
    assert_eq!(agents[0]["global_hook_file"], json!(claude));

    // A file nobody edited since is restored byte for byte, and the directory
    // setup created for Codex goes with its file.
    let dry = lab.run(&lab.base, &words("init --remove --global --dry-run"));
    has(&dry, "settings.json: remove 8 hooks");
    assert!(codex.is_file());
    lab.run(&lab.base, &words("init --remove --global"));
    assert_eq!(fs::read_to_string(&claude).unwrap(), original);
    assert!(!codex.parent().unwrap().exists());

    // In an edited file only the handlers with --global go. Another Justless
    // handler there runs in every project too, which doctor reports.
    lab.run(&lab.base, &words("init --global --agent claude"));
    let mut settings: Value = serde_json::from_str(&fs::read_to_string(&claude).unwrap()).unwrap();
    let mine = json!({"matcher": "^Bash$", "hooks": [
        {"type": "command", "command": "justless hook-claude before-command"},
        {"type": "command", "command": "my-audit"},
    ]});
    let hooks = settings["hooks"]["PreToolUse"].as_array_mut().unwrap();
    hooks.push(mine);
    fs::write(&claude, serde_json::to_string_pretty(&settings).unwrap()).unwrap();
    has(
        &doctor(&plain),
        "runs 1 Justless hook without --global as well as the global ones",
    );
    lab.run(&lab.base, &words("init --remove --global"));
    let left: Value = serde_json::from_str(&fs::read_to_string(&claude).unwrap()).unwrap();
    assert_eq!(left["model"], "opus");
    let hooks = left["hooks"].as_object().unwrap();
    assert_eq!(hooks.keys().collect::<Vec<_>>(), ["PreToolUse"], "{left}");
    assert_eq!(hooks["PreToolUse"].as_array().unwrap().len(), 1, "{left}");
    lacks(&left.to_string(), "--global");
}

#[test]
fn global_hooks_follow_linked_project_settings_and_never_block_on_a_fifo() {
    let lab = Lab::new();
    let source = lab.project("source", "");
    lab.run(&source, &words("init --hooks --agent claude"));
    lab.run(
        &lab.base,
        &words("init --global --agent claude --agent codex"),
    );
    // A settings file that links to one with Justless's hooks holds the project's
    // own hooks, which take precedence over the global ones.
    let linked = lab.project("linked", "");
    fs::create_dir_all(linked.join(".claude")).unwrap();
    let settings = source.join(".claude/settings.json");
    std::os::unix::fs::symlink(&settings, linked.join(".claude/settings.json")).unwrap();
    // A hook file that is a named pipe holds no hooks, and reading it never blocks.
    let piped = lab.project("piped", "");
    for file in [".claude/settings.json", ".codex/hooks.json"] {
        let path = piped.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        assert!(
            Command::new("mkfifo")
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
    }
    let before = |agent: &str, cwd: &Path| {
        let input = bash(cwd, "cargo test", None);
        let args = [agent, "before-command", "--global"];
        let answer = lab.answer_within(&lab.base, &args, &input);
        routed(&answer.unwrap_or_else(|| panic!("{agent} blocked in {}", cwd.display())))
    };
    let wrapped = Some("justless run --hook -- cargo test".to_owned());
    assert_eq!(before("hook-claude", &linked), None);
    assert_eq!(before("hook-codex", &linked), wrapped);
    assert_eq!(before("hook-claude", &piped), wrapped);
    assert_eq!(before("hook-codex", &piped), wrapped);
}

#[test]
fn claude_permission_checks_never_block_on_a_settings_pipe_and_never_approve() {
    let lab = Lab::new();
    lab.run(&lab.base, &words("init --global --agent claude"));
    // The user's own rules allow the command, so only a project file that might
    // deny it keeps the hook from approving it.
    let user = lab.home.join(".claude/settings.json");
    let mut settings: Value = serde_json::from_str(&fs::read_to_string(&user).unwrap()).unwrap();
    settings["permissions"] = json!({"allow": ["Bash(cargo test:*)"]});
    fs::write(&user, settings.to_string()).unwrap();
    let args = ["hook-claude", "before-command", "--global"];
    let decision = |answer: &str| {
        let answer: Value = serde_json::from_str(answer).unwrap();
        answer["hookSpecificOutput"]["permissionDecision"].clone()
    };
    let plain = lab.project("plain", "");
    let answer = lab.hook(
        &lab.base,
        &args,
        &bash(&plain, "cargo test", Some("default")),
        &[],
    );
    assert_eq!(decision(&answer), "allow", "{answer}");
    // In auto mode the user-level hook leaves even an allowed command as written,
    // since auto mode refuses a call whose input a hook changed.
    let input = bash(&plain, "cargo test", Some("auto"));
    let answer = lab.hook(&lab.base, &args, &input, &[]);
    assert_eq!(routed(&answer), None, "{answer}");
    lacks(&answer, "allow");
    // A project settings file that is a named pipe cannot be read, so it might
    // deny anything: the command stays as written in every mode, at once.
    let piped = lab.project("piped", "");
    let path = piped.join(".claude/settings.json");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    assert!(
        Command::new("mkfifo")
            .arg(&path)
            .status()
            .unwrap()
            .success()
    );
    for mode in ["default", "bypassPermissions", "auto"] {
        let input = bash(&piped, "cargo test", Some(mode));
        let answer = lab
            .answer_within(&lab.base, &args, &input)
            .unwrap_or_else(|| panic!("hook-claude blocked on a settings pipe in {mode} mode"));
        assert_eq!(routed(&answer), None, "{mode}: {answer}");
        lacks(&answer, "allow");
    }
}

#[test]
fn global_agy_hooks_serve_each_project_once_and_remove_cleanly() {
    let lab = Lab::new();
    let agy = lab.home.join(".gemini/config/hooks.json");
    fs::create_dir_all(agy.parent().unwrap()).unwrap();
    let original = "{\n  \"other\": {\"enabled\": false}\n}\n";
    fs::write(&agy, original).unwrap();
    let plain = lab.project("plain", "");
    let opted = lab.project("opted", "global_hooks = false\n");
    let own = lab.project("own", "");
    lab.run(&own, &words("init --hooks --agent agy"));

    let setup = lab.run(&lab.base, &words("init --global --agent agy"));
    has(&setup, "Updated ");
    let hooks: Value = serde_json::from_str(&fs::read_to_string(&agy).unwrap()).unwrap();
    assert_eq!(hooks["other"]["enabled"], false);
    assert_eq!(
        hooks["justless"]["PreToolUse"][0]["hooks"][0]["command"],
        "justless hook-agy before-command --global"
    );
    assert_eq!(
        hooks["justless"]["PreToolUse"][1]["matcher"],
        "^(read_file|view_file)$"
    );
    assert_eq!(
        hooks["justless"]["PreToolUse"][1]["hooks"][0]["command"],
        "justless hook-agy before-read --global"
    );
    assert_eq!(
        hooks["justless"]["PreToolUse"][2]["matcher"],
        "^(edit_file|write_file|write_to_file|replace_file_content|multi_replace_file_content)$"
    );
    assert_eq!(
        hooks["justless"]["PreToolUse"][2]["hooks"][0]["command"],
        "justless hook-agy before-edit --global"
    );
    assert_eq!(
        hooks["justless"]["PostToolUse"][0]["matcher"],
        "^(read_file|view_file)$"
    );
    assert_eq!(
        hooks["justless"]["PostToolUse"][0]["hooks"][0]["command"],
        "justless hook-agy after-read --global"
    );
    assert_eq!(
        hooks["justless"]["PostToolUse"][1]["matcher"],
        "^(edit_file|write_file|write_to_file|replace_file_content|multi_replace_file_content)$"
    );
    assert_eq!(
        hooks["justless"]["PostToolUse"][1]["hooks"][0]["command"],
        "justless hook-agy after-edit --global"
    );
    assert_eq!(
        hooks["justless"]["PostInvocation"][0]["command"],
        "justless hook-agy post-invocation --global"
    );
    assert_eq!(
        hooks["justless"]["SessionStart"][0]["command"],
        "justless hook-agy session-start --global"
    );
    has(
        &lab.run(&lab.base, &words("init --global --agent agy")),
        "already has the global Antigravity CLI hooks",
    );

    let ask = |mode: &str, input: &Value| {
        let out = lab.hook(&lab.base, &["hook-agy", mode, "--global"], input, &[]);
        serde_json::from_str::<Value>(&out).unwrap()
    };
    let before = |root: &Path, cwd: &Path| {
        let input = json!({
            "cwd": cwd,
            "workspacePaths": [root],
            "toolCall": {"name": "run_command", "args": {"CommandLine": "cargo test"}},
        });
        ask("before-command", &input)
    };
    let rewritten = json!({"decision": "allow", "overwrite": {"CommandLine": "justless run --hook -- cargo test"}});
    let allow = json!({"decision": "allow"});
    assert_eq!(before(&plain, &plain), rewritten);
    assert_eq!(before(&plain, &plain.join("src")), rewritten);
    assert_eq!(before(&opted, &opted), allow);
    assert_eq!(before(&own, &own), allow);
    assert_eq!(before(&lab.home, &lab.home), allow);
    let loose = lab.base.join("loose");
    fs::create_dir_all(&loose).unwrap();
    assert_eq!(before(&loose, &loose), allow);
    assert_eq!(before(agy.parent().unwrap(), agy.parent().unwrap()), allow);

    // SessionStart indexes a served project and skips opted-out and local-hook projects.
    let start = |root: &Path| {
        ask(
            "session-start",
            &json!({"cwd": root, "workspacePaths": [root]}),
        )
    };
    assert_eq!(start(&opted), json!({}));
    assert!(!opted.join(".justless").exists());
    assert_eq!(start(&plain), json!({}));
    assert!(plain.join(".justless/index.json").is_file());
    run_id(&lab, &plain, "true");
    assert_eq!(
        start(&plain)["injectSteps"][0]["systemMessage"]["systemMessage"],
        "`justless resume` lists earlier runs and reads."
    );

    // PostToolUse `after-read --global` records reads in served projects and skips opted-out/local-hook ones.
    for root in [&plain, &opted, &own] {
        fs::write(root.join("src/lib.rs"), "pub fn answer() -> u32 { 42 }\n").unwrap();
    }
    let after_read = |root: &Path| {
        ask(
            "after-read",
            &json!({
                "cwd": root,
                "workspacePaths": [root],
                "toolCall": {
                    "name": "read_file",
                    "args": {"Path": root.join("src/lib.rs"), "StartLine": 1, "EndLine": 1}
                }
            }),
        )
    };
    assert_eq!(after_read(&plain), json!({}));
    assert_eq!(after_read(&opted), json!({}));
    assert_eq!(after_read(&own), json!({}));
    has(&lab.run(&plain, &["resume"]), "Read src/lib.rs:1-1");
    assert!(!opted.join(".justless").exists());
    lacks(&lab.run(&own, &["resume"]), "Read src/lib.rs:1-1");

    let doctor =
        |cwd: &Path| String::from_utf8(lab.output(cwd, &["doctor"], None, &[]).stdout).unwrap();
    let report = doctor(&plain);
    has(&report, "Global hooks for Antigravity CLI: 7 handlers in ");
    has(
        &report,
        "The global Antigravity CLI hooks serve this project",
    );
    has(&report, "✓ Hooks: the global Antigravity CLI hooks in ");
    has(&doctor(&own), "own Antigravity CLI hooks take precedence");
    has(&doctor(&opted), "sets global_hooks = false");

    // Global `before-edit` -> `after-edit` -> `post-invocation` bridge serves `plain`
    // and skips opted-out and local-hook projects.
    let target = plain.join("src/lib.rs");
    let edit_event = |root: &Path, file: &Path| {
        json!({
            "conversationId": "conv-global-1",
            "cwd": root,
            "workspacePaths": [root],
            "toolCall": {
                "id": "call-global-1",
                "name": "edit_file",
                "args": {"Path": file}
            }
        })
    };
    assert_eq!(
        ask("before-edit", &edit_event(&plain, &target)),
        json!({"decision": "allow"})
    );
    fs::write(&target, "pub fn answer( -> u32 {\n").unwrap();
    assert_eq!(ask("after-edit", &edit_event(&plain, &target)), json!({}));
    let post = ask(
        "post-invocation",
        &json!({"conversationId": "conv-global-1", "cwd": &plain, "workspacePaths": [&plain]}),
    );
    let injected = post["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .unwrap_or("");
    has(injected, "Justless parse check: after this edit_file");
    assert_eq!(
        ask(
            "post-invocation",
            &json!({"conversationId": "conv-global-1", "cwd": &plain, "workspacePaths": [&plain]})
        ),
        json!({})
    );
    assert_eq!(
        ask(
            "before-edit",
            &edit_event(&opted, &opted.join("src/lib.rs"))
        ),
        json!({"decision": "allow"})
    );
    assert!(!opted.join(".justless").exists());

    // Unedited file restores byte for byte.
    lab.run(&lab.base, &words("init --remove --global --agent agy"));
    assert_eq!(fs::read_to_string(&agy).unwrap(), original);

    // Edited file removes only the --global handlers, keeping plain and custom ones.
    lab.run(&lab.base, &words("init --global --agent agy"));
    let mut edited: Value = serde_json::from_str(&fs::read_to_string(&agy).unwrap()).unwrap();
    edited["justless"]["PreToolUse"]
        .as_array_mut()
        .unwrap()
        .push(json!({"matcher": "^run_command$", "hooks": [
            {"type": "command", "command": "justless hook-agy before-command"},
            {"type": "command", "command": "my-guard"},
        ]}));
    fs::write(&agy, serde_json::to_string_pretty(&edited).unwrap()).unwrap();
    has(
        &doctor(&plain),
        "runs 1 Justless hook without --global as well as the global ones",
    );
    lab.run(&lab.base, &words("init --remove --global --agent agy"));
    let left: Value = serde_json::from_str(&fs::read_to_string(&agy).unwrap()).unwrap();
    assert_eq!(left["other"]["enabled"], false);
    assert_eq!(
        left["justless"]["PreToolUse"].as_array().unwrap().len(),
        1,
        "{left}"
    );
    lacks(&left.to_string(), "--global");
}

#[test]
fn global_agy_hooks_parent_workspace_keeps_state_in_nested_project() {
    let lab = Lab::new();
    let repo = lab.home.join("personal/repo");
    fs::create_dir_all(repo.join(".git")).unwrap();
    fs::create_dir_all(repo.join("src")).unwrap();
    let big: String = (0..700)
        .map(|i| format!("pub fn f{i}() -> usize {{ {i} }}\n"))
        .collect();
    let file = repo.join("src/lib.rs");
    fs::write(&file, &big).unwrap();

    let ask = |mode: &str, input: &Value| {
        let out = lab.hook(&lab.base, &["hook-agy", mode, "--global"], input, &[]);
        serde_json::from_str::<Value>(&out).unwrap()
    };

    // Session opened in $HOME, command run inside $HOME/personal/repo:
    // must route against the repo (not `--root $HOME`) and never create `$HOME/.justless`.
    let cmd_out = ask(
        "before-command",
        &json!({
            "conversationId": "conv-home",
            "cwd": repo,
            "workspacePaths": [lab.home],
            "toolCall": {"id": "c1", "name": "run_command", "args": {"CommandLine": "cargo test"}}
        }),
    );
    assert_eq!(cmd_out["decision"], "allow");
    let rewritten = cmd_out["overwrite"]["CommandLine"].as_str().unwrap();
    has(rewritten, "justless run --hook");
    lacks(rewritten, "--root");
    assert!(!lab.home.join(".justless").exists());

    // Session opened in $HOME, reading a large file inside $HOME/personal/repo:
    // outlines using the repo workspace and keeps `agy-reads` inside the repo.
    let read_out = ask(
        "before-read",
        &json!({
            "conversationId": "conv-home",
            "cwd": lab.home,
            "workspacePaths": [lab.home],
            "stepIdx": 1,
            "toolCall": {"id": "r1", "name": "read_file", "args": {"Path": file}}
        }),
    );
    assert_eq!(read_out["decision"], "deny");
    has(
        read_out["reason"].as_str().unwrap(),
        "Justless outline of src/lib.rs",
    );
    assert!(!lab.home.join(".justless").exists());
    assert!(repo.join(".justless/agy-reads").is_dir());

    // Editing a file inside $HOME/personal/repo keeps `agy-edits` inside the repo.
    assert_eq!(
        ask(
            "before-edit",
            &json!({
                "conversationId": "conv-home",
                "cwd": lab.home,
                "workspacePaths": [lab.home],
                "toolCall": {"id": "e1", "name": "edit_file", "args": {"Path": file}}
            }),
        ),
        json!({"decision": "allow"})
    );
    assert!(!lab.home.join(".justless").exists());
    assert!(repo.join(".justless/agy-edits").is_dir());

    // Session opened in an unmarked parent folder (`$HOME/personal`) also keeps state inside `repo`.
    let parent = lab.home.join("personal");
    let _ = ask(
        "before-edit",
        &json!({
            "conversationId": "conv-parent",
            "cwd": parent,
            "workspacePaths": [parent],
            "toolCall": {"id": "e2", "name": "edit_file", "args": {"Path": file}}
        }),
    );
    assert!(!parent.join(".justless").exists());
    assert!(!lab.home.join(".justless").exists());
}

#[test]
fn global_agy_hooks_home_markers_do_not_shadow_unmarked_parent_workspace() {
    let lab = Lab::new();
    let parent = lab.home.join("personal");
    let repo = parent.join("repo");
    fs::create_dir_all(repo.join(".git")).unwrap();
    fs::create_dir_all(repo.join("src")).unwrap();
    let big: String = (0..700)
        .map(|i| format!("pub fn f{i}() -> usize {{ {i} }}\n"))
        .collect();
    let file = repo.join("src/lib.rs");

    let ask = |mode: &str, input: &Value| {
        let out = lab.hook(&lab.base, &["hook-agy", mode, "--global"], input, &[]);
        serde_json::from_str::<Value>(&out).unwrap()
    };

    // Even when `$HOME` itself has `package.json`, `.justless.toml`, or `.git`,
    // an unmarked parent workspace (`$HOME/personal`) resolves down to the nested
    // marked repository instead of treating `$HOME/personal` as its own project.
    for (idx, marker) in ["package.json", ".justless.toml", ".git"]
        .iter()
        .enumerate()
    {
        let marker_path = lab.home.join(marker);
        if *marker == ".git" {
            fs::create_dir_all(&marker_path).unwrap();
        } else {
            fs::write(&marker_path, "{}\n").unwrap();
        }
        fs::write(&file, &big).unwrap();

        let conv = format!("conv-shadow-{idx}");
        let call = format!("call-shadow-{idx}");

        let cmd_out = ask(
            "before-command",
            &json!({
                "conversationId": conv,
                "cwd": repo,
                "workspacePaths": [parent],
                "toolCall": {"id": format!("c-{idx}"), "name": "run_command", "args": {"CommandLine": "cargo test"}}
            }),
        );
        assert_eq!(cmd_out["decision"], "allow", "marker={marker}");
        let rewritten = cmd_out["overwrite"]["CommandLine"].as_str().unwrap();
        has(rewritten, "justless run --hook");
        has(rewritten, "-- cargo test");
        lacks(rewritten, "--root");

        let read_out = ask(
            "before-read",
            &json!({
                "conversationId": conv,
                "cwd": parent,
                "workspacePaths": [parent],
                "stepIdx": (idx as u64) * 20 + 1,
                "toolCall": {"id": format!("r-{idx}"), "name": "read_file", "args": {"Path": file}}
            }),
        );
        assert_eq!(read_out["decision"], "deny", "marker={marker}: {read_out}");
        has(
            read_out["reason"].as_str().unwrap(),
            "Justless outline of src/lib.rs",
        );

        let edit_payload = json!({
            "conversationId": conv,
            "cwd": parent,
            "workspacePaths": [parent],
            "toolCall": {"id": call, "name": "edit_file", "args": {"Path": file}}
        });
        assert_eq!(
            ask("before-edit", &edit_payload),
            json!({"decision": "allow"})
        );
        fs::write(&file, "pub fn broken( -> usize {\n").unwrap();
        assert_eq!(ask("after-edit", &edit_payload), json!({}));

        let post = ask(
            "post-invocation",
            &json!({
                "conversationId": conv,
                "cwd": parent,
                "workspacePaths": [parent]
            }),
        );
        let msg = post["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .unwrap_or_else(|| panic!("marker={marker}: expected parse-check note, got {post}"));
        has(msg, "Justless parse check: after this edit_file");
        has(msg, "src/lib.rs");
        assert_eq!(
            ask(
                "post-invocation",
                &json!({"conversationId": conv, "cwd": parent, "workspacePaths": [parent]})
            ),
            json!({})
        );

        assert!(
            !parent.join(".justless").exists(),
            "marker={marker}: unmarked parent must never get .justless"
        );
        assert!(
            !lab.home.join(".justless").exists(),
            "marker={marker}: $HOME must never get .justless"
        );

        if *marker == ".git" {
            fs::remove_dir_all(&marker_path).unwrap();
        } else {
            fs::remove_file(&marker_path).unwrap();
        }
    }

    // Marked non-outside workspaces must stay anchored at `ws_root` and not
    // shift state down into a nested repository or package.
    let monorepo = lab.home.join("work/monorepo");
    let subgit = monorepo.join("packages/subgit");
    fs::create_dir_all(monorepo.join(".git")).unwrap();
    fs::create_dir_all(subgit.join(".git")).unwrap();
    fs::create_dir_all(subgit.join("src")).unwrap();
    let sub_file = subgit.join("src/lib.rs");
    fs::write(&sub_file, "pub fn ok() -> usize { 1 }\n").unwrap();

    let cmd_out = ask(
        "before-command",
        &json!({
            "conversationId": "conv-mono",
            "cwd": subgit,
            "workspacePaths": [monorepo],
            "toolCall": {"id": "mc1", "name": "run_command", "args": {"CommandLine": "cargo test"}}
        }),
    );
    assert_eq!(cmd_out["decision"], "allow");
    let rewritten = cmd_out["overwrite"]["CommandLine"].as_str().unwrap();
    has(rewritten, "--root");
    has(rewritten, &monorepo.display().to_string());

    assert_eq!(
        ask(
            "before-edit",
            &json!({
                "conversationId": "conv-mono",
                "cwd": monorepo,
                "workspacePaths": [monorepo],
                "toolCall": {"id": "me1", "name": "edit_file", "args": {"Path": sub_file}}
            }),
        ),
        json!({"decision": "allow"})
    );
    assert!(monorepo.join(".justless/agy-edits").is_dir());
    assert!(!subgit.join(".justless").exists());
}

#[test]
fn agy_multi_root_session_resolves_nested_repo_without_cwd() {
    let lab = Lab::new();
    // Put a marker in `$HOME` to also exercise shadow resistance.
    fs::write(lab.home.join("package.json"), "{}\n").unwrap();

    let parent = lab.home.join("personal");
    let repo = parent.join("repo");
    let other = lab.home.join("other");
    fs::create_dir_all(repo.join(".git")).unwrap();
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::create_dir_all(&other).unwrap();
    let file = repo.join("src/lib.rs");
    fs::write(&file, "pub fn ok() -> usize { 1 }\n").unwrap();
    run_id(&lab, &repo, "true");

    let hook = |cwd: &Path, mode: &str, input: &Value| {
        let out = lab.hook(cwd, &["hook-agy", mode], input, &[]);
        serde_json::from_str::<Value>(&out).unwrap()
    };

    // Multi-root parent workspaces with `cwd` absent resolve `current.root` (`repo`)
    // via deepest prefix match and `agy_project_root`.
    let start = hook(
        &repo,
        "session-start",
        &json!({"workspacePaths": [parent, other]}),
    );
    has(
        start["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .unwrap_or(""),
        "resume` lists earlier runs and reads.",
    );
    assert!(!parent.join(".justless").exists());
    assert!(!other.join(".justless").exists());
    assert!(!lab.home.join(".justless").exists());

    // Exact root match also works alongside its parent root.
    let exact = hook(
        &repo,
        "session-start",
        &json!({"workspacePaths": [parent, repo, other]}),
    );
    has(
        exact["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .unwrap_or(""),
        "resume` lists earlier runs and reads.",
    );

    // Multi-root containing `$HOME` resolves `repo` when invoked inside `repo`,
    // and never returns `$HOME` or creates `$HOME/.justless` when invoked in `$HOME`.
    let from_repo = hook(
        &repo,
        "session-start",
        &json!({"workspacePaths": [lab.home, other]}),
    );
    has(
        from_repo["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .unwrap_or(""),
        "resume` lists earlier runs and reads.",
    );
    assert_eq!(
        hook(
            &lab.home,
            "session-start",
            &json!({"workspacePaths": [lab.home, other]}),
        ),
        json!({})
    );
    assert_eq!(
        hook(
            &other,
            "session-start",
            &json!({"workspacePaths": [lab.home, other]}),
        ),
        json!({})
    );
    assert!(!lab.home.join(".justless").exists());
    assert!(!other.join(".justless").exists());

    // Multi-root `post-invocation` without `cwd` invoked from `repo` delivers the note.
    let edit = json!({
        "conversationId": "conv-multi-session",
        "workspacePaths": [parent, other],
        "toolCall": {"id": "e1", "name": "edit_file", "args": {"Path": file}}
    });
    assert_eq!(
        hook(&repo, "before-edit", &edit),
        json!({"decision": "allow"})
    );
    fs::write(&file, "pub fn broken( -> usize {\n").unwrap();
    assert_eq!(hook(&repo, "after-edit", &edit), json!({}));
    let post = hook(
        &repo,
        "post-invocation",
        &json!({"conversationId": "conv-multi-session", "workspacePaths": [parent, other]}),
    );
    has(
        post["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .unwrap_or(""),
        "Justless parse check: after this edit_file",
    );
    assert!(!parent.join(".justless").exists());
    assert!(!lab.home.join(".justless").exists());

    // Marked non-outside multi-root stays anchored at `monorepo` even when invoked
    // from a nested checkout inside it.
    let monorepo = lab.home.join("work/monorepo");
    let subgit = monorepo.join("packages/subgit");
    fs::create_dir_all(monorepo.join(".git")).unwrap();
    fs::create_dir_all(subgit.join(".git")).unwrap();
    run_id(&lab, &monorepo, "true");
    let mono_start = hook(
        &subgit,
        "session-start",
        &json!({"workspacePaths": [monorepo, other]}),
    );
    has(
        mono_start["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .unwrap_or(""),
        "resume` lists earlier runs and reads.",
    );
    assert!(!subgit.join(".justless").exists());
}

#[test]
fn global_agy_post_invocation_delivers_nested_notes_from_home_and_parent_workspaces() {
    let lab = Lab::new();
    let parent = lab.home.join("personal");
    let repo = parent.join("repo");
    let repo2 = parent.join("repo2");
    let opted = parent.join("opted");
    let own = parent.join("own");
    let sibling_parent = lab.home.join("other");
    let sibling = sibling_parent.join("sibling");

    for dir in [&repo, &repo2, &opted, &own, &sibling] {
        fs::create_dir_all(dir.join(".git")).unwrap();
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(dir.join("src/lib.rs"), "pub fn ok() -> usize { 1 }\n").unwrap();
    }
    fs::write(opted.join(".justless.toml"), "global_hooks = false\n").unwrap();
    lab.run(&own, &words("init --hooks --agent agy"));

    let ask = |mode: &str, input: &Value| {
        let out = lab.hook(&lab.base, &["hook-agy", mode, "--global"], input, &[]);
        serde_json::from_str::<Value>(&out).unwrap()
    };

    // 1. Full `before-edit` -> syntax error -> `after-edit` -> `post-invocation --global`
    //    launched from `$HOME` (`cwd = $HOME`, `workspacePaths = [$HOME]`).
    let file = repo.join("src/lib.rs");
    let edit_home = json!({
        "conversationId": "conv-home-edit",
        "cwd": lab.home,
        "workspacePaths": [lab.home],
        "toolCall": {"id": "he1", "name": "edit_file", "args": {"Path": file}}
    });
    assert_eq!(ask("before-edit", &edit_home), json!({"decision": "allow"}));
    fs::write(&file, "pub fn broken( -> usize {\n").unwrap();
    assert_eq!(ask("after-edit", &edit_home), json!({}));
    assert!(!lab.home.join(".justless").exists());

    let post_home = json!({
        "conversationId": "conv-home-edit",
        "cwd": lab.home,
        "workspacePaths": [lab.home]
    });
    let delivered = ask("post-invocation", &post_home);
    let msg = delivered["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .unwrap_or_else(|| panic!("expected parse-check note from $HOME, got {delivered}"));
    has(msg, "Justless parse check: after this edit_file");
    has(msg, "src/lib.rs");
    assert_eq!(ask("post-invocation", &post_home), json!({}));
    assert!(!lab.home.join(".justless").exists());

    // 2. `before-command --global` running `grep` inside `repo` while launched from `$HOME`
    //    queues the code-graph tip in `repo`, and `post-invocation --global` from `$HOME` delivers it.
    let _ = ask(
        "before-command",
        &json!({
            "conversationId": "conv-home-grep",
            "cwd": repo,
            "workspacePaths": [lab.home],
            "toolCall": {"id": "hg1", "name": "run_command", "args": {"CommandLine": "grep -rn fn src | head -n 5"}}
        }),
    );
    let grep_post = ask(
        "post-invocation",
        &json!({"conversationId": "conv-home-grep", "cwd": lab.home, "workspacePaths": [lab.home]}),
    );
    let tip = grep_post["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .unwrap_or_else(|| panic!("expected grep tip from $HOME, got {grep_post}"));
    has(tip, "query NAME");
    has(tip, "find TEXT");
    assert_eq!(
        ask(
            "post-invocation",
            &json!({"conversationId": "conv-home-grep", "cwd": lab.home, "workspacePaths": [lab.home]})
        ),
        json!({})
    );
    assert!(!lab.home.join(".justless").exists());

    // 3. Opted-out (`global_hooks = false`) and project-hooked (`.agents/hooks.json`) repos
    //    under `$HOME` are never read, cleared, or injected by `post-invocation --global`.
    fs::write(&file, "pub fn ok() -> usize { 1 }\n").unwrap();
    // Register `opted` in the project registry and give `own` a real project-hook note.
    run_id(&lab, &opted, "true");
    let own_file = own.join("src/lib.rs");
    let own_edit = json!({
        "conversationId": "conv-guarded",
        "cwd": own,
        "workspacePaths": [own],
        "toolCall": {"id": "oe1", "name": "edit_file", "args": {"Path": own_file}}
    });
    assert_eq!(
        serde_json::from_str::<Value>(&lab.hook(
            &own,
            &["hook-agy", "before-edit"],
            &own_edit,
            &[]
        ))
        .unwrap(),
        json!({"decision": "allow"})
    );
    fs::write(&own_file, "pub fn own_broken( -> usize {\n").unwrap();
    let _ = lab.hook(&own, &["hook-agy", "after-edit"], &own_edit, &[]);
    let own_note_file = fs::read_dir(own.join(".justless/agy-notes"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let note_name = own_note_file.file_name().unwrap().to_os_string();
    // Seed a note with the exact same conversation key in `opted`.
    let opted_notes_dir = opted.join(".justless/agy-notes");
    fs::create_dir_all(&opted_notes_dir).unwrap();
    let opted_note_file = opted_notes_dir.join(&note_name);
    fs::write(
        &opted_note_file,
        r#"{"notes":["OPTED_OUT_SENTINEL_MUST_NOT_APPEAR"]}"#,
    )
    .unwrap();
    // Queue a real note in `repo` for the same conversation via global hooks.
    let repo_guarded = json!({
        "conversationId": "conv-guarded",
        "cwd": lab.home,
        "workspacePaths": [lab.home],
        "toolCall": {"id": "rg1", "name": "edit_file", "args": {"Path": file}}
    });
    assert_eq!(
        ask("before-edit", &repo_guarded),
        json!({"decision": "allow"})
    );
    fs::write(&file, "pub fn repo_broken( -> usize {\n").unwrap();
    assert_eq!(ask("after-edit", &repo_guarded), json!({}));

    let guarded_post = ask(
        "post-invocation",
        &json!({"conversationId": "conv-guarded", "cwd": lab.home, "workspacePaths": [lab.home]}),
    );
    let guarded_msg = guarded_post["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .unwrap_or_else(|| panic!("expected repo note only, got {guarded_post}"));
    has(guarded_msg, "Justless parse check: after this edit_file");
    lacks(guarded_msg, "OPTED_OUT_SENTINEL_MUST_NOT_APPEAR");
    lacks(guarded_msg, "own_broken");
    assert!(
        opted_note_file.is_file(),
        "opted-out repo note must remain untouched"
    );
    assert!(
        own_note_file.is_file(),
        "project-hooked repo note must remain untouched"
    );
    // `own`'s own project-level `post-invocation` still delivers its note.
    let own_post: Value = serde_json::from_str(&lab.hook(
        &own,
        &["hook-agy", "post-invocation"],
        &json!({"conversationId": "conv-guarded", "cwd": own, "workspacePaths": [own]}),
        &[],
    ))
    .unwrap();
    has(
        own_post["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .unwrap_or(""),
        "Justless parse check: after this edit_file",
    );

    // 4. Registered projects outside `workspacePaths` are never drained.
    let sib_file = sibling.join("src/lib.rs");
    let sib_edit = json!({
        "conversationId": "conv-scope",
        "cwd": sibling_parent,
        "workspacePaths": [sibling_parent],
        "toolCall": {"id": "se1", "name": "edit_file", "args": {"Path": sib_file}}
    });
    assert_eq!(ask("before-edit", &sib_edit), json!({"decision": "allow"}));
    fs::write(&sib_file, "pub fn sib_broken( -> usize {\n").unwrap();
    assert_eq!(ask("after-edit", &sib_edit), json!({}));
    // Firing `post-invocation` for `$HOME/personal` must not drain `$HOME/other/sibling`.
    assert_eq!(
        ask(
            "post-invocation",
            &json!({"conversationId": "conv-scope", "cwd": parent, "workspacePaths": [parent]})
        ),
        json!({})
    );
    // Firing for `$HOME/other` delivers `sibling`'s note.
    let sib_post = ask(
        "post-invocation",
        &json!({"conversationId": "conv-scope", "cwd": sibling_parent, "workspacePaths": [sibling_parent]}),
    );
    has(
        sib_post["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .unwrap_or(""),
        "Justless parse check: after this edit_file",
    );

    // 5. Multi-root `workspacePaths = [repo, repo2]` delivers a note queued in `repo2`
    //    even when `post-invocation --global` reports `cwd = repo` or omits `cwd`.
    for (conv, post_payload) in [
        (
            "conv-multi-cwd",
            json!({"conversationId": "conv-multi-cwd", "cwd": repo, "workspacePaths": [repo, repo2]}),
        ),
        (
            "conv-multi-nocwd",
            json!({"conversationId": "conv-multi-nocwd", "workspacePaths": [repo, repo2]}),
        ),
    ] {
        let r2_file = repo2.join("src/lib.rs");
        fs::write(&r2_file, "pub fn ok() -> usize { 1 }\n").unwrap();
        let edit_r2 = json!({
            "conversationId": conv,
            "cwd": repo,
            "workspacePaths": [repo, repo2],
            "toolCall": {"id": format!("id-{conv}"), "name": "edit_file", "args": {"Path": r2_file}}
        });
        assert_eq!(ask("before-edit", &edit_r2), json!({"decision": "allow"}));
        fs::write(&r2_file, "pub fn broken_r2( -> usize {\n").unwrap();
        assert_eq!(ask("after-edit", &edit_r2), json!({}));
        let post = ask("post-invocation", &post_payload);
        has(
            post["injectSteps"][0]["systemMessage"]["systemMessage"]
                .as_str()
                .unwrap_or_else(|| panic!("{conv}: expected note, got {post}")),
            "Justless parse check: after this edit_file",
        );
    }

    assert!(!lab.home.join(".justless").exists());
    assert!(!parent.join(".justless").exists());
    assert!(!sibling_parent.join(".justless").exists());
}

#[test]
fn discover_and_stats_read_antigravity_cli_transcripts() {
    let lab = Lab::new();
    let root = lab.project("work", "exclude_commands = [\"cargo build\"]\n");
    let agy = lab.home.join(".gemini/antigravity-cli");
    let session = "11111111-2222-3333-4444-555555555555";
    let logs = agy
        .join("brain")
        .join(session)
        .join(".system_generated/logs");
    fs::create_dir_all(&logs).unwrap();
    fs::write(
        agy.join("history.jsonl"),
        format!(
            "{}\n",
            json!({"conversationId": session, "workspace": root, "timestamp": 4_000_000_000_000u64})
        ),
    )
    .unwrap();
    let rewritten = concat!(
        "Created At: 2099-01-01T00:00:00Z\n",
        "Completed At: 2099-01-01T00:00:01Z\n",
        "A pre-tool hook changed the arguments of this tool call before it ran. Changed: CommandLine.\n\n",
        "Created At: 2099-01-01T00:00:00Z\n",
        "Completed At: 2099-01-01T00:00:01Z\n",
        "Command exited with code 0.\n\n",
        "Command output:\n",
        "short preview\n",
    );
    let raw_output = |body: &str| {
        format!(
            "Created At: 2099-01-01T00:00:00Z\nCompleted At: 2099-01-01T00:00:01Z\nCommand exited with code 0.\n\nCommand output:\n{body}"
        )
    };
    let secret_body = "SECRET_PAYLOAD_NEVER_PRINTED\n".repeat(40);
    let bg_started = concat!(
        "Created At: 2099-01-01T00:00:02Z\n",
        "Tool is running as a background task with task id: conv/task-7\n",
        "Task logs are available at: file:///tmp/task-7.log\n",
    );
    let bg_done = format!(
        "<SYSTEM_MESSAGE>\n\
         [Message] timestamp=2099-01-01T00:00:05Z sender=conv/task-7 content=Task id \"conv/task-7\" finished with result:\n\
         A pre-tool hook changed the arguments of this tool call before it ran. Changed: CommandLine.\n\n\
         Command exited with code 0.\n\n\
         Command output:\n\
         {secret_body}\
         Log: file:///tmp/task-7.log\n\
         </SYSTEM_MESSAGE>\n"
    );
    let transcript = [
        json!({
            "type": "PLANNER_RESPONSE",
            "created_at": "2099-01-01T00:00:00Z",
            "tool_calls": [
                {"name": "read_file", "args": {"Path": "/tmp/a"}},
                {"name": "run_command", "args": {"CommandLine": "git diff"}},
                {"name": "run_command", "args": {"CommandLine": "cargo test"}},
                {"name": "run_command", "args": {"CommandLine": "cargo build"}},
                {"name": "run_command", "args": {"CommandLine": "python3 custom.py"}},
                {"name": "run_command", "args": {"CommandLine": "cargo clippy --all-targets -- -D warnings"}}
            ]
        }),
        json!({"type": "GENERIC", "created_at": "2099-01-01T00:00:01Z", "content": "file text"}),
        json!({"type": "GENERIC", "created_at": "2099-01-01T00:00:01Z", "content": rewritten}),
        json!({"type": "GENERIC", "created_at": "2099-01-01T00:00:01Z", "content": raw_output(&secret_body)}),
        json!({"type": "GENERIC", "created_at": "2099-01-01T00:00:01Z", "content": raw_output(&secret_body)}),
        json!({"type": "GENERIC", "created_at": "2099-01-01T00:00:01Z", "content": raw_output(&secret_body)}),
        json!({"type": "GENERIC", "created_at": "2099-01-01T00:00:02Z", "content": bg_started}),
        json!({"type": "SYSTEM_MESSAGE", "created_at": "2099-01-01T00:00:05Z", "content": bg_done}),
    ];
    let text: String = transcript.iter().map(|r| format!("{r}\n")).collect();
    fs::write(logs.join("transcript_full.jsonl"), text).unwrap();

    let report: Value =
        serde_json::from_str(&lab.run(&root, &words("discover --json --plan"))).unwrap();
    let agy_json = &report["agy"];
    assert_eq!(agy_json["sessions"], 1, "{agy_json}");
    assert_eq!(agy_json["commands"], 5, "{agy_json}");
    let route_commands = |route: &str| {
        agy_json["groups"]
            .as_array()
            .unwrap()
            .iter()
            .find(|g| g["route"] == route)
            .map_or(0, |g| g["commands"].as_u64().unwrap())
    };
    assert_eq!(route_commands("through_justless"), 2, "{agy_json}");
    assert_eq!(route_commands("supported_not_routed"), 1, "{agy_json}");
    assert_eq!(route_commands("excluded"), 1, "{agy_json}");
    assert_eq!(route_commands("not_supported"), 1, "{agy_json}");

    let plain = lab.run(&root, &words("discover --plan"));
    has(&plain, "Antigravity CLI ran 5 shell command(s) here");
    has(&plain, "Unrouted Antigravity CLI output by command family");
    has(&plain, "cargo test ×1");
    lacks(&plain, "SECRET_PAYLOAD_NEVER_PRINTED");
    lacks(&plain, "custom.py");

    let stats_text = lab.run(&root, &["stats"]);
    has(
        &stats_text,
        "Antigravity CLI shell commands here: 5 returning ",
    );
    has(&stats_text, "2 of them (");
    let stats_json: Value = serde_json::from_str(&lab.run(&root, &words("stats --json"))).unwrap();
    assert_eq!(stats_json["agy"]["commands"], 5, "{stats_json}");
    assert_eq!(
        stats_json["agy"]["through_justless_commands"], 2,
        "{stats_json}"
    );
}

#[test]
fn hooks_whose_cwd_is_gone_serve_the_nearest_existing_project() {
    let lab = Lab::new();
    let plain = lab.project("plain", "");
    let opted = lab.project("opted", "global_hooks = false\n");
    let broken = lab.project("broken", "[[[broken\n");
    let own = lab.project("own", "");
    lab.run(&own, &words("init --hooks --agent claude"));
    lab.run(
        &lab.base,
        &words("init --global --agent claude --agent codex"),
    );
    std::os::unix::fs::symlink(lab.base.join("nowhere"), plain.join("dangling")).unwrap();
    // A call whose `cwd` is gone, for a command run in `workdir`.
    let before = |agent: &str, cwd: &Path, workdir: Option<&Path>| {
        let mut input = bash(cwd, "cargo test", Some("bypassPermissions"));
        if let Some(workdir) = workdir {
            input["tool_input"]["workdir"] = json!(workdir);
        }
        let answer = lab.hook(
            &lab.base,
            &[agent, "before-command", "--global"],
            &input,
            &[],
        );
        routed(&answer)
    };
    let wrapped = Some("justless run --hook -- cargo test".to_owned());
    let src = plain.join("src");

    // The project of a removed folder, or of one under a file, is found above it.
    assert_eq!(
        before("hook-claude", &plain.join("build/gone"), Some(&src)),
        wrapped
    );
    assert_eq!(
        before("hook-codex", &plain.join("build/gone/deeper"), Some(&src)),
        wrapped
    );
    assert_eq!(
        before("hook-claude", &plain.join("Cargo.toml/sub"), Some(&src)),
        wrapped
    );
    assert_eq!(before("hook-codex", &own.join("gone"), Some(&own)), wrapped);
    // A command that would itself run in the removed folder is left as written.
    assert_eq!(before("hook-claude", &plain.join("build/gone"), None), None);
    // Every reason to leave a project alone still holds above the removed folder.
    for (agent, cwd, workdir) in [
        (
            "hook-claude",
            lab.home.join("gone/deeper"),
            lab.home.clone(),
        ),
        ("hook-claude", opted.join("gone"), opted.clone()),
        ("hook-codex", broken.join("gone"), broken.clone()),
        ("hook-claude", own.join("gone"), own.clone()),
        // `..` is never walked, nor a link whose target is gone.
        ("hook-claude", plain.join("gone/../src"), src.clone()),
        ("hook-codex", plain.join("dangling/sub"), src.clone()),
    ] {
        assert_eq!(before(agent, &cwd, Some(&workdir)), None, "{agent} {cwd:?}");
    }

    // A project hook started in a folder removed under it finds the project from
    // the input's `cwd`.
    lab.run(&plain, &words("init --hooks --agent codex"));
    let removed = plain.join("build/tmp");
    let codex = |cwd: &Path| {
        let input = bash(cwd, "cargo test", None);
        let hook = lab.output_in_removed(&removed, &["hook-codex", "before-command"], Some(&input));
        assert!(hook.status.success(), "{}", text(&hook.stderr));
        routed(&text(&hook.stdout))
    };
    assert_eq!(codex(&src), wrapped);
    assert_eq!(codex(&removed), None);

    // An explicit root that does not exist still fails, from anywhere, and a
    // command started in a removed folder fails rather than run somewhere else.
    let missing = lab.base.join("missing");
    let missing = missing.to_str().unwrap();
    let input = bash(&src, "cargo test", None);
    let failed = [
        lab.output_in_removed(
            &removed,
            &["--root", missing, "hook-codex", "before-command"],
            Some(&input),
        ),
        lab.output(&plain, &["--root", missing, "doctor"], None, &[]),
    ];
    for output in &failed {
        assert!(!output.status.success());
        has(&text(&output.stderr), missing);
    }
    let root = plain.to_str().unwrap();
    let run = lab.output_in_removed(&removed, &["--root", root, "run", "--", "echo", "hi"], None);
    assert!(!run.status.success(), "{}", text(&run.stdout));
}

#[test]
fn doctor_fix_runs_only_project_init_fixes_and_never_touches_user_settings() {
    let lab = Lab::new();
    // A PATH with only a Claude Code CLI, `git`, and `justless` when it is listed.
    let bin = lab.base.join("bin");
    fs::create_dir_all(&bin).unwrap();
    executable(&bin.join("claude"), "#!/bin/sh\necho 1.0.0\n");
    let git_path = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join("git"))
        .find(|git| git.is_file())
        .unwrap();
    std::os::unix::fs::symlink(git_path, bin.join("git")).unwrap();
    let with_justless = lab.base.join("with");
    fs::create_dir_all(&with_justless).unwrap();
    std::os::unix::fs::symlink(BIN, with_justless.join("justless")).unwrap();
    let path_without = bin.to_str().unwrap().to_owned();
    let path_with = format!("{}:{path_without}", with_justless.display());
    // The user's own client settings, which no fix may change.
    for (file, text) in [
        (".claude/settings.json", "{\"model\": \"opus\"}\n"),
        (".codex/config.toml", "model = \"o3\"\n"),
        (".gemini/settings.json", "{}\n"),
        (".cursor/hooks.json", "{\"version\": 1, \"hooks\": {}}\n"),
    ] {
        let path = lab.home.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    let user = tree(&lab.home);
    let plain = lab.project("plain", "");
    git(&plain, &["init", "-q"]);
    let doctor =
        |cwd: &Path, args: &[&str], path: &str| lab.output(cwd, args, None, &[("PATH", path)]);

    // Plain doctor, with or without --json, changes nothing.
    let project = tree(&plain);
    for args in [&["doctor"][..], &["doctor", "--json"]] {
        let report = doctor(&plain, args, &path_with);
        assert_eq!(report.status.code(), Some(1), "{}", text(&report.stdout));
    }
    assert_eq!(tree(&plain), project);
    assert!(!plain.join(".justless").exists());

    // --fix runs the init fix, checks again and exits 0 once nothing fails.
    let fixed = doctor(&plain, &["doctor", "--fix", "--json"], &path_with);
    let json: Value = serde_json::from_slice(&fixed.stdout).unwrap();
    assert_eq!(fixed.status.code(), Some(0), "{json:#}");
    assert_eq!(json["problems"], 0, "{json:#}");
    assert_eq!(
        json["applied"][0]["command"], "justless init --hooks --agent claude",
        "{json:#}"
    );
    assert_eq!(json["applied"][0]["agents"], json!(["claude"]));
    let files = json["applied"][0]["files"].to_string();
    has(&files, ".claude/settings.json");
    has(&files, "CLAUDE.md");
    assert_eq!(json["skipped"], json!([]));
    assert!(plain.join(".claude/settings.json").is_file());
    // A second run finds nothing to apply.
    let again = doctor(&plain, &["doctor", "--fix"], &path_with);
    assert_eq!(again.status.code(), Some(0));
    starts(&text(&again.stdout), "Nothing to fix.\n");
    // `init --remove` undoes what the fix wrote.
    lab.run(&plain, &words("init --remove --agent claude"));
    assert!(!plain.join(".claude/settings.json").exists());
    assert!(!plain.join("CLAUDE.md").exists());

    // A command fix is listed, never run, and its problem keeps the exit status.
    let listed = doctor(&plain, &["doctor", "--fix", "--json"], &path_without);
    let json: Value = serde_json::from_slice(&listed.stdout).unwrap();
    assert_eq!(listed.status.code(), Some(1), "{json:#}");
    let skipped = json["skipped"].to_string();
    has(&skipped, "export PATH=");
    has(&skipped, "never runs");
    assert_eq!(
        json["applied"][0]["command"],
        "justless init --hooks --agent claude"
    );

    // Where a client's own settings folder is in the project, as when
    // CLAUDE_CONFIG_DIR names it, the init fix that would write there is left.
    let inside = lab.project("inside", "");
    git(&inside, &["init", "-q"]);
    let config = inside.join(".claude");
    fs::create_dir_all(&config).unwrap();
    fs::write(config.join("settings.json"), "{\"model\": \"opus\"}\n").unwrap();
    let own = tree(&config);
    let env = [
        ("PATH", path_with.as_str()),
        ("CLAUDE_CONFIG_DIR", config.to_str().unwrap()),
    ];
    let refused = lab.output(&inside, &["doctor", "--fix", "--json"], None, &env);
    let json: Value = serde_json::from_slice(&refused.stdout).unwrap();
    assert_eq!(refused.status.code(), Some(1), "{json:#}");
    assert_eq!(json["applied"], json!([]), "{json:#}");
    has(&json["skipped"].to_string(), "in your own client settings");
    assert_eq!(tree(&config), own);
    assert!(!inside.join("CLAUDE.md").exists());
    // The same holds for Cursor's folder, with a Cursor CLI on PATH.
    let cursor_bin = lab.base.join("cursor-bin");
    fs::create_dir_all(&cursor_bin).unwrap();
    executable(&cursor_bin.join("cursor"), "#!/bin/sh\necho 1.0.0\n");
    let path_cursor = format!("{path_with}:{}", cursor_bin.display());
    let editor = lab.project("editor", "");
    git(&editor, &["init", "-q"]);
    let config = editor.join(".cursor");
    fs::create_dir_all(&config).unwrap();
    let hooks = "{\"version\": 1, \"hooks\": {}}\n";
    fs::write(config.join("hooks.json"), hooks).unwrap();
    let own = tree(&config);
    let env = [
        ("PATH", path_cursor.as_str()),
        ("JUSTLESS_TEST_CURSOR_CONFIG_DIR", config.to_str().unwrap()),
    ];
    let refused = lab.output(&editor, &["doctor", "--fix", "--json"], None, &env);
    let json: Value = serde_json::from_slice(&refused.stdout).unwrap();
    let skipped = json["skipped"].to_string();
    has(&skipped, "--agent cursor");
    has(&skipped, "/.cursor/");
    has(&skipped, "in your own client settings");
    assert_eq!(tree(&config), own);

    // No fix changed the user's own settings.
    let after: Vec<_> = tree(&lab.home)
        .into_iter()
        .filter(|(path, _)| {
            [".claude", ".codex", ".gemini", ".cursor"]
                .iter()
                .any(|dir| path.starts_with(lab.home.join(dir)))
        })
        .collect();
    let before: Vec<_> = user.into_iter().collect();
    assert_eq!(after, before);
}

/// A Cursor shell call, as its `preToolUse` hook sends it, from `cwd`, run in
/// `directory` when one is given.
fn cursor_shell(cwd: &Path, directory: Option<&Path>, command: &str) -> Value {
    let mut input = json!({"hook_event_name": "preToolUse", "tool_name": "Shell",
        "cwd": cwd, "tool_input": {"command": command}});
    if let Some(directory) = directory {
        input["tool_input"]["working_directory"] = json!(directory);
    }
    input
}

/// A Gemini CLI shell call, as its `BeforeTool` hook sends it, from `cwd` with
/// the tool's arguments.
fn gemini_shell(cwd: &Path, args: Value) -> Value {
    json!({"hook_event_name": "BeforeTool", "tool_name": "run_shell_command",
        "cwd": cwd, "tool_input": args})
}

/// The command a Cursor or Gemini CLI hook runs instead, or `None` when it
/// leaves the call as written.
fn rewritten(answer: &str) -> Option<String> {
    let answer: Value = serde_json::from_str(answer).unwrap();
    [
        &answer["updated_input"]["command"],
        &answer["hookSpecificOutput"]["tool_input"]["command"],
    ]
    .into_iter()
    .find_map(|command| command.as_str().map(str::to_owned))
}

/// A folder with a project file inside a client's config folder, which the global
/// hooks leave alone however it looks.
fn project_in(dir: &Path) -> PathBuf {
    fs::create_dir_all(dir).unwrap();
    fs::write(dir.join("Cargo.toml"), "[package]\nname = \"p\"\n").unwrap();
    dir.to_path_buf()
}

#[test]
fn global_cursor_hooks_serve_each_project_once_and_remove_cleanly() {
    let lab = Lab::new();
    let cursor = lab.home.join(".cursor/hooks.json");
    fs::create_dir_all(cursor.parent().unwrap()).unwrap();
    let original = concat!(
        "{\n  \"version\": 1,\n  \"hooks\": {\n",
        "    \"afterFileEdit\": [{\"command\": \"fmt\"}],\n",
        "    \"preToolUse\": [{\"command\": \"audit\", \"matcher\": \"Read\"}]\n  }\n}\n",
    );
    fs::write(&cursor, original).unwrap();
    let plain = lab.project("plain", "");
    let opted = lab.project("opted", "global_hooks = false\n");
    let broken = lab.project("broken", "[[[broken\n");
    let own = lab.project("own", "");
    lab.run(&own, &words("init --hooks --agent cursor"));
    let loose = lab.base.join("loose");
    fs::create_dir_all(&loose).unwrap();
    let inside = project_in(&lab.home.join(".cursor/projects/p"));

    // Setup merges Cursor's schema into the user's file and keeps the rest.
    let setup = lab.run(&lab.base, &words("init --global --agent cursor"));
    has(&setup, &format!("Updated {}", cursor.display()));
    let installed = fs::read_to_string(&cursor).unwrap();
    let hooks: Value = serde_json::from_str(&installed).unwrap();
    assert_eq!(hooks["version"], 1);
    assert_eq!(hooks["hooks"]["afterFileEdit"], json!([{"command": "fmt"}]));
    assert_eq!(
        hooks["hooks"]["preToolUse"],
        json!([
            {"command": "audit", "matcher": "Read"},
            {"command": "justless hook-cursor before-command --global", "matcher": "Shell",
                "timeout": 5},
        ])
    );
    assert_eq!(
        hooks["hooks"]["sessionStart"],
        json!([{"command": "justless hook-cursor session-start --global", "timeout": 60}])
    );
    assert_eq!(
        hooks["hooks"]["beforeReadFile"],
        json!([{"command": "justless hook-cursor before-read --global", "timeout": 5}])
    );
    assert_eq!(
        hooks["hooks"]["preCompact"],
        json!([{"command": "justless hook-cursor pre-compact --global", "timeout": 10}])
    );
    let again = lab.run(&lab.base, &words("init --global --agent cursor"));
    has(&again, "already has the global Cursor hooks");
    assert_eq!(fs::read_to_string(&cursor).unwrap(), installed);

    // Each call is served in the project of the shell's folder, else of `cwd`.
    let ask = |mode: &str, input: &Value, env: &[(&str, &str)]| {
        lab.hook(&lab.base, &["hook-cursor", mode, "--global"], input, env)
    };
    let before = |cwd: &Path, directory: Option<&Path>, command: &str| {
        rewritten(&ask(
            "before-command",
            &cursor_shell(cwd, directory, command),
            &[],
        ))
    };
    let wrapped = Some("justless run --hook -- cargo test".to_owned());
    let src = plain.join("src");
    let answer = ask(
        "before-command",
        &cursor_shell(&plain, Some(&src), "cargo test"),
        &[],
    );
    assert_eq!(
        serde_json::from_str::<Value>(&answer).unwrap(),
        json!({"permission": "allow", "updated_input": {
            "command": "justless run --hook -- cargo test", "working_directory": src}})
    );
    assert_eq!(before(&plain, None, "cargo test"), wrapped);
    assert_eq!(before(&lab.home, Some(&src), "cargo test"), wrapped);
    assert_eq!(before(&loose, Some(&plain), "cargo test"), wrapped);
    assert_eq!(before(&plain, Some(&opted), "cargo test"), None);
    // Cursor Tier 1 auto-allows (`permission: "allow"`) lists of approvable commands,
    // while Tier 2 wraps mixed lists with `permission: "ask"` so the user confirms.
    let mixed_answer: Value = serde_json::from_str(&ask(
        "before-command",
        &cursor_shell(&plain, None, "cargo test && git push"),
        &[],
    ))
    .unwrap();
    assert_eq!(mixed_answer["permission"], "ask", "{mixed_answer}");
    assert_eq!(
        mixed_answer["updated_input"]["command"],
        "justless run --hook -- cargo test && git push"
    );
    let pure_answer: Value = serde_json::from_str(&ask(
        "before-command",
        &cursor_shell(&plain, None, "git status && git diff"),
        &[],
    ))
    .unwrap();
    assert_eq!(pure_answer["permission"], "allow", "{pure_answer}");
    assert_eq!(
        pure_answer["updated_input"]["command"],
        "justless run --hook -- git status && justless run --hook -- git diff"
    );
    // Every reason to leave the same call alone: opted out, unreadable settings,
    // the project's own Cursor hooks, the home folder, no project, Cursor's folder.
    for cwd in [&opted, &broken, &own, &lab.home, &loose, &inside] {
        let input = cursor_shell(cwd, None, "cargo test");
        let answer = ask("before-command", &input, &[]);
        assert_eq!(answer.trim(), "{}", "{}", cwd.display());
    }
    let off = [("JUSTLESS_DISABLE", "1")];
    let input = cursor_shell(&plain, None, "cargo test");
    assert_eq!(ask("before-command", &input, &off).trim(), "{}");
    assert_eq!(ask("unknown-mode", &input, &[]).trim(), "{}");

    // `sessionStart` names only the workspace roots.
    let start = |root: &Path| -> Value {
        let input = json!({"hook_event_name": "sessionStart", "session_id": "s",
            "workspace_roots": [root]});
        serde_json::from_str(&ask("session-start", &input, &[])).unwrap()
    };
    assert_eq!(start(&opted), json!({}));
    assert_eq!(start(&opted.join("gone")), json!({}));
    assert!(!opted.join(".justless").exists());
    assert_eq!(start(&own), json!({}));
    assert_eq!(start(&plain), json!({}));
    assert!(plain.join(".justless/index.json").is_file());
    run_id(&lab, &plain, "true");
    let context = start(&plain);
    let text = context["additional_context"].as_str().unwrap_or_default();
    assert!(
        text.ends_with(" resume` lists earlier runs and reads."),
        "{context}"
    );
    assert_eq!(context.as_object().unwrap().len(), 1, "{context}");

    // A folder the agent removed is served from the nearest folder above it, but a
    // command that would run in it stays as written.
    let fresh = lab.project("fresh", "");
    assert_eq!(start(&fresh.join("build/gone")), json!({}));
    assert!(fresh.join(".justless/index.json").is_file());
    assert_eq!(
        before(&plain.join("gone"), Some(&src), "cargo test"),
        wrapped
    );
    assert_eq!(before(&plain.join("gone"), None, "cargo test"), None);
    assert_eq!(
        before(&plain, Some(&plain.join("gone")), "cargo test"),
        None
    );

    // Doctor reads the user file as setup does, and changes nothing.
    let user = tree(&lab.home.join(".cursor"));
    let doctor =
        |cwd: &Path| String::from_utf8(lab.output(cwd, &["doctor"], None, &[]).stdout).unwrap();
    let report = doctor(&plain);
    has(&report, "Global hooks for Cursor: 4 handlers in ");
    has(&report, "The global Cursor hooks serve this project");
    has(&report, "✓ Hooks: the global Cursor hooks in ");
    has(&doctor(&own), "own Cursor hooks take precedence");
    has(&doctor(&opted), "sets global_hooks = false");
    assert_eq!(tree(&lab.home.join(".cursor")), user);

    // A file nobody edited since is restored byte for byte.
    let dry = lab.run(&lab.base, &words("init --remove --global --dry-run"));
    has(&dry, "hooks.json: remove 4 hooks");
    assert_eq!(fs::read_to_string(&cursor).unwrap(), installed);
    lab.run(&lab.base, &words("init --remove --global"));
    assert_eq!(fs::read_to_string(&cursor).unwrap(), original);

    // A file that lacks a hook this version writes is stale, one setup cannot read
    // is broken, and a handler without --global runs in every project.
    lab.run(&lab.base, &words("init --global --agent cursor"));
    let mut edited: Value = serde_json::from_str(&fs::read_to_string(&cursor).unwrap()).unwrap();
    edited["hooks"]
        .as_object_mut()
        .unwrap()
        .remove("sessionStart");
    fs::write(&cursor, serde_json::to_string_pretty(&edited).unwrap()).unwrap();
    let report = doctor(&plain);
    has(&report, "lacks global Cursor hooks this version adds");
    has(&report, "justless init --global --agent cursor");
    let valid = fs::read_to_string(&cursor).unwrap();
    fs::write(&cursor, valid.replace("\"Shell\"", "\"Shell\",")).unwrap();
    let report = doctor(&plain);
    has(
        &report,
        "Global hooks for Cursor: setup cannot read or update ",
    );
    has(&report, "not valid JSON");
    lacks(&report, "The global Cursor hooks serve this project");
    fs::write(&cursor, &valid).unwrap();
    lab.run(&lab.base, &words("init --global --agent cursor"));
    lacks(&doctor(&plain), "lacks global Cursor hooks");

    // In an edited file only the handlers with --global go.
    let mut edited: Value = serde_json::from_str(&fs::read_to_string(&cursor).unwrap()).unwrap();
    let hooks = edited["hooks"].as_object_mut().unwrap();
    let mine = json!({"command": "justless hook-cursor before-command", "matcher": "Shell"});
    hooks["preToolUse"]
        .as_array_mut()
        .unwrap()
        .push(mine.clone());
    hooks.insert("stop".into(), json!([{"command": "notify"}]));
    fs::write(&cursor, serde_json::to_string_pretty(&edited).unwrap()).unwrap();
    has(
        &doctor(&plain),
        "runs 1 Justless hook without --global as well as the global ones",
    );
    lab.run(&lab.base, &words("init --remove --global --agent cursor"));
    let left: Value = serde_json::from_str(&fs::read_to_string(&cursor).unwrap()).unwrap();
    assert_eq!(
        left,
        json!({"version": 1, "hooks": {
            "afterFileEdit": [{"command": "fmt"}],
            "preToolUse": [{"command": "audit", "matcher": "Read"}, mine],
            "stop": [{"command": "notify"}],
        }})
    );

    // A file setup created goes whole, with the folder it created for it.
    fs::remove_dir_all(lab.home.join(".cursor")).unwrap();
    lab.run(&lab.base, &words("init --global --agent cursor"));
    let created: Value = serde_json::from_str(&fs::read_to_string(&cursor).unwrap()).unwrap();
    assert_eq!(created["version"], 1);
    let mut edited = created.clone();
    edited["hooks"]["preToolUse"][0]["timeout"] = json!(9);
    fs::write(&cursor, serde_json::to_string_pretty(&edited).unwrap()).unwrap();
    let removed = lab.run(&lab.base, &words("init --remove --global"));
    has(&removed, "and deleted the file, which held nothing else");
    assert!(!lab.home.join(".cursor").exists());
}

#[test]
fn global_gemini_hooks_serve_each_project_once_and_remove_cleanly() {
    let lab = Lab::new();
    let gemini = lab.home.join(".gemini/settings.json");
    fs::create_dir_all(gemini.parent().unwrap()).unwrap();
    let original = concat!(
        "{\n  \"theme\": \"Dracula\",\n",
        "  \"mcpServers\": {\"other\": {\"command\": \"other\"}},\n",
        "  \"hooks\": {\n    \"BeforeTool\": [{\"matcher\": \"write_file\", ",
        "\"hooks\": [{\"type\": \"command\", \"command\": \"audit\"}]}]\n  }\n}\n",
    );
    fs::write(&gemini, original).unwrap();
    let plain = lab.project("plain", "");
    let opted = lab.project("opted", "global_hooks = false\n");
    let broken = lab.project("broken", "[[[broken\n");
    let own = lab.project("own", "");
    lab.run(&own, &words("init --hooks --agent gemini"));
    let loose = lab.base.join("loose");
    fs::create_dir_all(&loose).unwrap();
    // Gemini CLI's per-project folders and Antigravity CLI's config live in ~/.gemini.
    let chats = project_in(&lab.home.join(".gemini/tmp/p"));
    let agy = project_in(&lab.home.join(".gemini/config/p"));

    // Setup merges Gemini CLI's schema into the user's settings and keeps the rest.
    let setup = lab.run(&lab.base, &words("init --global --agent gemini"));
    has(&setup, &format!("Updated {}", gemini.display()));
    let installed = fs::read_to_string(&gemini).unwrap();
    let settings: Value = serde_json::from_str(&installed).unwrap();
    assert_eq!(settings["theme"], "Dracula");
    assert_eq!(settings["mcpServers"]["other"]["command"], "other");
    assert!(settings.get("version").is_none());
    assert_eq!(
        settings["hooks"]["BeforeTool"],
        json!([
            {"matcher": "write_file", "hooks": [{"type": "command", "command": "audit"}]},
            {"matcher": "^run_shell_command$", "hooks": [{"type": "command",
                "name": "justless-before-command",
                "command": "justless hook-gemini before-command --global", "timeout": 5000}]},
            {"matcher": "^read_file$", "hooks": [{"type": "command",
                "name": "justless-before-read",
                "command": "justless hook-gemini before-read --global", "timeout": 5000}]},
        ])
    );
    assert_eq!(
        settings["hooks"]["AfterTool"],
        json!([
            {"matcher": "^(write_file|replace)$", "hooks": [{"type": "command",
                "name": "justless-after-edit",
                "command": "justless hook-gemini after-edit --global", "timeout": 5000}]},
        ])
    );
    assert_eq!(
        settings["hooks"]["SessionStart"],
        json!([{"hooks": [{"type": "command", "name": "justless-session-start",
            "command": "justless hook-gemini session-start --global", "timeout": 60000}]}])
    );
    let again = lab.run(&lab.base, &words("init --global --agent gemini"));
    has(&again, "already has the global Gemini CLI hooks");
    assert_eq!(fs::read_to_string(&gemini).unwrap(), installed);

    // Each call is served in the project of `cwd` joined with the call's `dir_path`.
    let ask = |mode: &str, input: &Value, env: &[(&str, &str)]| {
        lab.hook(&lab.base, &["hook-gemini", mode, "--global"], input, env)
    };
    let before =
        |cwd: &Path, args: Value| rewritten(&ask("before-command", &gemini_shell(cwd, args), &[]));
    let command = |command: &str| json!({"command": command});
    let wrapped = Some("justless run --hook -- cargo test".to_owned());
    let src = plain.join("src");
    let answer = ask(
        "before-command",
        &gemini_shell(
            &plain,
            json!({"command": "cargo test", "description": "test"}),
        ),
        &[],
    );
    assert_eq!(
        serde_json::from_str::<Value>(&answer).unwrap(),
        json!({"hookSpecificOutput": {"hookEventName": "BeforeTool", "tool_input": {
            "command": "justless run --hook -- cargo test", "description": "test"}}})
    );
    assert_eq!(
        before(&plain, json!({"command": "cargo test", "dir_path": "src"})),
        wrapped
    );
    assert_eq!(
        before(
            &loose,
            json!({"command": "cargo test", "dir_path": "../plain/src"})
        ),
        None
    );
    assert_eq!(
        before(
            &lab.base,
            json!({"command": "cargo test", "dir_path": "plain/src"})
        ),
        wrapped
    );
    assert_eq!(
        before(&opted, json!({"command": "cargo test", "dir_path": src})),
        wrapped
    );
    assert_eq!(
        before(&plain, json!({"command": "cargo test", "dir_path": opted})),
        None
    );
    // Gemini CLI checks its policy against the rewrite, so a list is wrapped in place.
    assert_eq!(
        before(&plain, command("cargo test && git push")).as_deref(),
        Some("justless run --hook -- cargo test && git push")
    );
    let background = json!({"command": "cargo test", "is_background": true});
    assert_eq!(before(&plain, background), None);
    // Every reason to leave the same call alone: opted out, unreadable settings,
    // the project's own Gemini CLI hooks, the home folder, no project, and the
    // folders of Gemini CLI and Antigravity CLI.
    for cwd in [&opted, &broken, &own, &lab.home, &loose, &chats, &agy] {
        let input = gemini_shell(cwd, command("cargo test"));
        let answer = ask("before-command", &input, &[]);
        assert_eq!(answer.trim(), "{}", "{}", cwd.display());
    }
    let off = [("JUSTLESS_DISABLE", "1")];
    let input = gemini_shell(&plain, command("cargo test"));
    assert_eq!(ask("before-command", &input, &off).trim(), "{}");

    let start = |cwd: &Path| -> Value {
        let input = json!({"hook_event_name": "SessionStart", "source": "startup", "cwd": cwd});
        serde_json::from_str(&ask("session-start", &input, &[])).unwrap()
    };
    assert_eq!(start(&opted), json!({}));
    assert_eq!(start(&opted.join("gone")), json!({}));
    assert!(!opted.join(".justless").exists());
    assert_eq!(start(&own), json!({}));
    assert_eq!(start(&plain), json!({}));
    assert!(plain.join(".justless/index.json").is_file());
    run_id(&lab, &plain, "true");
    let context = start(&plain);
    assert_eq!(
        context["hookSpecificOutput"]["hookEventName"],
        "SessionStart"
    );
    let text = context["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap_or_default();
    assert!(
        text.ends_with(" resume` lists earlier runs and reads."),
        "{context}"
    );
    let other = json!({"hook_event_name": "BeforeTool", "cwd": plain});
    let answer = ask("session-start", &other, &[]);
    assert_eq!(answer.trim(), "{}");

    // A folder the agent removed is served from the nearest folder above it, but a
    // command that would run in it stays as written.
    let fresh = lab.project("fresh", "");
    assert_eq!(start(&fresh.join("build/gone")), json!({}));
    assert!(fresh.join(".justless/index.json").is_file());
    let gone = plain.join("gone");
    assert_eq!(
        before(&gone, json!({"command": "cargo test", "dir_path": src})),
        wrapped
    );
    assert_eq!(before(&gone, command("cargo test")), None);

    // Doctor reads the user file as setup does, and changes nothing.
    let user = tree(&lab.home.join(".gemini"));
    let doctor =
        |cwd: &Path| String::from_utf8(lab.output(cwd, &["doctor"], None, &[]).stdout).unwrap();
    let report = doctor(&plain);
    has(&report, "Global hooks for Gemini CLI: 4 handlers in ");
    has(&report, "The global Gemini CLI hooks serve this project");
    has(&report, "✓ Hooks: the global Gemini CLI hooks in ");
    has(&doctor(&own), "own Gemini CLI hooks take precedence");
    has(&doctor(&opted), "sets global_hooks = false");
    assert_eq!(tree(&lab.home.join(".gemini")), user);

    // A file nobody edited since is restored byte for byte.
    let dry = lab.run(&lab.base, &words("init --remove --global --dry-run"));
    has(&dry, "settings.json: remove 4 hooks");
    assert_eq!(fs::read_to_string(&gemini).unwrap(), installed);
    lab.run(&lab.base, &words("init --remove --global"));
    assert_eq!(fs::read_to_string(&gemini).unwrap(), original);

    // A file that lacks a hook this version writes is stale, and one setup cannot
    // read is broken.
    lab.run(&lab.base, &words("init --global --agent gemini"));
    let valid = fs::read_to_string(&gemini).unwrap();
    let mut stale: Value = serde_json::from_str(&valid).unwrap();
    stale["hooks"]
        .as_object_mut()
        .unwrap()
        .remove("SessionStart");
    fs::write(&gemini, serde_json::to_string_pretty(&stale).unwrap()).unwrap();
    let report = doctor(&plain);
    has(&report, "lacks global Gemini CLI hooks this version adds");
    has(&report, "justless init --global --agent gemini");
    fs::write(&gemini, valid.replace("\"Dracula\"", "\"Dracula\",,")).unwrap();
    let report = doctor(&plain);
    has(
        &report,
        "Global hooks for Gemini CLI: setup cannot read or update ",
    );
    has(&report, "not valid JSON");
    lacks(&report, "The global Gemini CLI hooks serve this project");
    fs::write(&gemini, &valid).unwrap();
    lacks(&doctor(&plain), "lacks global Gemini CLI hooks");

    // Gemini CLI rewrites its settings, so in an edited file only the handlers with
    // --global go, and another Justless handler there is reported.
    lab.run(&lab.base, &words("init --global --agent gemini"));
    let mut edited: Value = serde_json::from_str(&fs::read_to_string(&gemini).unwrap()).unwrap();
    edited["theme"] = json!("Light");
    let mine = json!({"matcher": "^run_shell_command$", "hooks": [
        {"type": "command", "command": "justless hook-gemini before-command"},
        {"type": "command", "command": "my-guard"},
    ]});
    edited["hooks"]["BeforeTool"]
        .as_array_mut()
        .unwrap()
        .push(mine.clone());
    fs::write(&gemini, serde_json::to_string_pretty(&edited).unwrap()).unwrap();
    has(
        &doctor(&plain),
        "runs 1 Justless hook without --global as well as the global ones",
    );
    lab.run(&lab.base, &words("init --remove --global --agent gemini"));
    let left: Value = serde_json::from_str(&fs::read_to_string(&gemini).unwrap()).unwrap();
    assert_eq!(
        left,
        json!({"theme": "Light", "mcpServers": {"other": {"command": "other"}}, "hooks": {
            "BeforeTool": [
                {"matcher": "write_file", "hooks": [{"type": "command", "command": "audit"}]},
                mine,
            ],
        }})
    );
}

#[test]
fn global_setup_finds_gemini_cli_apart_from_antigravity_cli_in_the_gemini_folder() {
    let lab = Lab::new();
    // Antigravity CLI keeps its hooks in ~/.gemini/config, inside Gemini CLI's folder.
    let agy = lab.home.join(".gemini/config/hooks.json");
    let gemini = lab.home.join(".gemini/settings.json");
    fs::create_dir_all(agy.parent().unwrap()).unwrap();
    fs::create_dir_all(lab.home.join(".gemini/antigravity-cli")).unwrap();
    let dry = lab.run(&lab.base, &words("init --global --dry-run"));
    has(&dry, &format!("[create] {}\n", agy.display()));
    lacks(&dry, "settings.json");
    let setup = lab.run(&lab.base, &["init", "--global"]);
    has(&setup, &format!("Updated {}", agy.display()));
    lacks(&setup, "settings.json");
    assert!(agy.is_file() && !gemini.exists());
    // Named, Gemini CLI is always set up, and its file created.
    let setup = lab.run(&lab.base, &words("init --global --agent gemini"));
    has(&setup, &format!("Updated {}", gemini.display()));
    let created: Value = serde_json::from_str(&fs::read_to_string(&gemini).unwrap()).unwrap();
    assert_eq!(
        created["hooks"]["BeforeTool"][0]["hooks"][0]["command"],
        "justless hook-gemini before-command --global"
    );
    // Removal deletes both files setup created and keeps the folders it found.
    let dry = lab.run(&lab.base, &words("init --remove --global --dry-run"));
    has(
        &dry,
        "settings.json: remove 4 hooks and delete the file, which held nothing else",
    );
    has(&dry, "hooks.json: remove 7 hooks and delete the file");
    lab.run(&lab.base, &words("init --remove --global"));
    assert!(!agy.exists() && !gemini.exists());
    assert!(agy.parent().unwrap().is_dir());

    // Gemini CLI's settings file shows Gemini CLI is there too.
    fs::write(&gemini, "{\"theme\": \"Dracula\"}\n").unwrap();
    let dry = lab.run(&lab.base, &words("init --global --dry-run"));
    has(&dry, &format!("[create] {}\n", agy.display()));
    has(&dry, &format!("[update] {}\n", gemini.display()));
    lab.run(&lab.base, &["init", "--global"]);
    let settings: Value = serde_json::from_str(&fs::read_to_string(&gemini).unwrap()).unwrap();
    assert_eq!(settings["theme"], "Dracula");
    has(
        &settings.to_string(),
        "justless hook-gemini session-start --global",
    );

    // So does its folder of per-project chats, and a Cursor folder shows Cursor.
    let other = Lab::new();
    fs::create_dir_all(other.home.join(".gemini/tmp/project")).unwrap();
    fs::create_dir_all(other.home.join(".cursor")).unwrap();
    let dry = other.run(&other.base, &words("init --global --dry-run"));
    let gemini = other.home.join(".gemini/settings.json");
    has(&dry, &format!("[create] {}\n", gemini.display()));
    let cursor = other.home.join(".cursor/hooks.json");
    has(&dry, &format!("[create] {}\n", cursor.display()));
    lacks(&dry, "config/hooks.json");
    // Without any client folder, setup names the clients it can set up.
    let empty = Lab::new();
    let output = empty.output(&empty.base, &["init", "--global"], None, &[]);
    assert!(!output.status.success());
    has(
        &text(&output.stderr),
        "--agent cursor, --agent gemini, --agent opencode or --agent windsurf",
    );
    // Named there, both clients get ~/.gemini from setup, and removal takes the
    // files and the folders it created back.
    let both = words("init --global --agent agy --agent gemini");
    empty.run(&empty.base, &both);
    assert!(empty.home.join(".gemini/config/hooks.json").is_file());
    assert!(empty.home.join(".gemini/settings.json").is_file());
    let removed = empty.run(&empty.base, &words("init --remove --global"));
    has(&removed, ".gemini/config/: removed the empty directory");
    has(&removed, ".gemini/: removed the empty directory");
    assert!(!empty.home.join(".gemini").exists());
}

#[test]
fn cursor_and_gemini_hooks_started_in_a_removed_folder_still_answer() {
    let lab = Lab::new();
    let plain = lab.project("plain", "");
    let opted = lab.project("opted", "global_hooks = false\n");
    let local = lab.project("local", "");
    lab.run(&local, &words("init --hooks --agent cursor --agent gemini"));
    lab.run(
        &lab.base,
        &words("init --global --agent cursor --agent gemini"),
    );
    let wrapped = Some("justless run --hook -- cargo test".to_owned());
    // Each hook starts in a folder that is removed before it runs, as when an
    // agent deletes the folder its shell is in.
    let ask = |removed: &Path, args: &[&str], input: &Value| {
        let hook = lab.output_in_removed(removed, args, Some(input));
        assert!(hook.status.success(), "{args:?}: {}", text(&hook.stderr));
        text(&hook.stdout)
    };
    let removed = plain.join("build/tmp");
    let src = plain.join("src");
    let shell = |cwd: &Path, directory: Option<&Path>| {
        [
            ("hook-cursor", cursor_shell(cwd, directory, "cargo test")),
            ("hook-gemini", {
                let mut args = json!({"command": "cargo test"});
                if let Some(directory) = directory {
                    args["dir_path"] = json!(directory);
                }
                gemini_shell(cwd, args)
            }),
        ]
    };

    // The global hooks find the project from the call's folder.
    for (client, input) in shell(&plain, Some(&src)) {
        let answer = ask(&removed, &[client, "before-command", "--global"], &input);
        assert_eq!(rewritten(&answer), wrapped, "{client}: {answer}");
    }
    for (client, input) in shell(&opted, None).into_iter().chain(shell(&removed, None)) {
        let answer = ask(&removed, &[client, "before-command", "--global"], &input);
        assert_eq!(answer.trim(), "{}", "{client}: {input}");
    }
    let fresh = lab.project("fresh", "");
    let start = json!({"hook_event_name": "sessionStart", "workspace_roots": [fresh]});
    let answer = ask(
        &removed,
        &["hook-cursor", "session-start", "--global"],
        &start,
    );
    assert_eq!(answer.trim(), "{}");
    assert!(fresh.join(".justless/index.json").is_file());
    let other = lab.project("other", "");
    let start = json!({"hook_event_name": "SessionStart", "source": "startup", "cwd": other});
    let answer = ask(
        &removed,
        &["hook-gemini", "session-start", "--global"],
        &start,
    );
    assert_eq!(answer.trim(), "{}");
    assert!(other.join(".justless/index.json").is_file());

    // A project hook started there finds the project from the call's folder too,
    // and leaves a command that would run in the removed folder as written.
    let removed = local.join("build/tmp");
    for (client, input) in shell(&local, Some(&local.join("src"))) {
        let answer = ask(&removed, &[client, "before-command"], &input);
        assert_eq!(rewritten(&answer), wrapped, "{client}: {answer}");
    }
    for (client, input) in shell(&removed, None) {
        let answer = ask(&removed, &[client, "before-command"], &input);
        assert_eq!(answer.trim(), "{}", "{client}: {input}");
    }
}

#[test]
fn global_gemini_respects_gemini_cli_home() {
    let lab = Lab::new();
    let gemini_home = lab.base.join("custom-gemini-home");
    let gemini = gemini_home.join(".gemini/settings.json");
    fs::create_dir_all(gemini.parent().unwrap()).unwrap();
    let original = "{\"theme\": \"Dracula\"}\n";
    fs::write(&gemini, original).unwrap();
    let plain = lab.project("plain", "");
    let inside = project_in(&gemini_home.join(".gemini/tmp/p"));
    let env = [("GEMINI_CLI_HOME", gemini_home.to_str().unwrap())];

    // Auto-detection picks up `$GEMINI_CLI_HOME/.gemini/settings.json`, not `~/.gemini`.
    let setup = lab.output(&lab.base, &["init", "--global"], None, &env);
    assert!(setup.status.success(), "{}", text(&setup.stderr));
    has(
        &text(&setup.stdout),
        &format!("Updated {}", gemini.display()),
    );
    assert!(!lab.home.join(".gemini/settings.json").exists());

    // Doctor reports the global Gemini CLI hooks under `$GEMINI_CLI_HOME`.
    let report = lab.output(&plain, &["doctor"], None, &env);
    has(
        &text(&report.stdout),
        "Global hooks for Gemini CLI: 4 handlers in ",
    );
    has(&text(&report.stdout), &gemini.display().to_string());

    // Projects inside `$GEMINI_CLI_HOME/.gemini` are treated as client config, never served.
    let answer = lab.hook(
        &lab.base,
        &["hook-gemini", "before-command", "--global"],
        &gemini_shell(&inside, json!({"command": "cargo test"})),
        &env,
    );
    assert_eq!(answer.trim(), "{}", "{answer}");

    // Removal restores `$GEMINI_CLI_HOME/.gemini/settings.json` byte for byte.
    let removed = lab.output(&lab.base, &["init", "--remove", "--global"], None, &env);
    assert!(removed.status.success(), "{}", text(&removed.stderr));
    assert_eq!(fs::read_to_string(&gemini).unwrap(), original);
}

#[test]
fn global_gemini_ignores_gemini_config_dir_and_removes_hooks_set_up_there_before() {
    let lab = Lab::new();
    let original = "{\"theme\": \"Dracula\"}\n";
    let earlier = lab.base.join("earlier-gemini");
    let earlier_file = earlier.join("settings.json");
    fs::create_dir_all(&earlier).unwrap();
    fs::write(&earlier_file, original).unwrap();
    let gemini_home = lab.base.join("gemini-home");
    let gemini = gemini_home.join(".gemini/settings.json");
    fs::create_dir_all(gemini.parent().unwrap()).unwrap();
    fs::write(&gemini, original).unwrap();

    // An earlier setup wrote Gemini CLI's hooks into `GEMINI_CONFIG_DIR`, as the
    // test override still can.
    let before = [("JUSTLESS_TEST_GEMINI_CONFIG_DIR", earlier.to_str().unwrap())];
    let setup = lab.output(
        &lab.base,
        &["init", "--global", "--agent", "gemini"],
        None,
        &before,
    );
    assert!(setup.status.success(), "{}", text(&setup.stderr));
    assert_ne!(fs::read_to_string(&earlier_file).unwrap(), original);

    // Gemini CLI reads `GEMINI_CLI_HOME`, so setup now writes there.
    let env = [
        ("GEMINI_CONFIG_DIR", earlier.to_str().unwrap()),
        ("GEMINI_CLI_HOME", gemini_home.to_str().unwrap()),
    ];
    let setup = lab.output(
        &lab.base,
        &["init", "--global", "--agent", "gemini"],
        None,
        &env,
    );
    assert!(setup.status.success(), "{}", text(&setup.stderr));
    has(
        &text(&setup.stdout),
        &format!("Updated {}", gemini.display()),
    );
    assert_ne!(fs::read_to_string(&gemini).unwrap(), original);

    // The global hooks still leave a project in that folder alone, as
    // `doctor --fix` does.
    let inside = project_in(&earlier.join("proj"));
    let answer = lab.hook(
        &lab.base,
        &["hook-gemini", "before-command", "--global"],
        &gemini_shell(&inside, json!({"command": "cargo test"})),
        &env,
    );
    assert_eq!(answer.trim(), "{}", "{answer}");

    // Removal restores both files byte for byte, the earlier one from the record.
    let removed = lab.output(&lab.base, &["init", "--remove", "--global"], None, &env);
    assert!(removed.status.success(), "{}", text(&removed.stderr));
    assert_eq!(fs::read_to_string(&gemini).unwrap(), original);
    assert_eq!(fs::read_to_string(&earlier_file).unwrap(), original);

    // A `settings.json` there that no setup wrote is not Justless's to change.
    let foreign = r#"{"hooks": {"BeforeTool": [{"hooks": [{"type": "command", "command": "justless hook-gemini before-command --global"}]}]}}"#;
    fs::write(&earlier_file, foreign).unwrap();
    let removed = lab.output(&lab.base, &["init", "--remove", "--global"], None, &env);
    assert!(removed.status.success(), "{}", text(&removed.stderr));
    assert_eq!(fs::read_to_string(&earlier_file).unwrap(), foreign);
}

#[cfg(unix)]
#[test]
fn global_gemini_removal_cleans_a_file_reached_through_both_variables_once() {
    let lab = Lab::new();
    let gemini_home = lab.base.join("gemini-home");
    fs::create_dir_all(gemini_home.join(".gemini")).unwrap();
    let alias = lab.base.join("alias");
    std::os::unix::fs::symlink(gemini_home.join(".gemini"), &alias).unwrap();

    // An earlier setup wrote through the link that `GEMINI_CONFIG_DIR` names.
    let before = [("JUSTLESS_TEST_GEMINI_CONFIG_DIR", alias.to_str().unwrap())];
    let setup = lab.output(
        &lab.base,
        &["init", "--global", "--agent", "gemini"],
        None,
        &before,
    );
    assert!(setup.status.success(), "{}", text(&setup.stderr));
    let gemini = gemini_home.join(".gemini/settings.json");
    assert!(gemini.is_file());

    let env = [
        ("GEMINI_CONFIG_DIR", alias.to_str().unwrap()),
        ("GEMINI_CLI_HOME", gemini_home.to_str().unwrap()),
    ];
    let removed = lab.output(&lab.base, &["init", "--remove", "--global"], None, &env);
    assert!(removed.status.success(), "{}", text(&removed.stderr));
    assert!(!gemini.exists());
    let again = lab.output(&lab.base, &["init", "--remove", "--global"], None, &env);
    assert!(again.status.success(), "{}", text(&again.stderr));
}

#[test]
fn cursor_hooks_resolve_relative_working_directory() {
    let lab = Lab::new();
    let plain = lab.project("plain", "");
    let nested = plain.join("sub/nested");
    fs::create_dir_all(&nested).unwrap();
    let loose = lab.base.join("loose");
    fs::create_dir_all(&loose).unwrap();
    lab.run(&lab.base, &words("init --global --agent cursor"));

    let wrapped = Some("justless run --hook -- cargo test".to_owned());
    let answer = lab.hook(
        &lab.base,
        &["hook-cursor", "before-command", "--global"],
        &cursor_shell(&plain, Some(Path::new("src")), "cargo test"),
        &[],
    );
    assert_eq!(rewritten(&answer), wrapped, "{answer}");

    // Relative working_directory under a subdirectory cwd resolves against cwd.
    let answer = lab.hook(
        &lab.base,
        &["hook-cursor", "before-command", "--global"],
        &cursor_shell(&plain.join("sub"), Some(Path::new("nested")), "cargo test"),
        &[],
    );
    assert_eq!(rewritten(&answer), wrapped, "{answer}");

    // Parent traversal in working_directory is still rejected.
    let answer = lab.hook(
        &lab.base,
        &["hook-cursor", "before-command", "--global"],
        &cursor_shell(&loose, Some(Path::new("../plain/src")), "cargo test"),
        &[],
    );
    assert_eq!(answer.trim(), "{}", "{answer}");
}

#[cfg(unix)]
#[test]
fn doctor_skips_global_hook_files_that_are_named_pipes() {
    let lab = Lab::new();
    let plain = lab.project("plain", "");
    let mkfifo = |path: &Path| {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let _ = fs::remove_file(path);
        assert!(
            Command::new("mkfifo").arg(path).status().unwrap().success(),
            "mkfifo {}",
            path.display()
        );
    };
    mkfifo(&lab.home.join(".cursor/hooks.json"));
    mkfifo(&lab.home.join(".gemini/settings.json"));
    mkfifo(&lab.home.join(".local/state/justless/global-setup.json"));

    let mut command = lab.command(&plain, &["doctor"], &[]);
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if child.try_wait().unwrap().is_some() {
            let output = child.wait_with_output().unwrap();
            assert!(output.status.code().is_some(), "{}", text(&output.stderr));
            return;
        }
        if Instant::now() > deadline {
            child.kill().ok();
            child.wait().ok();
            panic!("doctor blocked on a named pipe in user hook settings");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(unix)]
#[test]
fn doctor_does_not_block_on_project_state_or_registry_fifos() {
    let lab = Lab::new();
    let plain = lab.project("plain", "");
    let mkfifo = |path: &Path| {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let _ = fs::remove_file(path);
        assert!(
            Command::new("mkfifo").arg(path).status().unwrap().success(),
            "mkfifo {}",
            path.display()
        );
    };
    mkfifo(&lab.home.join(".local/state/justless/projects.json"));
    mkfifo(&plain.join(".justless/activity.json"));
    mkfifo(&plain.join(".justless/runs/r1/record.json"));
    mkfifo(&plain.join(".claude/settings.json"));
    mkfifo(&plain.join("CLAUDE.md"));
    mkfifo(&plain.join("Cargo.toml"));

    let mut command = lab.command(&plain, &["doctor"], &[]);
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if child.try_wait().unwrap().is_some() {
            let output = child.wait_with_output().unwrap();
            assert!(output.status.code().is_some(), "{}", text(&output.stderr));
            return;
        }
        if Instant::now() > deadline {
            child.kill().ok();
            child.wait().ok();
            panic!("doctor blocked on a named pipe in project state or registry");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn global_opencode_plugin_serves_projects_once_and_removes_cleanly() {
    let lab = Lab::new();
    let plain = lab.project("plain", "");
    let opted = lab.project("opted", "global_hooks = false\n");
    let local = lab.project("local", "");
    let unmarked = lab.base.join("unmarked");
    fs::create_dir_all(&unmarked).unwrap();

    // Project-local OpenCode plugin in `local`.
    lab.run(&local, &words("init --hooks --agent opencode"));
    let local_plugin = local.join(".opencode/plugins/justless.js");
    assert!(local_plugin.is_file());
    let local_text = fs::read_to_string(&local_plugin).unwrap();
    assert!(local_text.contains("const GLOBAL = false;"));

    // Dry-run previews the global plugin without creating it.
    let global_plugin = lab.home.join(".config/opencode/plugins/justless.js");
    let preview = lab.run(
        &lab.base,
        &words("init --global --dry-run --agent opencode"),
    );
    has(&preview, "[create]");
    has(&preview, "plugins/justless.js");
    assert!(!global_plugin.exists());

    // Installing global OpenCode plugin writes `~/.config/opencode/plugins/justless.js`.
    let installed = lab.run(&lab.base, &words("init --global --agent opencode"));
    has(&installed, "Updated");
    assert!(global_plugin.is_file());
    let global_text = fs::read_to_string(&global_plugin).unwrap();
    assert!(global_text.starts_with("// Managed by Justless. OpenCode global plugin."));
    assert!(global_text.contains("const GLOBAL = true;"));

    // Running again is a no-op.
    let again = lab.run(&lab.base, &words("init --global --agent opencode"));
    has(&again, "already has the global OpenCode hooks");

    // `hook-opencode check --global` serves marked projects, skips home, unmarked,
    // opted-out projects, and projects that already have a local OpenCode plugin.
    let parse = |raw: String| serde_json::from_str::<Value>(&raw).unwrap();
    assert_eq!(
        parse(lab.hook(
            &lab.base,
            &["hook-opencode", "check", "--global"],
            &json!({"cwd": plain}),
            &[],
        )),
        json!({"active": true})
    );
    for skipped in [&lab.home, &unmarked, &opted, &local] {
        assert_eq!(
            parse(lab.hook(
                &lab.base,
                &["hook-opencode", "check", "--global"],
                &json!({"cwd": skipped}),
                &[],
            )),
            json!({}),
            "expected global OpenCode hook to skip {}",
            skipped.display()
        );
    }

    // `doctor` reports the global OpenCode plugin serving `plain`.
    let report = String::from_utf8(lab.output(&plain, &["doctor"], None, &[]).stdout).unwrap();
    has(&report, "Global hooks for OpenCode: plugin in");
    has(&report, "The global OpenCode hooks serve this project");

    // Removing deletes the global plugin and empty directories setup created.
    let removed = lab.run(&lab.base, &words("init --remove --global --agent opencode"));
    has(&removed, "Removed the global Justless hooks:");
    assert!(!global_plugin.exists());
    assert!(!lab.home.join(".config/opencode/plugins").exists());

    // A user-authored plugin is never overwritten or deleted, and `doctor` flags
    // it with a manual fix even when its body does not mention `justless`.
    fs::create_dir_all(global_plugin.parent().unwrap()).unwrap();
    fs::write(
        &global_plugin,
        "// custom plugin\nexport default { id: 'mine', setup() {} };\n",
    )
    .unwrap();
    let custom_report =
        String::from_utf8(lab.output(&plain, &["doctor"], None, &[]).stdout).unwrap();
    has(
        &custom_report,
        "Global hooks for OpenCode: setup cannot read or update ",
    );
    has(&custom_report, "Move or remove the custom plugin at");
    lacks(
        &custom_report,
        "The global OpenCode hooks serve this project",
    );
    let refused = lab.output(
        &lab.base,
        &words("init --global --agent opencode"),
        None,
        &[],
    );
    assert!(!refused.status.success());
    has(&text(&refused.stderr), "existing plugin at");
    let remove_custom = lab.run(&lab.base, &words("init --remove --global --agent opencode"));
    has(&remove_custom, "No global Justless hooks to remove.");
    assert!(global_plugin.is_file());

    // A managed project plugin copied into the global path is reported with a fix
    // command, and an outdated global plugin is reported as stale.
    fs::write(&global_plugin, &local_text).unwrap();
    let plain_report =
        String::from_utf8(lab.output(&plain, &["doctor"], None, &[]).stdout).unwrap();
    has(
        &plain_report,
        "is a project plugin rather than the global one",
    );
    has(&plain_report, "justless init --global --agent opencode");
    fs::write(
        &global_plugin,
        format!("{global_text}\n// older version marker\n"),
    )
    .unwrap();
    let stale_report =
        String::from_utf8(lab.output(&plain, &["doctor"], None, &[]).stdout).unwrap();
    has(&stale_report, "is from another version of Justless");
    has(&stale_report, "justless init --global --agent opencode");

    // A symlinked global plugin is refused by setup, so `doctor` flags it with a
    // manual fix rather than claiming it is ready or fixable by `init --global`.
    #[cfg(unix)]
    {
        fs::remove_file(&global_plugin).unwrap();
        let target = lab.base.join("linked-opencode.js");
        fs::write(&target, &global_text).unwrap();
        std::os::unix::fs::symlink(&target, &global_plugin).unwrap();
        let link_report =
            String::from_utf8(lab.output(&plain, &["doctor"], None, &[]).stdout).unwrap();
        has(
            &link_report,
            "Global hooks for OpenCode: setup cannot read or update ",
        );
        has(&link_report, "Replace the link at");
        let link_refused = lab.output(
            &lab.base,
            &words("init --global --agent opencode"),
            None,
            &[],
        );
        assert!(!link_refused.status.success());
    }
}

#[test]
fn mcp_install_global_supports_claude_cursor_codex_and_gemini() {
    let lab = Lab::new();
    let project = lab.project("app", "");

    // Seed existing user configs with unrelated keys & comments to verify preservation.
    let claude_cfg = lab.home.join(".claude/.claude.json");
    let cursor_cfg = lab.home.join(".cursor/mcp.json");
    let codex_cfg = lab.home.join(".codex/config.toml");
    let gemini_cfg = lab.home.join(".gemini/settings.json");
    for path in [&claude_cfg, &cursor_cfg, &codex_cfg, &gemini_cfg] {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
    }
    fs::write(
        &claude_cfg,
        r#"{"numStartups":7,"mcpServers":{"other":{"command":"other-claude"}}}"#,
    )
    .unwrap();
    fs::write(
        &cursor_cfg,
        r#"{"extra":true,"mcpServers":{"other":{"command":"other-cursor"}}}"#,
    )
    .unwrap();
    let codex_before = "# User Codex config\nmodel = \"gpt-5\"\n\n[mcp_servers.other]\ncommand = \"other-codex\"\nargs = [\"serve\"]\n";
    fs::write(&codex_cfg, codex_before).unwrap();
    fs::write(
        &gemini_cfg,
        r#"{"theme":"Dark","mcpServers":{"other":{"command":"other-gemini"}}}"#,
    )
    .unwrap();

    // 1. Install all four with `--global` (CLAUDE_CONFIG_DIR points to lab.home/.claude).
    let out = lab.run(
        &project,
        &words("mcp --install claude cursor codex gemini --global"),
    );
    assert_eq!(out.matches("added justless").count(), 4, "{out}");
    assert!(
        !project.join(".justless").exists(),
        "--global MCP install must not create project .justless/"
    );
    for local in [
        ".mcp.json",
        ".cursor/mcp.json",
        ".codex/config.toml",
        ".gemini/settings.json",
    ] {
        assert!(!project.join(local).exists(), "unexpected local {local}");
    }

    let read_json =
        |p: &Path| -> Value { serde_json::from_str(&fs::read_to_string(p).unwrap()).unwrap() };
    let claude = read_json(&claude_cfg);
    assert_eq!(claude["numStartups"], 7);
    assert_eq!(claude["mcpServers"]["other"]["command"], "other-claude");
    assert_eq!(
        claude["mcpServers"]["justless"],
        json!({"command": "justless", "args": ["mcp"]})
    );

    let cursor = read_json(&cursor_cfg);
    assert_eq!(cursor["extra"], true);
    assert_eq!(cursor["mcpServers"]["other"]["command"], "other-cursor");
    assert_eq!(
        cursor["mcpServers"]["justless"],
        json!({"type": "stdio", "command": "justless", "args": ["mcp", "--root", "${workspaceFolder}"]})
    );

    let codex = fs::read_to_string(&codex_cfg).unwrap();
    starts(&codex, codex_before);
    has(
        &codex,
        "[mcp_servers.justless]\ncommand = \"justless\"\nargs = [\"mcp\"]\n",
    );

    let gemini = read_json(&gemini_cfg);
    assert_eq!(gemini["theme"], "Dark");
    assert_eq!(gemini["mcpServers"]["other"]["command"], "other-gemini");
    assert_eq!(
        gemini["mcpServers"]["justless"],
        json!({"command": "justless", "args": ["mcp"]})
    );

    // 2. Second install is idempotent.
    let again = lab.run(
        &project,
        &words("mcp --install claude cursor codex gemini --global"),
    );
    assert_eq!(
        again.matches("already lists justless").count(),
        4,
        "{again}"
    );

    // 3. `doctor` reports all four global MCP configs without errors.
    let doctor = String::from_utf8(lab.output(&project, &["doctor"], None, &[]).stdout).unwrap();
    for expected in [
        "Claude Code:",
        "Cursor:",
        "Codex:",
        "Gemini CLI:",
        ".claude.json",
        "mcp.json",
        "config.toml",
        "settings.json",
    ] {
        has(&doctor, expected);
    }

    // 4. Without `CLAUDE_CONFIG_DIR`, `claude --global` writes `~/.claude.json`.
    let mut cmd = lab.command(&project, &words("mcp --install claude --global"), &[]);
    cmd.env_remove("CLAUDE_CONFIG_DIR");
    let home_out = cmd.output().unwrap();
    assert!(home_out.status.success(), "{}", text(&home_out.stderr));
    let home_claude = lab.home.join(".claude.json");
    assert!(home_claude.is_file());
    assert_eq!(
        read_json(&home_claude)["mcpServers"]["justless"],
        json!({"command": "justless", "args": ["mcp"]})
    );

    // 5. `GEMINI_CLI_HOME` overrides Gemini's `--global` target cleanly.
    let gemini_alt = lab.base.join("gemini-alt-home");
    let alt_out = lab.output(
        &project,
        &words("mcp --install gemini --global"),
        None,
        &[("GEMINI_CLI_HOME", gemini_alt.to_str().unwrap())],
    );
    assert!(alt_out.status.success(), "{}", text(&alt_out.stderr));
    let alt_settings = gemini_alt.join(".gemini/settings.json");
    assert!(alt_settings.is_file());
    assert_eq!(
        read_json(&alt_settings)["mcpServers"]["justless"],
        json!({"command": "justless", "args": ["mcp"]})
    );

    // 6. Clients without user-level MCP support (e.g. `vscode`) still error clearly.
    let unsupported = lab.output(&project, &words("mcp --install vscode --global"), None, &[]);
    assert!(!unsupported.status.success());
    has(
        &text(&unsupported.stderr),
        "does not have a user-level MCP config supported by --global",
    );
}

#[test]
fn global_windsurf_hooks_serve_each_project_once_and_remove_cleanly() {
    let lab = Lab::new();
    let windsurf = lab.home.join(".codeium/windsurf/hooks.json");
    fs::create_dir_all(windsurf.parent().unwrap()).unwrap();
    let original = concat!(
        "{\n  \"hooks\": {\n",
        "    \"pre_run_command\": [{\"command\": \"my-guard\"}]\n  }\n}\n",
    );
    fs::write(&windsurf, original).unwrap();

    let plain = lab.project("plain", "");
    let opted = lab.project("opted", "global_hooks = false\n");
    let own = lab.project("own", "");
    lab.run(&own, &words("init --hooks --agent windsurf"));
    let loose = lab.base.join("loose");
    fs::create_dir_all(&loose).unwrap();
    let inside = project_in(&lab.home.join(".codeium/windsurf/proj"));

    let big: String = (0..700)
        .map(|i| format!("pub fn ws_fn_{i:03}(x: usize) -> usize {{ x + {i} }}\n"))
        .collect();
    for dir in [&plain, &opted, &own, &loose, &inside] {
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(dir.join("src/big.rs"), &big).unwrap();
    }

    // Auto-detection picks up `~/.codeium/windsurf` and merges hooks while keeping user entries.
    let dry = lab.run(&lab.base, &words("init --global --dry-run"));
    has(&dry, &format!("[update] {}\n", windsurf.display()));
    let setup = lab.run(&lab.base, &["init", "--global"]);
    has(&setup, &format!("Updated {}", windsurf.display()));
    let installed = fs::read_to_string(&windsurf).unwrap();
    let hooks: Value = serde_json::from_str(&installed).unwrap();
    assert_eq!(
        hooks["hooks"]["pre_run_command"],
        json!([{"command": "my-guard"}])
    );
    assert_eq!(
        hooks["hooks"]["pre_read_code"],
        json!([{"command": "justless hook-windsurf before-read --global", "show_output": true}])
    );
    assert_eq!(
        hooks["hooks"]["post_read_code"],
        json!([{"command": "justless hook-windsurf after-read --global", "show_output": false}])
    );
    assert_eq!(
        hooks["hooks"]["post_write_code"],
        json!([{"command": "justless hook-windsurf after-edit --global", "show_output": true}])
    );
    let again = lab.run(&lab.base, &words("init --global --agent windsurf"));
    has(&again, "already has the global Windsurf hooks");

    // Global `before-read` outlines large workspace file with exit code 2 + stderr,
    // and immediate exact retry exits 0.
    let read_payload = |file: &Path, traj: &str| {
        json!({
            "agent_action_name": "pre_read_code",
            "trajectory_id": traj,
            "tool_info": {"file_path": file}
        })
    };
    let first = lab.output(
        &lab.base,
        &["hook-windsurf", "before-read", "--global"],
        Some(&read_payload(&plain.join("src/big.rs"), "traj-1")),
        &[],
    );
    assert_eq!(first.status.code(), Some(2), "{}", text(&first.stderr));
    has(&text(&first.stderr), "Justless outline of src/big.rs");
    assert!(plain.join(".justless/windsurf-reads").is_dir());
    assert!(!lab.home.join(".justless").exists());

    let retry = lab.output(
        &lab.base,
        &["hook-windsurf", "before-read", "--global"],
        Some(&read_payload(&plain.join("src/big.rs"), "traj-1")),
        &[],
    );
    assert_eq!(retry.status.code(), Some(0), "{}", text(&retry.stderr));
    assert!(text(&retry.stderr).is_empty());

    // Opted-out, project-hooked, unmarked, and client-config directories exit 0 (no-op).
    for dir in [&opted, &own, &loose, &inside] {
        let out = lab.output(
            &lab.base,
            &["hook-windsurf", "before-read", "--global"],
            Some(&read_payload(&dir.join("src/big.rs"), "traj-skip")),
            &[],
        );
        assert_eq!(
            out.status.code(),
            Some(0),
            "expected global Windsurf hook to skip {}: {}",
            dir.display(),
            text(&out.stderr)
        );
        assert!(text(&out.stdout).is_empty() && text(&out.stderr).is_empty());
    }
    assert!(!opted.join(".justless").exists());
    assert!(!inside.join(".justless").exists());

    // `JUSTLESS_DISABLE=1` exits 0 with no output.
    let off = lab.output(
        &lab.base,
        &["hook-windsurf", "before-read", "--global"],
        Some(&read_payload(&plain.join("src/big.rs"), "traj-off")),
        &[("JUSTLESS_DISABLE", "1")],
    );
    assert_eq!(off.status.code(), Some(0));
    assert!(text(&off.stdout).is_empty() && text(&off.stderr).is_empty());

    // `doctor` reports global Windsurf hooks read-only.
    let user = tree(&lab.home.join(".codeium/windsurf"));
    let doctor =
        |cwd: &Path| String::from_utf8(lab.output(cwd, &["doctor"], None, &[]).stdout).unwrap();
    let report = doctor(&plain);
    has(&report, "Global hooks for Windsurf: 3 handlers in ");
    has(&report, "The global Windsurf hooks serve this project");
    has(&report, "✓ Hooks: the global Windsurf hooks in ");
    has(&doctor(&own), "own Windsurf hooks take precedence");
    has(&doctor(&opted), "sets global_hooks = false");
    assert_eq!(tree(&lab.home.join(".codeium/windsurf")), user);

    // Removal restores byte-for-byte.
    let dry_rm = lab.run(&lab.base, &words("init --remove --global --dry-run"));
    has(&dry_rm, "hooks.json: remove 3 hooks");
    lab.run(&lab.base, &words("init --remove --global --agent windsurf"));
    assert_eq!(fs::read_to_string(&windsurf).unwrap(), original);

    // `JUSTLESS_TEST_WINDSURF_CONFIG_DIR` overrides user directory and `outside()` protects it.
    let custom = lab.base.join("custom-windsurf");
    let env = [(
        "JUSTLESS_TEST_WINDSURF_CONFIG_DIR",
        custom.to_str().unwrap(),
    )];
    let custom_setup = lab.output(
        &lab.base,
        &["init", "--global", "--agent", "windsurf"],
        None,
        &env,
    );
    assert!(
        custom_setup.status.success(),
        "{}",
        text(&custom_setup.stderr)
    );
    assert!(custom.join("hooks.json").is_file());
    let custom_proj = project_in(&custom.join("nested-proj"));
    fs::create_dir_all(custom_proj.join("src")).unwrap();
    fs::write(custom_proj.join("src/big.rs"), &big).unwrap();
    let skipped_custom = lab.output(
        &lab.base,
        &["hook-windsurf", "before-read", "--global"],
        Some(&read_payload(&custom_proj.join("src/big.rs"), "traj-c")),
        &env,
    );
    assert_eq!(skipped_custom.status.code(), Some(0));
    assert!(!custom_proj.join(".justless").exists());
    let custom_rm = lab.output(
        &lab.base,
        &["init", "--remove", "--global", "--agent", "windsurf"],
        None,
        &env,
    );
    assert!(custom_rm.status.success(), "{}", text(&custom_rm.stderr));
    assert!(!custom.join("hooks.json").exists());
    assert!(custom_proj.is_dir());

    // A fresh Windsurf config dir created by setup is removed when empty.
    let fresh_ws = lab.base.join("fresh-windsurf");
    let fresh_env = [(
        "JUSTLESS_TEST_WINDSURF_CONFIG_DIR",
        fresh_ws.to_str().unwrap(),
    )];
    let created = lab.output(
        &lab.base,
        &["init", "--global", "--agent", "windsurf"],
        None,
        &fresh_env,
    );
    assert!(created.status.success(), "{}", text(&created.stderr));
    assert!(fresh_ws.join("hooks.json").is_file());
    let cleaned = lab.output(
        &lab.base,
        &["init", "--remove", "--global", "--agent", "windsurf"],
        None,
        &fresh_env,
    );
    assert!(cleaned.status.success(), "{}", text(&cleaned.stderr));
    assert!(!fresh_ws.exists());
}
