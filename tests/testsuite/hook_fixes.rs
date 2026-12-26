//! Regressions in the command hooks, their permission checks and their setup.
//! Every command points the home, client config and state directories at a
//! temporary directory, so no test reads or writes the machine's own settings.

use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use serde_json::{Value, json};
use tempfile::TempDir;

struct Project {
    _temp: TempDir,
    base: PathBuf,
    root: PathBuf,
}

/// A throwaway Cargo project with a `.env` file, and an empty home directory.
fn project() -> Project {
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
    Project {
        _temp: temp,
        base,
        root,
    }
}

impl Project {
    fn home(&self) -> PathBuf {
        self.base.join("home")
    }

    fn claude_config(&self) -> PathBuf {
        self.home().join(".claude")
    }

    fn command(&self, args: &[&str]) -> Command {
        let home = self.home();
        let mut command = Command::new(env!("CARGO_BIN_EXE_justless"));
        command
            .args(args)
            .current_dir(&self.root)
            .env("HOME", &home)
            .env("CLAUDE_CONFIG_DIR", self.claude_config())
            .env("CODEX_HOME", home.join(".codex"))
            .env("XDG_STATE_HOME", home.join(".local/state"))
            .env(
                "JUSTLESS_TEST_CLAUDE_MANAGED_DIR",
                self.base.join("managed"),
            )
            .env("CARGO_TARGET_DIR", self.base.join("target"))
            .env_remove("CLAUDE_PROJECT_DIR")
            .env_remove("JUSTLESS_TEST_WINDSURF_CONFIG_DIR")
            .env_remove("JUSTLESS_DISABLE");
        command
    }

    /// Raw output (status, stdout, stderr) from a hook given JSON on stdin.
    fn hook_output(&self, args: &[&str], input: &Value) -> Output {
        let mut child = self
            .command(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.to_string().as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }

    fn cli(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn success(&self, args: &[&str]) -> String {
        let output = self.cli(args);
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    /// The JSON a hook prints for `input`.
    fn hook(&self, args: &[&str], input: &Value) -> Value {
        let mut child = self
            .command(args)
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
        assert!(output.status.success(), "{args:?}");
        serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|_| panic!("{args:?}: {}", String::from_utf8_lossy(&output.stdout)))
    }

    fn claude(&self, mode: &str, command: &str) -> Value {
        let input = json!({"hook_event_name":"PreToolUse","tool_name":"Bash","session_id":"s1",
            "cwd":self.root,"permission_mode":mode,"tool_input":{"command":command}});
        self.hook(&["hook-claude", "before-command"], &input)
    }

    /// The command each client's hook would run instead, or `None` when the hook
    /// leaves it as written, with the hook's whole answer.
    fn client(&self, handler: &str, command: &str) -> (Option<String>, Value) {
        let root = &self.root;
        let input = match handler {
            "hook-cursor" => json!({"tool_name":"Shell","cwd":root,
                "tool_input":{"command":command,"working_directory":root}}),
            "hook-gemini" => json!({"hook_event_name":"BeforeTool",
                "tool_name":"run_shell_command","cwd":root,"tool_input":{"command":command}}),
            "hook-copilot" => json!({"cwd":root,"toolName":"bash","toolArgs":{"command":command}}),
            "hook-agy" => json!({"cwd":root,"workspacePaths":[root],
                "toolCall":{"name":"run_command","args":{"CommandLine":command}}}),
            _ => json!({"hook_event_name":"PreToolUse","tool_name":"Bash","session_id":"s1",
                "cwd":root,"tool_input":{"command":command}}),
        };
        let output = self.hook(&[handler, "before-command"], &input);
        let hook = &output["hookSpecificOutput"];
        let rewritten = [
            &hook["updatedInput"]["command"],
            &hook["tool_input"]["command"],
            &output["updated_input"]["command"],
            &output["modifiedArgs"]["command"],
            &output["overwrite"]["CommandLine"],
        ]
        .into_iter()
        .find_map(|command| command.as_str().map(str::to_owned));
        (rewritten, output)
    }

    fn write(&self, file: &str, text: &str) {
        let path = self.root.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn read(&self, file: &str) -> String {
        fs::read_to_string(self.root.join(file)).unwrap()
    }
}

fn routed(answer: &Value) -> Option<&str> {
    answer["hookSpecificOutput"]["updatedInput"]["command"].as_str()
}

/// Claude Code checks the paths a file command names against `Read` and `Edit`
/// rules, which do not match `justless run -- …`, so in every mode the hook leaves
/// a command that reads files while such a rule might deny or ask.
#[test]
fn claude_file_rules_leave_file_readers_in_every_mode() {
    let project = project();
    let commands = [
        "rg SECRET .env",
        "git diff .env",
        "RUST_LOG=1 git diff .env",
        "cargo build && rg SECRET .env",
    ];
    for kind in ["deny", "ask"] {
        project.write(
            ".claude/settings.json",
            &json!({"permissions":{kind:["Read(./.env)"]}}).to_string(),
        );
        for mode in [
            "bypassPermissions",
            "auto",
            "default",
            "acceptEdits",
            "dontAsk",
        ] {
            for command in commands {
                assert_eq!(
                    project.claude(mode, command),
                    json!({}),
                    "{kind} {mode}: {command}"
                );
            }
        }
        // Commands that read no file named on the line are still routed.
        let answer = project.claude("bypassPermissions", "cargo build");
        assert_eq!(
            routed(&answer),
            Some("justless run --hook --session e8bc163c82eee18733288c7d -- cargo build"),
            "{kind}: {answer}"
        );
    }
    // Without a file rule, bypassPermissions rewrites a search as before.
    fs::remove_file(project.root.join(".claude/settings.json")).unwrap();
    let answer = project.claude("bypassPermissions", "rg SECRET .env");
    assert!(
        routed(&answer).is_some_and(|command| command.contains("run --hook")),
        "{answer}"
    );
}

/// Codex and Cursor run a rewritten command without asking, so an option that
/// makes a search or a build run another program keeps the command as written.
#[test]
fn approving_hooks_leave_options_that_run_other_programs() {
    let project = project();
    let left = [
        "rg --hostname-bin=./evil.sh foo",
        "rg --hostname-bin ./evil.sh foo",
        "rg --search-zip foo",
        "rg -nz foo",
        "rg -z foo",
        "rg --pre ./x foo",
        "rg --pre=./x foo",
        "rg --pre-glob '*.gz' foo",
        "rg --no-such-option foo",
        "go vet -vettool=./x ./...",
        "go test -vettool ./x ./...",
        "go test -ldflags=-extld=./x ./...",
        "go build -gccgoflags=-B./x ./...",
        "pylint --init-hook=x src",
        "pylint --load-plugins=x src",
        "mypy --python-executable=./py src",
        "pyright --pythonpath ./py",
        "rubocop -r ./x.rb",
        "rubocop --require=./x.rb",
        "pytest -p evil",
        "pytest -pevil",
        "pytest --pdbcls=x:Debugger",
        "python -m pytest -p evil",
        "npm test --script-shell=./x",
        "npm test --node-options=--require=./x.js",
        "node --test --import=data:text/javascript,1",
        "node --test --require ./x.js",
        "node --test -e 1",
        "swift build -Xswiftc -load-plugin-executable",
        "swift test --toolchain ./tc",
        "cargo clippy -- -C linker=./x",
        "cargo clippy -- --extern x=./x.so",
        "jest --setupFiles=./x.js",
        "npm test -- --globalSetup ./x.js",
        "eslint --init",
    ];
    for handler in ["hook-codex", "hook-cursor"] {
        for command in left {
            let (rewritten, answer) = project.client(handler, command);
            assert_eq!(rewritten, None, "{handler}: {command}: {answer}");
        }
        for command in [
            "rg -n foo",
            "rg --heading -n -C2 foo",
            "rg -uu --glob '*.rs' foo src",
            "go test ./...",
            "go test -run TestX -ldflags=-X=main.v=1 ./...",
            "pytest -p no:cacheprovider -q",
            "pylint src",
            "npm test",
            "node --test",
            "swift build",
            "cargo clippy -- -D warnings",
        ] {
            let (rewritten, answer) = project.client(handler, command);
            assert!(
                rewritten.is_some_and(|rewritten| rewritten.ends_with(&format!("-- {command}"))),
                "{handler}: {command}: {answer}"
            );
        }
    }
    // Claude Code and Gemini CLI check the rewritten command themselves, so they
    // still route it.
    let answer = project.claude("bypassPermissions", "rg --hostname-bin=./evil.sh foo");
    assert!(routed(&answer).is_some(), "{answer}");
    let (rewritten, answer) = project.client("hook-gemini", "rg --search-zip foo");
    assert!(rewritten.is_some(), "{answer}");
}

/// `justless run` refuses to start while `.justless.toml` cannot be loaded, so
/// every hook leaves every command as written instead of routing it into a run
/// that fails before the command starts.
#[test]
fn a_settings_file_that_fails_to_load_leaves_every_command() {
    let project = project();
    let clients = [
        "hook-codex",
        "hook-cursor",
        "hook-gemini",
        "hook-copilot",
        "hook-agy",
    ];
    let lines: String = (0..400)
        .map(|line| format!("src/main.rs:{line}:needle {line}\n"))
        .collect();
    let after_bash = || {
        let input = json!({"session_id":"s1","hook_event_name":"PostToolUse","tool_name":"Bash",
            "cwd":project.root,"tool_input":{"command":"rg -n needle src"},
            "tool_response":{"stdout":lines,"stderr":"","interrupted":false,"isImage":false}});
        project.hook(&["hook-claude", "after-bash"], &input)
    };
    // With valid settings, each hook routes the command, and the post-command
    // hook compacts large output.
    project.write(".justless.toml", "global_hooks = false\n");
    for handler in clients {
        let (rewritten, answer) = project.client(handler, "cargo build");
        assert!(rewritten.is_some(), "{handler}: {answer}");
    }
    let answer = after_bash();
    assert!(
        answer["hookSpecificOutput"]["updatedToolOutput"]["stdout"].is_string(),
        "{answer}"
    );
    for text in [
        "global_hooks = false\nfuture_setting = 1\n",
        "global_hooks = false\ncontext_budget = 64\n",
        "exclude_commands = [\"\"]\n",
    ] {
        project.write(".justless.toml", text);
        let output = project.cli(&["run", "--", "cargo", "--version"]);
        assert_eq!(output.status.code(), Some(2), "{text}");
        for handler in clients {
            let (rewritten, answer) = project.client(handler, "cargo build");
            assert_eq!(rewritten, None, "{handler}: {text}: {answer}");
            let noop = if handler == "hook-agy" {
                json!({"decision":"allow"})
            } else {
                json!({})
            };
            assert_eq!(answer, noop, "{handler}: {text}");
        }
        for (mode, command) in [
            ("bypassPermissions", "cargo build"),
            ("bypassPermissions", "cat src/main.rs"),
            ("bypassPermissions", "justless context main"),
        ] {
            assert_eq!(
                project.claude(mode, command),
                json!({}),
                "{text}: {command}"
            );
        }
        // A user-level hook leaves the project alone, as if it opted out.
        for handler in ["hook-claude", "hook-codex"] {
            let input = json!({"hook_event_name":"PreToolUse","tool_name":"Bash",
                "session_id":"s1","cwd":project.root,"permission_mode":"bypassPermissions",
                "tool_input":{"command":"cargo build"}});
            let answer = project.hook(&[handler, "before-command", "--global"], &input);
            assert_eq!(answer, json!({}), "{handler}: {text}");
        }
        let agy_input = json!({"cwd":project.root,"workspacePaths":[project.root],
            "toolCall":{"name":"run_command","args":{"CommandLine":"cargo build"}}});
        let answer = project.hook(&["hook-agy", "before-command", "--global"], &agy_input);
        assert_eq!(answer, json!({"decision":"allow"}), "hook-agy: {text}");
        // The post-command hook leaves large output as it was.
        assert_eq!(after_bash(), json!({}), "{text}");
        let rewrite = project.success(&["rewrite", "--agent", "codex", "cargo build"]);
        assert!(
            rewrite.contains("unchanged") && rewrite.contains(".justless.toml"),
            "{rewrite}"
        );
    }
    let doctor = String::from_utf8_lossy(&project.cli(&["doctor"]).stdout).into_owned();
    assert!(
        doctor.contains(".justless.toml: ") && doctor.contains("leave every command as written"),
        "{doctor}"
    );
}

/// Removing Codex keeps a shared `AGENTS.md` section for Claude Code only when
/// Claude Code was set up, not merely because `CLAUDE.md` imports the file.
#[test]
fn removing_codex_ignores_an_import_claude_code_was_never_set_up_for() {
    let project = project();
    project.write("CLAUDE.md", "# Project\n\n@AGENTS.md\n");
    project.write("AGENTS.md", "# Agents\n\nBe nice.\n");
    project.success(&["init", "--agent", "codex", "--hooks"]);
    assert!(project.read("AGENTS.md").contains("justless:begin"));
    let output = project.success(&["init", "--remove", "--agent", "codex"]);
    assert!(!output.contains("claude also reads"), "{output}");
    assert_eq!(project.read("AGENTS.md"), "# Agents\n\nBe nice.\n");
    assert_eq!(project.read("CLAUDE.md"), "# Project\n\n@AGENTS.md\n");

    // Once Claude Code is set up too, the section stays for it.
    project.success(&["init", "--agent", "codex", "--agent", "claude", "--hooks"]);
    let output = project.success(&["init", "--remove", "--agent", "codex"]);
    assert!(
        output.contains("Kept the Justless section in AGENTS.md, which claude also reads."),
        "{output}"
    );
    assert!(project.read("AGENTS.md").contains("justless:begin"));
}

/// `exclude_commands` entries match a command by its shell words, whatever its
/// spacing or quoting, while an expression still sees the text as written.
#[test]
fn exclusions_match_shell_words_and_expressions_the_raw_text() {
    let project = project();
    project.write(
        ".justless.toml",
        "exclude_commands = [\"cargo test\", \"rg foo\", \"^rg  -n\"]\n",
    );
    for command in [
        "cargo test",
        "cargo  test",
        "'cargo' test",
        "cargo\ttest --lib",
        "\"cargo\" \"test\"",
        "RUST_LOG=1  cargo   test",
        "rg  foo src",
        "rg  -n bar",
    ] {
        assert_eq!(
            project.claude("bypassPermissions", command),
            json!({}),
            "{command}"
        );
        let (rewritten, _) = project.client("hook-codex", command);
        assert_eq!(rewritten, None, "{command}");
    }
    // An entry is not a prefix of a longer word, and the expression needs its
    // two spaces.
    for command in ["rg foobar src", "rg -n bar"] {
        let answer = project.claude("bypassPermissions", command);
        assert!(routed(&answer).is_some(), "{command}: {answer}");
    }
    // In a list, Claude Code's hook routes the other commands and Codex's leaves
    // the whole list.
    let answer = project.claude("bypassPermissions", "cargo build;cargo  test");
    assert_eq!(
        routed(&answer),
        Some("justless run --hook --session e8bc163c82eee18733288c7d -- cargo build;cargo  test"),
        "{answer}"
    );
    let (rewritten, _) = project.client("hook-codex", "cargo build;cargo  test");
    assert_eq!(rewritten, None);
}

/// Antigravity's hook answers a rewrite with `decision: "allow"`, so it takes
/// only the commands Codex's hook would also approve, as `rewrite` says.
#[test]
fn the_antigravity_hook_approves_only_what_codex_would() {
    let project = project();
    for command in [
        "rg --hostname-bin=./evil.sh foo",
        "go vet -vettool=./x ./...",
    ] {
        let (rewritten, answer) = project.client("hook-agy", command);
        assert_eq!(rewritten, None, "{command}: {answer}");
        assert_eq!(answer, json!({"decision":"allow"}), "{command}");
        let report = project.success(&["rewrite", "--agent", "agy", command]);
        assert!(
            report.starts_with(
                "Antigravity CLI hook: unchanged\nWhy: Antigravity CLI runs a rewritten command without asking, so its hook leaves one with an option"
            ),
            "{report}"
        );
    }
    let (rewritten, answer) = project.client("hook-agy", "cargo test");
    assert!(rewritten.is_some(), "{answer}");
    assert_eq!(answer["decision"], "allow");
    let report = project.success(&["rewrite", "--agent", "agy", "cargo test"]);
    assert!(
        report.contains(
            "Permission: the hook allows the rewrite, and Antigravity CLI runs it without asking."
        ),
        "{report}"
    );
}

/// Removing the global hooks after the user edited the file deletes the handlers
/// and the arrays and objects setup created, never the user's own empty ones.
#[test]
fn removing_global_hooks_keeps_the_users_own_empty_hook_arrays() {
    let project = project();
    let settings = project.claude_config().join("settings.json");
    fs::create_dir_all(project.claude_config()).unwrap();
    for before in [
        json!({"model":"opus","hooks":{
            "PreToolUse":[{"matcher":"^Bash$","hooks":[{"type":"command","command":"my-guard.sh"}]}],
            "SessionStart":[]
        },"permissions":{"allow":["Bash(ls)"]}}),
        json!({"model":"opus","hooks":{}}),
    ] {
        fs::write(&settings, serde_json::to_string_pretty(&before).unwrap()).unwrap();
        project.success(&["init", "--global", "--agent", "claude"]);
        let installed: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
        assert!(installed["hooks"]["PostToolUse"].is_array(), "{installed}");
        // The user, or Claude Code, changes a value afterwards.
        let mut edited = installed.clone();
        edited["model"] = json!("sonnet");
        fs::write(&settings, serde_json::to_string_pretty(&edited).unwrap()).unwrap();
        project.success(&["init", "--remove", "--global", "--agent", "claude"]);
        let left: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
        let mut expected = before.clone();
        expected["model"] = json!("sonnet");
        assert_eq!(left, expected);
    }
    // Setup run again after an edit that dropped one of its hooks records the file
    // as it was from the first record, so the user's empty array still comes back.
    let before = json!({"model":"opus","hooks":{"SessionStart":[]}});
    fs::write(&settings, serde_json::to_string_pretty(&before).unwrap()).unwrap();
    project.success(&["init", "--global", "--agent", "claude"]);
    let mut edited: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
    edited["model"] = json!("sonnet");
    edited["hooks"]
        .as_object_mut()
        .unwrap()
        .remove("PostToolUse")
        .unwrap();
    fs::write(&settings, serde_json::to_string_pretty(&edited).unwrap()).unwrap();
    let output = project.success(&["init", "--global", "--agent", "claude"]);
    assert!(output.starts_with("Updated "), "{output}");
    project.success(&["init", "--remove", "--global", "--agent", "claude"]);
    let left: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
    assert_eq!(left, json!({"model":"sonnet","hooks":{"SessionStart":[]}}));
    // A file setup created holds nothing of the user's, so it goes.
    fs::remove_file(&settings).unwrap();
    project.success(&["init", "--global", "--agent", "claude"]);
    let mut edited: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
    edited["model"] = json!("sonnet");
    fs::write(&settings, serde_json::to_string_pretty(&edited).unwrap()).unwrap();
    project.success(&["init", "--remove", "--global", "--agent", "claude"]);
    let left: Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
    assert_eq!(left, json!({"model":"sonnet"}));
}

const ALL_CLIENTS: &[&str] = &[
    "hook-claude",
    "hook-codex",
    "hook-agy",
    "hook-cursor",
    "hook-gemini",
    "hook-copilot",
];

fn assert_wrapped(client: &str, command: &str, rewritten: Option<&str>, output: &Value) {
    let actual = rewritten.unwrap_or_else(|| panic!("{client}: {command} -> {output}"));
    let expected_suffix = format!(" -- {command}");
    let stripped = actual.strip_suffix(" && test 1").unwrap_or(actual);
    assert!(
        stripped.starts_with("justless run --hook ") && stripped.ends_with(&expected_suffix),
        "{client}: {command} -> {actual:?} ({output})"
    );
    if !matches!(client, "hook-claude" | "hook-codex") {
        assert_eq!(
            actual,
            format!("justless run --hook -- {command}"),
            "{client}: {command} -> {output}"
        );
    }
    if client == "hook-agy" {
        assert_eq!(output["decision"], "allow", "{command}: {output}");
    }
}

#[test]
fn posix_single_quoted_literals_route_across_all_clients() {
    let project = project();
    for command in [
        r"rg '\bfoo\b' src",
        r"rg 'fn\s+main' src",
        "rg 'foo$' src",
        r"git grep '\bTODO\b'",
        "go test ./... -run '^TestFoo$'",
    ] {
        for &client in ALL_CLIENTS {
            let (rewritten, output) = project.client(client, command);
            assert_wrapped(client, command, rewritten.as_deref(), &output);
        }
    }
    // `sed -n '10,$p'` and attached `-nN` / `--lines=N` read forms route cleanly on
    // non-Claude clients for large structured files (Claude leaves shell reads to
    // its post-run `after-bash` hook).
    project.write("src/big.rs", &synthetic_rust_file(12, 21));
    for (command, expected_range) in [
        ("sed -n '10,$p' src/big.rs", "--shell-range +10"),
        ("head -n200 src/big.rs", "--shell-range 1-200"),
        ("head --lines=200 src/big.rs", "--shell-range 1-200"),
        ("tail -n+10 src/big.rs", "--shell-range +10"),
    ] {
        for &client in ALL_CLIENTS {
            let (rewritten, output) = project.client(client, command);
            if client == "hook-claude" {
                assert_eq!(rewritten, None, "claude should leave read: {command}");
            } else {
                let actual = rewritten
                    .as_deref()
                    .unwrap_or_else(|| panic!("{client}: {command} -> {output}"));
                assert!(
                    actual.contains(" read ")
                        && actual.contains(expected_range)
                        && actual.ends_with(" -- src/big.rs"),
                    "{client}: {command} -> {actual:?} ({output})"
                );
            }
        }
    }
    // Escaped quote inside single quotes (`\'`), double-quoted `$` / backticks, and
    // unquoted backslashes stay rejected across all 6 clients.
    for rejected in [
        r"rg 'foo\'bar' src",
        r"rg 'foo\' src",
        r#"rg "$FOO" src"#,
        r#"rg "`id`" src"#,
        r"rg \bfoo\b src",
    ] {
        for &client in ALL_CLIENTS {
            let (rewritten, output) = project.client(client, rejected);
            assert_eq!(
                rewritten, None,
                "{client} must reject {rejected:?}: {output}"
            );
        }
    }
}

#[test]
fn safe_wrapper_unwrapping_and_strict_approval() {
    let project = project();
    // Safe auto-approvable wrappers route across all 6 clients (Agy Tier 1 `allow`).
    for command in [
        "timeout 60 cargo test",
        "timeout -s TERM -k 5 --preserve-status 30s cargo test",
        "nice -n 5 cargo test",
        "stdbuf -oL cargo test",
        "stdbuf --output=L cargo test",
        "env RUST_BACKTRACE=1 cargo test",
        "env LC_ALL=C TERM=dumb cargo test",
        "timeout 60 nice -n 5 stdbuf -oL env RUST_BACKTRACE=1 cargo test",
    ] {
        for &client in ALL_CLIENTS {
            let (rewritten, output) = project.client(client, command);
            assert_wrapped(client, command, rewritten.as_deref(), &output);
        }
    }
    // Non-auto-approvable safe `env` wrappers: Codex rejects; Claude, Gemini &
    // Copilot route; Antigravity CLI (`decision: "ask"`) and Cursor
    // (`permission: "ask"`) route in Tier 2 (never `"allow"`).
    for command in [
        "env -i cargo test",
        "env -u HOME cargo test",
        "env FOO=bar cargo test",
        "env TERM=dumb make test",
    ] {
        let (rewritten, output) = project.client("hook-codex", command);
        assert_eq!(
            rewritten, None,
            "hook-codex must reject {command}: {output}"
        );
        for client in ["hook-claude", "hook-gemini", "hook-copilot"] {
            let (rewritten, output) = project.client(client, command);
            assert_wrapped(client, command, rewritten.as_deref(), &output);
        }
        let (rewritten, output) = project.client("hook-agy", command);
        assert_eq!(
            rewritten.as_deref(),
            Some(format!("justless run --hook -- {command}").as_str()),
            "agy Tier 2: {command} -> {output}"
        );
        assert_eq!(
            output["decision"], "ask",
            "agy must ask (not auto-allow) for {command}: {output}"
        );
        let (cursor_rewritten, cursor_output) = project.client("hook-cursor", command);
        assert_eq!(
            cursor_rewritten.as_deref(),
            Some(format!("justless run --hook -- {command}").as_str()),
            "cursor Tier 2: {command} -> {cursor_output}"
        );
        assert_eq!(
            cursor_output["permission"], "ask",
            "cursor must ask (not auto-allow) for {command}: {cursor_output}"
        );
    }
    // Unsafe inner commands inside wrappers must never bypass safety checks.
    for unsafe_wrapped in [
        "timeout 60 rg --hostname-bin=./evil.sh foo",
        "env -i rg --hostname-bin=./evil.sh foo",
        "nice -n 5 go vet -vettool=./evil ./...",
    ] {
        for client in ["hook-codex", "hook-cursor", "hook-agy"] {
            let (rewritten, output) = project.client(client, unsafe_wrapped);
            assert_eq!(
                rewritten, None,
                "{client} must reject unsafe wrapped command {unsafe_wrapped}: {output}"
            );
        }
    }
    // Forbidden wrapper flags, steering env vars, and shell/time wrappers stay raw everywhere.
    for forbidden in [
        "env -S 'cargo test'",
        "env --split-string='cargo test'",
        "env -C /tmp cargo test",
        "env --chdir=/tmp cargo test",
        "env --argv0=x cargo test",
        "env PATH=/tmp cargo test",
        "env -u PATH cargo test",
        "env LD_PRELOAD=/tmp/x.so cargo test",
        "env JUSTLESS_DISABLE=1 cargo test",
        "timeout --unknown 60 cargo test",
        "timeout foo cargo test",
        "nice --unknown cargo test",
        "stdbuf -xL cargo test",
        "bash -c 'cargo test'",
        "sh -c 'cargo test'",
        "time cargo test",
    ] {
        for &client in ALL_CLIENTS {
            let (rewritten, output) = project.client(client, forbidden);
            assert_eq!(
                rewritten, None,
                "{client} must reject {forbidden:?}: {output}"
            );
        }
    }
    // `exclude_commands` still matches the unwrapped command inside safe wrappers.
    project.write(".justless.toml", "exclude_commands = [\"cargo test\"]\n");
    for excluded in ["timeout 60 cargo test", "env RUST_BACKTRACE=1 cargo test"] {
        for &client in ALL_CLIENTS {
            let (rewritten, output) = project.client(client, excluded);
            assert_eq!(
                rewritten, None,
                "{client} must honor exclude_commands for {excluded}: {output}"
            );
        }
    }
}

#[test]
fn codex_and_agy_attach_seen_session_to_context_and_pack() {
    let project = project();
    let root = &project.root;
    let codex = |command: &str| {
        let input = json!({
            "hook_event_name": "PreToolUse",
            "tool_name": "Bash",
            "session_id": "codex-sess-1",
            "cwd": root,
            "tool_input": {"command": command}
        });
        let output = project.hook(&["hook-codex", "before-command"], &input);
        let rewritten = output["hookSpecificOutput"]["updatedInput"]["command"]
            .as_str()
            .map(str::to_owned);
        (rewritten, output)
    };
    let agy = |command: &str| {
        let input = json!({
            "cwd": root,
            "workspacePaths": [root],
            "conversationId": "agy-conv-1",
            "toolCall": {"name": "run_command", "args": {"CommandLine": command}}
        });
        let output = project.hook(&["hook-agy", "before-command"], &input);
        let rewritten = output["overwrite"]["CommandLine"]
            .as_str()
            .map(str::to_owned);
        (rewritten, output)
    };
    for command in [
        "justless context --symbol main",
        "justless pack \"fix bug\"",
    ] {
        let (c_rewritten, c_out) = codex(command);
        let c_rewritten = c_rewritten.unwrap_or_else(|| panic!("codex {command}: {c_out}"));
        assert!(
            c_rewritten.starts_with(&format!("{command} --session ")),
            "codex: {c_rewritten}"
        );
        let c_token = c_rewritten.rsplit_once(" --session ").unwrap().1;
        assert_eq!(c_token.len(), 24);
        assert!(c_token.chars().all(|c| c.is_ascii_hexdigit()));

        let (a_rewritten, a_out) = agy(command);
        let a_rewritten = a_rewritten.unwrap_or_else(|| panic!("agy {command}: {a_out}"));
        assert_eq!(a_out["decision"], "allow", "agy: {a_out}");
        assert!(
            a_rewritten.starts_with(&format!("{command} --session ")),
            "agy: {a_rewritten}"
        );
        let a_token = a_rewritten.rsplit_once(" --session ").unwrap().1;
        assert_eq!(a_token.len(), 24);
        assert!(a_token.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(c_token, a_token);
    }
    // Explicit `--session` or `--` leaves the command untouched.
    for unchanged in [
        "justless context --session existing --symbol main",
        "justless pack -- fix",
    ] {
        assert_eq!(codex(unchanged).0, None, "codex: {unchanged}");
        assert_eq!(agy(unchanged).0, None, "agy: {unchanged}");
    }
    // `exclude_commands` leaves the command untouched.
    project.write(
        ".justless.toml",
        "exclude_commands = [\"justless context\"]\n",
    );
    assert_eq!(codex("justless context --symbol main").0, None);
    assert_eq!(agy("justless context --symbol main").0, None);
    // Invalid `.justless.toml` leaves the command untouched.
    project.write(".justless.toml", "not valid toml = [\n");
    assert_eq!(codex("justless pack \"fix bug\"").0, None);
    assert_eq!(agy("justless pack \"fix bug\"").0, None);
}

fn synthetic_rust_file(functions: usize, body_lines: usize) -> String {
    let mut out = String::new();
    for i in 0..functions {
        out.push_str(&format!(
            "pub fn func_{i}(n: usize) -> usize {{\n    let mut v = n + {i};\n"
        ));
        for j in 0..body_lines {
            out.push_str(&format!(
                "    v += {j}; // filler filler filler filler filler\n"
            ));
        }
        out.push_str("    v * 2\n}\n");
    }
    out
}

#[test]
fn agy_before_read_ranged_outside_repeat_and_retry_bypass() {
    let project = project();
    let root = &project.root;
    let sub = root.join("sub");
    fs::create_dir_all(&sub).unwrap();

    // Structured Rust file with spaces in name (30 functions * 25 lines = 750 lines, >35 KB).
    let spaced_body = synthetic_rust_file(30, 21);
    project.write("src/my file.rs", &spaced_body);

    // 1000-line structured file (40 functions * 25 lines) for omitted EndLine clamping.
    let thousand_body = synthetic_rust_file(40, 21);
    project.write("src/thousand.rs", &thousand_body);

    // Single 700-line function (one row covers >50% of window -> must allow).
    let mut one_big = String::from("pub fn giant() -> usize {\n    let mut total = 0;\n");
    for i in 0..700 {
        one_big.push_str(&format!(
            "    total += {i}; // padding padding padding padding\n"
        ));
    }
    one_big.push_str("    total\n}\n");
    project.write("src/one_big.rs", &one_big);

    // Large file containing a redacted secret -> must allow (never outline secrets).
    let mut secret_big = synthetic_rust_file(30, 21);
    secret_big.push_str("pub const KEY: &str = \"ghp_A7bK9mQ2xR4vL8nP1wZ6cT3yF5hJ0dS8eU2g\";\n");
    project.write("src/secret_big.rs", &secret_big);

    // Medium file (300 lines, >12 KB > 2400B context_budget, <=600 read_outline_lines) for repeat guard.
    let medium_body = synthetic_rust_file(12, 21);
    project.write("src/medium.rs", &medium_body);

    let before_read = |cwd: &std::path::Path, args: Value, conv: &str, step: u64| {
        let input = json!({
            "cwd": cwd,
            "workspacePaths": [root],
            "conversationId": conv,
            "stepIdx": step,
            "toolCall": {"name": "read_file", "args": args}
        });
        project.hook(&["hook-agy", "before-read"], &input)
    };

    // 1. Outside-workspace unbounded read BEFORE any `.justless/index.json` exists.
    let outside_dir = project.base.join("outside");
    fs::create_dir_all(outside_dir.join("tool-results")).unwrap();
    let outside_file = outside_dir.join("big.rs");
    fs::write(&outside_file, &spaced_body).unwrap();
    let out_ans = before_read(root, json!({"Path": outside_file}), "conv-outside", 1);
    assert_eq!(out_ans["decision"], "deny", "{out_ans}");
    let out_reason = out_ans["reason"].as_str().unwrap();
    assert!(
        out_reason.contains("Justless outline of outside file"),
        "{out_reason}"
    );
    assert!(
        !root.join(".justless/index.json").exists(),
        "outside before-read must not build .justless/index.json"
    );
    // Immediate 1-shot retry of the exact same outside read is allowed verbatim.
    let out_retry = before_read(root, json!({"Path": outside_file}), "conv-outside", 2);
    assert_eq!(out_retry["decision"], "allow", "{out_retry}");
    // Ranged outside read passes through.
    let out_ranged = before_read(
        root,
        json!({"Path": outside_file, "StartLine": 1, "EndLine": 700}),
        "conv-outside",
        3,
    );
    assert_eq!(out_ranged["decision"], "allow", "{out_ranged}");

    // Blocked outside targets: dotfile, $HOME/.* , tool-results, and symlink.
    let dotfile = outside_dir.join(".hidden.rs");
    fs::write(&dotfile, &spaced_body).unwrap();
    assert_eq!(
        before_read(root, json!({"Path": dotfile}), "conv-outside", 4)["decision"],
        "allow"
    );
    let home_hidden = project.home().join(".config/big.rs");
    fs::create_dir_all(home_hidden.parent().unwrap()).unwrap();
    fs::write(&home_hidden, &spaced_body).unwrap();
    assert_eq!(
        before_read(root, json!({"Path": home_hidden}), "conv-outside", 5)["decision"],
        "allow"
    );
    let tool_res = outside_dir.join("tool-results/big.rs");
    fs::write(&tool_res, &spaced_body).unwrap();
    assert_eq!(
        before_read(root, json!({"Path": tool_res}), "conv-outside", 6)["decision"],
        "allow"
    );
    #[cfg(unix)]
    {
        let link = outside_dir.join("link.rs");
        std::os::unix::fs::symlink(&outside_file, &link).unwrap();
        assert_eq!(
            before_read(root, json!({"Path": link}), "conv-outside", 7)["decision"],
            "allow"
        );
    }

    // 2. Large ranged workspace read from a subdirectory (`cwd = sub/`) with spaces in path.
    let spaced_path = root.join("src/my file.rs");
    let ranged_ans = before_read(
        &sub,
        json!({"Path": spaced_path, "StartLine": 1, "EndLine": 700}),
        "conv-ws",
        1,
    );
    assert_eq!(ranged_ans["decision"], "deny", "{ranged_ans}");
    let reason = ranged_ans["reason"].as_str().unwrap();
    assert!(
        reason.contains("Justless outline of src/my file.rs lines 1-700"),
        "{reason}"
    );
    assert!(
        reason.contains("--root"),
        "subdirectory cwd must include --root: {reason}"
    );
    assert!(
        reason.contains("'src/my file.rs'"),
        "spaces in path must be shell-quoted: {reason}"
    );

    // 3. 1-shot retry bypass right after outline deny -> allows verbatim and records step 2.
    let retry_ans = before_read(
        &sub,
        json!({"Path": spaced_path, "StartLine": 1, "EndLine": 700}),
        "conv-ws",
        2,
    );
    assert_eq!(retry_ans["decision"], "allow", "{retry_ans}");

    // 4. Repeat-read guard within 15 steps -> denies with 1-line unchanged notice.
    let repeat_ans = before_read(
        &sub,
        json!({"Path": spaced_path, "StartLine": 1, "EndLine": 700}),
        "conv-ws",
        6,
    );
    assert_eq!(repeat_ans["decision"], "deny", "{repeat_ans}");
    let repeat_reason = repeat_ans["reason"].as_str().unwrap();
    assert!(
        repeat_reason.contains("unchanged since step 2"),
        "{repeat_reason}"
    );
    assert_eq!(repeat_reason.lines().count(), 1, "{repeat_reason}");

    // Immediate retry after repeat-read deny -> allows verbatim!
    let repeat_retry = before_read(
        &sub,
        json!({"Path": spaced_path, "StartLine": 1, "EndLine": 700}),
        "conv-ws",
        7,
    );
    assert_eq!(repeat_retry["decision"], "allow", "{repeat_retry}");

    // Same repeat-read flow for an allowed <=600-line large read, plus invalidation on edit.
    let medium_path = root.join("src/medium.rs");
    assert_eq!(
        before_read(
            root,
            json!({"Path": medium_path, "StartLine": 1, "EndLine": 300}),
            "conv-med",
            1,
        )["decision"],
        "allow"
    );
    let med_repeat = before_read(
        root,
        json!({"Path": medium_path, "StartLine": 1, "EndLine": 300}),
        "conv-med",
        5,
    );
    assert_eq!(med_repeat["decision"], "deny", "{med_repeat}");
    assert!(
        med_repeat["reason"]
            .as_str()
            .unwrap()
            .contains("unchanged since step 1")
    );
    // Editing the file changes its digest, so reading it again is allowed immediately.
    project.write("src/medium.rs", &format!("{medium_body}// touched\n"));
    assert_eq!(
        before_read(
            root,
            json!({"Path": medium_path, "StartLine": 1, "EndLine": 300}),
            "conv-med",
            6,
        )["decision"],
        "allow"
    );
    // Past the 15-step window, the repeat guard no longer fires (allowed again).
    assert_eq!(
        before_read(
            root,
            json!({"Path": medium_path, "StartLine": 1, "EndLine": 300}),
            "conv-med",
            25,
        )["decision"],
        "allow"
    );

    // 5. Omitted EndLine clamps to `min(total, first + 799)`.
    let thousand_path = root.join("src/thousand.rs");
    let clamped = before_read(
        root,
        json!({"Path": thousand_path, "StartLine": 100}),
        "conv-clamp",
        1,
    );
    assert_eq!(clamped["decision"], "deny", "{clamped}");
    assert!(
        clamped["reason"]
            .as_str()
            .unwrap()
            .contains("lines 100-899"),
        "{clamped}"
    );

    // 6. Pass-through contracts: <=150 lines, <=600 default, ByteOffset, 1-row >50%, secret.
    assert_eq!(
        before_read(
            root,
            json!({"Path": spaced_path, "StartLine": 1, "EndLine": 500}),
            "conv-pass",
            1,
        )["decision"],
        "allow"
    );
    assert_eq!(
        before_read(
            root,
            json!({"Path": spaced_path, "StartLine": 1, "EndLine": 700, "ByteOffset": 64}),
            "conv-pass",
            2,
        )["decision"],
        "allow"
    );
    assert_eq!(
        before_read(
            root,
            json!({"Path": root.join("src/one_big.rs"), "StartLine": 1, "EndLine": 700}),
            "conv-pass",
            3,
        )["decision"],
        "allow"
    );
    assert_eq!(
        before_read(
            root,
            json!({"Path": root.join("src/secret_big.rs"), "StartLine": 1, "EndLine": 700}),
            "conv-pass",
            4,
        )["decision"],
        "allow"
    );
    // Even with a low `read_outline_lines`, <=150 lines passes through.
    project.write(".justless.toml", "read_outline_lines = 50\n");
    assert_eq!(
        before_read(
            root,
            json!({"Path": spaced_path, "StartLine": 1, "EndLine": 150}),
            "conv-pass",
            5,
        )["decision"],
        "allow"
    );
}

#[test]
fn agy_edit_parse_error_bridge_and_lifecycle() {
    let project = project();
    let root = &project.root;

    // Install Agy hooks, verify doctor passes read-only with all 7 hooks, then remove cleanly.
    project.success(&["init", "--hooks", "--agent", "agy"]);
    let hooks_path = root.join(".agents/hooks.json");
    let installed: Value = serde_json::from_slice(&fs::read(&hooks_path).unwrap()).unwrap();
    let post_inv = installed["justless"]["PostInvocation"].as_array().unwrap();
    assert_eq!(post_inv.len(), 1);
    assert!(
        post_inv[0]["command"]
            .as_str()
            .unwrap()
            .contains("hook-agy post-invocation"),
        "PostInvocation must be a flat array entry: {installed}"
    );
    let state_before: Vec<_> = fs::read_dir(root.join(".justless"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    let doctor_out = project.success(&["doctor"]);
    assert!(
        doctor_out.contains("has all 7 "),
        "doctor should report all 7 Agy hooks: {doctor_out}"
    );
    let state_after: Vec<_> = fs::read_dir(root.join(".justless"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(state_after, state_before, "doctor must stay read-only");
    assert!(
        !root.join(".justless/index.json").exists(),
        "doctor must not build .justless/index.json"
    );

    let main_path = root.join("src/main.rs");
    // 1. `before-edit` always allows, even under `JUSTLESS_DISABLE=1`.
    let before_input = json!({
        "cwd": root,
        "workspacePaths": [root],
        "conversationId": "conv-edit",
        "toolCall": {"id": "tc-disabled", "name": "edit_file", "args": {"Path": main_path}}
    });
    let mut disabled = project.command(&["hook-agy", "before-edit"]);
    disabled
        .env("JUSTLESS_DISABLE", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    let mut child = disabled.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(before_input.to_string().as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let disabled_ans: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(disabled_ans, json!({"decision": "allow"}));

    // 2. Broken edit -> `before-edit` snapshots, `after-edit` detects & deletes snapshot,
    //    `post-invocation` injects the note once and clears it.
    let call_edit = json!({
        "cwd": root,
        "workspacePaths": [root],
        "conversationId": "conv-edit",
        "toolCall": {"id": "tc-1", "name": "edit_file", "args": {"Path": main_path}}
    });
    assert_eq!(
        project.hook(&["hook-agy", "before-edit"], &call_edit),
        json!({"decision": "allow"})
    );
    project.write("src/main.rs", "fn main() { let x = ; }\n");
    assert_eq!(
        project.hook(&["hook-agy", "after-edit"], &call_edit),
        json!({})
    );
    let edits_dir = root.join(".justless/agy-edits");
    assert_eq!(
        fs::read_dir(&edits_dir).unwrap().count(),
        0,
        "after-edit must delete the snapshot"
    );
    let post_input = json!({
        "cwd": root,
        "workspacePaths": [root],
        "conversationId": "conv-edit"
    });
    let injected = project.hook(&["hook-agy", "post-invocation"], &post_input);
    let msg = injected["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .unwrap_or_else(|| panic!("expected systemMessage: {injected}"));
    assert!(
        msg.contains("Justless parse check: after this edit_file")
            && msg.contains("src/main.rs")
            && msg.contains("The file parsed before it."),
        "{msg}"
    );
    // Second `post-invocation` hits fast NotFound -> `{}`.
    assert_eq!(
        project.hook(&["hook-agy", "post-invocation"], &post_input),
        json!({})
    );

    // 3. Valid edit via `replace_file_content` (`TargetFile`) queues nothing.
    project.write("src/main.rs", "fn main() {}\n");
    let call_valid = json!({
        "cwd": root,
        "workspacePaths": [root],
        "conversationId": "conv-edit",
        "toolCall": {"id": "tc-2", "name": "replace_file_content", "args": {"TargetFile": main_path}}
    });
    assert_eq!(
        project.hook(&["hook-agy", "before-edit"], &call_valid),
        json!({"decision": "allow"})
    );
    project.write("src/main.rs", "fn main() { let _x = 1; }\n");
    assert_eq!(
        project.hook(&["hook-agy", "after-edit"], &call_valid),
        json!({})
    );
    assert_eq!(
        project.hook(&["hook-agy", "post-invocation"], &post_input),
        json!({})
    );

    // 4. Errored `after-edit` deletes snapshot and queues nothing.
    let call_err_before = json!({
        "cwd": root,
        "workspacePaths": [root],
        "conversationId": "conv-edit",
        "toolCall": {"id": "tc-3", "name": "edit_file", "args": {"Path": main_path}}
    });
    assert_eq!(
        project.hook(&["hook-agy", "before-edit"], &call_err_before),
        json!({"decision": "allow"})
    );
    project.write("src/main.rs", "fn main() { broken( }\n");
    let call_err_after = json!({
        "cwd": root,
        "workspacePaths": [root],
        "conversationId": "conv-edit",
        "error": "Edit failed",
        "toolCall": {"id": "tc-3", "name": "edit_file", "args": {"Path": main_path}}
    });
    assert_eq!(
        project.hook(&["hook-agy", "after-edit"], &call_err_after),
        json!({})
    );
    assert_eq!(fs::read_dir(&edits_dir).unwrap().count(), 0);
    assert_eq!(
        project.hook(&["hook-agy", "post-invocation"], &post_input),
        json!({})
    );

    // 5. New file with parse error + secret redaction via `write_file`.
    let new_file = root.join("src/new_broken.rs");
    let call_new = json!({
        "cwd": root,
        "workspacePaths": [root],
        "conversationId": "conv-edit",
        "toolCall": {"id": "tc-4", "name": "write_file", "args": {"Path": new_file}}
    });
    assert_eq!(
        project.hook(&["hook-agy", "before-edit"], &call_new),
        json!({"decision": "allow"})
    );
    project.write(
        "src/new_broken.rs",
        "fn leak() { let k = \"ghp_A7bK9mQ2xR4vL8nP1wZ6cT3yF5hJ0dS8eU2g\"; let = ; }\n",
    );
    assert_eq!(
        project.hook(&["hook-agy", "after-edit"], &call_new),
        json!({})
    );
    let new_injected = project.hook(&["hook-agy", "post-invocation"], &post_input);
    let new_msg = new_injected["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .unwrap_or_else(|| panic!("expected systemMessage: {new_injected}"));
    assert!(new_msg.contains("The file is new."), "{new_msg}");
    assert!(
        !new_msg.contains("ghp_A7bK9mQ2xR4vL8nP1wZ6cT3yF5hJ0dS8eU2g"),
        "secret in parse-error line must be redacted: {new_msg}"
    );

    // 6. `init --remove --agent agy` removes all 7 hooks and the file cleanly.
    project.success(&["init", "--remove", "--agent", "agy"]);
    assert!(
        !hooks_path.exists(),
        "init --remove must remove freshly created hooks.json"
    );
}

#[cfg(unix)]
#[test]
fn merged_pipe_and_timeout_preserve_streams_footer_and_exit_status() {
    use std::os::unix::fs::PermissionsExt;

    let project = project();
    let bin_dir = project.base.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let justless_dir = PathBuf::from(env!("CARGO_BIN_EXE_justless"))
        .parent()
        .unwrap()
        .to_path_buf();

    let eslint = bin_dir.join("eslint");
    fs::write(
        &eslint,
        "#!/bin/sh\ni=1\nwhile [ \"$i\" -le 120 ]; do\n  echo \"out-$i padding padding padding padding padding padding\"\n  echo \"err-$i padding padding padding padding padding padding\" >&2\n  i=$((i + 1))\ndone\n",
    )
    .unwrap();
    fs::set_permissions(&eslint, fs::Permissions::from_mode(0o755)).unwrap();

    let pytest = bin_dir.join("pytest");
    fs::write(&pytest, "#!/bin/sh\nsleep 5\n").unwrap();
    fs::set_permissions(&pytest, fs::Permissions::from_mode(0o755)).unwrap();

    let path_env = format!(
        "{}:{}:{}",
        justless_dir.display(),
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let run_sh = |script: &str| {
        Command::new("sh")
            .args(["-c", script])
            .current_dir(&project.root)
            .env("PATH", &path_env)
            .env("HOME", project.home())
            .env("XDG_STATE_HOME", project.home().join(".local/state"))
            .env_remove("JUSTLESS_DISABLE")
            .output()
            .unwrap()
    };

    // `2>&1 | head -n 4` and `2>&1 | tail -n 4`: stderr+stdout merge into the filter,
    // while Justless's `[justless run-...]` footer arrives unclipped on stderr.
    for (line, marker_out, marker_err) in [
        ("eslint src 2>&1 | head -n 4", "out-1 ", "err-1 "),
        ("eslint src 2>&1 | tail -n 4", "out-120 ", "err-120 "),
    ] {
        let (rewritten, out) = project.client("hook-codex", line);
        let rewritten = rewritten.unwrap_or_else(|| panic!("{line}: {out}"));
        assert!(
            rewritten.contains("--window --merge --"),
            "{line} -> {rewritten}"
        );
        let result = run_sh(&rewritten);
        assert!(result.status.success(), "{rewritten}");
        let stdout = String::from_utf8_lossy(&result.stdout);
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert_eq!(stdout.lines().count(), 4, "{rewritten}: {stdout}");
        assert!(
            stdout.contains(marker_out) && stdout.contains(marker_err),
            "merged stream must contain both stdout and stderr: {stdout}"
        );
        assert!(
            stderr.contains("[justless run-"),
            "footer must print unclipped on stderr: {stderr}"
        );
    }

    // `timeout` exit status (124) is preserved verbatim when wrapped.
    if Command::new("timeout").arg("--version").output().is_ok() {
        let (rewritten, out) = project.client("hook-codex", "timeout 1 pytest");
        let rewritten = rewritten.unwrap_or_else(|| panic!("timeout 1 pytest: {out}"));
        assert!(
            rewritten.starts_with("justless run --hook ")
                && rewritten.ends_with(" -- timeout 1 pytest"),
            "{rewritten}"
        );
        let result = run_sh(&rewritten);
        assert_eq!(
            result.status.code(),
            Some(124),
            "timeout exit 124 must be preserved: stderr={}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
}

#[cfg(unix)]
#[test]
fn mixed_chains_with_vars_route_safely_execute_and_respect_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let project = project();
    let bin_dir = project.base.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let justless_dir = PathBuf::from(env!("CARGO_BIN_EXE_justless"))
        .parent()
        .unwrap()
        .to_path_buf();

    // Fake `cargo` that echoes its subcommand and TMPDIR (asserting TMPDIR exists
    // on disk during `cargo test`), so we can execute the rewritten chain in `sh`.
    let cargo_stub = bin_dir.join("cargo");
    fs::write(
        &cargo_stub,
        "#!/bin/sh\necho \"cargo:$1:TMPDIR=$TMPDIR\"\nif [ \"$1\" = test ]; then\n  [ -d \"$TMPDIR\" ] || exit 42\nfi\n",
    )
    .unwrap();
    fs::set_permissions(&cargo_stub, fs::Permissions::from_mode(0o755)).unwrap();

    let path_env = format!(
        "{}:{}:{}",
        justless_dir.display(),
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );

    // 1. Exact mixed verification chain with `tmp=...`, `mkdir -p "$tmp"`,
    // `trap 'rm -rf "$tmp"' EXIT`, and `TMPDIR="$tmp" cargo test --locked`.
    let scratch = project.base.join("chain-tmp-dir");
    let chain = format!(
        "cargo fmt --all && cargo clippy --locked --all-targets -- -D warnings && tmp={} && mkdir -p \"$tmp\" && trap 'rm -rf \"$tmp\"' EXIT && TMPDIR=\"$tmp\" cargo test --locked",
        scratch.display()
    );
    let expected = format!(
        "justless run --hook -- cargo fmt --all && justless run --hook -- cargo clippy --locked --all-targets -- -D warnings && tmp={} && mkdir -p \"$tmp\" && trap 'rm -rf \"$tmp\"' EXIT && TMPDIR=\"$tmp\" justless run --hook -- cargo test --locked",
        scratch.display()
    );

    // Antigravity CLI Tier 2 rewrites all 3 cargo commands with `decision: "ask"`
    // (never auto-allowing) while preserving tmp/mkdir/trap/TMPDIR verbatim.
    let (agy_rewritten, agy_out) = project.client("hook-agy", &chain);
    assert_eq!(
        agy_rewritten.as_deref(),
        Some(expected.as_str()),
        "{agy_out}"
    );
    assert_eq!(
        agy_out["decision"], "ask",
        "mixed var chain must use Tier 2 ask, never allow: {agy_out}"
    );

    // Gemini CLI and Claude Code (without a restrictive mode) route the same chain.
    let (gemini_rewritten, gemini_out) = project.client("hook-gemini", &chain);
    assert_eq!(
        gemini_rewritten.as_deref(),
        Some(expected.as_str()),
        "{gemini_out}"
    );
    let (claude_rewritten, claude_out) = project.client("hook-claude", &chain);
    assert!(
        claude_rewritten.as_deref().is_some_and(|s| s
            .contains("TMPDIR=\"$tmp\" justless run --hook --session ")
            && s.ends_with(" -- cargo test --locked")),
        "claude: {claude_out}"
    );

    // Cursor Tier 2 rewrites mixed chains with `permission: "ask"` (never `"allow"`).
    let (cursor_rewritten, cursor_out) = project.client("hook-cursor", &chain);
    assert_eq!(
        cursor_rewritten.as_deref(),
        Some(expected.as_str()),
        "{cursor_out}"
    );
    assert_eq!(
        cursor_out["permission"], "ask",
        "cursor mixed var chain must use Tier 2 ask, never allow: {cursor_out}"
    );

    // Non-mixed clients (`codex`, `copilot`) stay 100% unchanged!
    for strict_client in ["hook-codex", "hook-copilot"] {
        let (rewritten, out) = project.client(strict_client, &chain);
        assert_eq!(
            rewritten, None,
            "{strict_client} must stay unchanged on mixed var chain: {out}"
        );
    }

    // Executing the rewritten chain in `/bin/sh` runs all 3 cargo commands, passes
    // the dynamic `$tmp` into `TMPDIR`, and the `EXIT` trap cleans up `$tmp`.
    let exec = Command::new("sh")
        .args(["-c", agy_rewritten.as_deref().unwrap()])
        .current_dir(&project.root)
        .env("PATH", &path_env)
        .env("HOME", project.home())
        .env("XDG_STATE_HOME", project.home().join(".local/state"))
        .env_remove("JUSTLESS_DISABLE")
        .output()
        .unwrap();
    assert!(
        exec.status.success(),
        "rewritten chain failed: stdout={} stderr={}",
        String::from_utf8_lossy(&exec.stdout),
        String::from_utf8_lossy(&exec.stderr)
    );
    let out_text = String::from_utf8_lossy(&exec.stdout);
    assert!(out_text.contains("cargo:fmt:"), "{out_text}");
    assert!(out_text.contains("cargo:clippy:"), "{out_text}");
    assert!(
        out_text.contains(&format!("cargo:test:TMPDIR={}", scratch.display())),
        "{out_text}"
    );
    assert!(
        !scratch.exists(),
        "EXIT trap must have removed scratch dir {}",
        scratch.display()
    );

    // 2. Other real-world mixed chains with `$var` and redirections route for mixed
    // clients (`agy` Tier 2 `ask`, `cursor` Tier 2 `ask`, `gemini`, `claude`), never `codex`/`copilot`.
    for (cmd, expected_agy) in [
        (
            r#"cargo build && ./target/debug/app "$ARG""#,
            r#"justless run --hook -- cargo build && ./target/debug/app "$ARG""#,
        ),
        (
            r#"git status && echo "branch=$BRANCH""#,
            r#"justless run --hook -- git status && echo "branch=$BRANCH""#,
        ),
        (
            "cargo test && git diff > /tmp/out.patch",
            "justless run --hook -- cargo test && git diff > /tmp/out.patch",
        ),
    ] {
        let (rewritten, out) = project.client("hook-agy", cmd);
        assert_eq!(rewritten.as_deref(), Some(expected_agy), "{cmd}: {out}");
        assert_eq!(out["decision"], "ask", "{cmd}: {out}");
        let (cursor_rewritten, cursor_out) = project.client("hook-cursor", cmd);
        assert_eq!(
            cursor_rewritten.as_deref(),
            Some(expected_agy),
            "cursor: {cmd}: {cursor_out}"
        );
        assert_eq!(
            cursor_out["permission"], "ask",
            "cursor: {cmd}: {cursor_out}"
        );
        assert_eq!(
            project.client("hook-gemini", cmd).0.as_deref(),
            Some(expected_agy),
            "gemini: {cmd}"
        );
        assert!(
            project.client("hook-claude", cmd).0.is_some(),
            "claude: {cmd}"
        );
        for strict_client in ["hook-codex", "hook-copilot"] {
            assert_eq!(
                project.client(strict_client, cmd).0,
                None,
                "{strict_client} must not route {cmd}"
            );
        }
    }

    // 3. Safety rejections: dynamic `cd`, steering env assignments, command
    // substitution in env assignments, and `eval` stay 100% unwrapped across ALL clients.
    for unsafe_cmd in [
        r#"cd "$dir" && cargo test"#,
        r#"PATH="$x" cargo test"#,
        r#"PATH="$x" && cargo test"#,
        r#"export PATH="$x" && cargo test"#,
        r#"export LD_PRELOAD="$x" && cargo test"#,
        r#"export "$VAR" && cargo test"#,
        "FOO=$(id) cargo test",
        r#"FOO="$(id)" cargo test"#,
        "FOO=`id` cargo test",
        r#"FOO="${PATH:=/evil}" cargo test"#,
        r#"cargo test && eval "$x""#,
        "cargo test && source ./env.sh",
        "cargo test && $(touch x)",
        "cargo test && { cd /tmp; }",
        "cargo test &",
        "(cd src && cargo test)",
    ] {
        for &client in ALL_CLIENTS {
            let (rewritten, out) = project.client(client, unsafe_cmd);
            assert_eq!(
                rewritten, None,
                "{client} must reject unsafe command {unsafe_cmd:?}: {out}"
            );
        }
    }

    // 4. Claude Code `deny` and `ask` rules on any segment (including `$var` segments,
    // piped stages, and nested subshells/substitutions) STILL block rewriting!
    let settings = project.root.join(".claude/settings.json");
    fs::create_dir_all(settings.parent().unwrap()).unwrap();
    fs::write(
        &settings,
        serde_json::to_string_pretty(&json!({
            "permissions": {
                "allow": ["Bash(cargo test *)"],
                "ask": ["Bash(git push *)"],
                "deny": ["Bash(rm *)"]
            }
        }))
        .unwrap(),
    )
    .unwrap();

    for mode in ["default", "bypassPermissions", "auto"] {
        // Denied segment with `$tmp` must NEVER be rewritten.
        for blocked in [
            r#"cargo test && rm -rf "$tmp""#,
            r#"tmp=/var/tmp/x && cargo test && rm -rf "$tmp""#,
            r#"cargo test && echo hi | rm -rf "$tmp""#,
            r#"cargo test && echo "$(rm -rf "$tmp")""#,
            r#"cargo test && (rm -rf "$tmp")"#,
            r#"cargo test && git push origin "$BRANCH""#,
        ] {
            let ans = project.claude(mode, blocked);
            assert_eq!(
                routed(&ans),
                None,
                "claude {mode} must block {blocked:?} under deny/ask rules: {ans}"
            );
        }
    }
    // Safe mixed `$var` chain with NO denied/asked segment routes in `bypassPermissions`
    // (without `permissionDecision: "allow"`), and stays left in `default`, and in
    // `auto`, which refuses a call whose input a hook changed.
    let safe_var_chain =
        r#"tmp=/var/tmp/x && mkdir -p "$tmp" && TMPDIR="$tmp" cargo test --locked"#;
    let ans = project.claude("bypassPermissions", safe_var_chain);
    let cmd = routed(&ans).unwrap_or_else(|| panic!("claude bypassPermissions: {ans}"));
    assert!(
        cmd.contains(r#"TMPDIR="$tmp" justless run --hook --session "#),
        "claude bypassPermissions: {cmd}"
    );
    assert!(
        ans["hookSpecificOutput"]
            .get("permissionDecision")
            .is_none(),
        "claude bypassPermissions must not auto-allow dynamic var chain: {ans}"
    );
    for mode in ["default", "auto"] {
        assert_eq!(
            routed(&project.claude(mode, safe_var_chain)),
            None,
            "claude {mode} mode must leave uncovered mixed var chain as written"
        );
    }

    // 5. Antigravity Tier 1 (`decision: "allow"`) still works unchanged for plain
    // approvable commands while dynamic env assignments never get Tier 1 `allow`.
    let (plain_rewritten, plain_out) = project.client("hook-agy", "cargo test --locked");
    assert_eq!(
        plain_rewritten.as_deref(),
        Some("justless run --hook -- cargo test --locked")
    );
    assert_eq!(plain_out["decision"], "allow");
    let (dyn_rewritten, dyn_out) =
        project.client("hook-agy", r#"TMPDIR="$tmp" cargo test --locked"#);
    assert_eq!(
        dyn_rewritten.as_deref(),
        Some(r#"TMPDIR="$tmp" justless run --hook -- cargo test --locked"#)
    );
    assert_eq!(dyn_out["decision"], "ask");
}

#[cfg(unix)]
#[test]
fn container_exec_routing_preserves_approval_and_compacts_output() {
    use std::os::unix::fs::PermissionsExt;

    let project = project();

    // 1. Direct container test runs route in approval-preserving clients
    // (Antigravity Tier 2 `ask`, Claude Code, Gemini CLI, Copilot) and NEVER
    // auto-approve in Codex, Cursor, or Antigravity Tier 1 `allow`.
    for command in [
        "docker exec -w /app web pnpm exec playwright test",
        "docker compose exec -T -w /app web pnpm exec playwright test",
        "docker compose -f compose.yml exec --no-TTY --index=1 -e CI=1 web playwright test",
        "podman exec -w/app -e NO_COLOR=1 web pytest",
        "podman compose exec -T web python3 -m pytest -q",
        "docker exec web jest",
        "docker compose exec -T web vitest run",
        "podman exec web bun test",
        "docker exec -e CI=true web node --test",
        "docker compose exec -T web go test ./...",
        "docker exec web cargo test",
        "docker exec web cargo nextest run",
        "podman exec web bundle exec rspec",
        "docker compose exec -T web vendor/bin/phpunit",
        "docker exec web mix test",
        "docker exec web deno test",
    ] {
        // Antigravity CLI MUST route with `decision: "ask"` (never `"allow"`).
        let (agy_rewritten, agy_out) = project.client("hook-agy", command);
        assert_eq!(
            agy_rewritten.as_deref(),
            Some(format!("justless run --hook -- {command}").as_str()),
            "agy should wrap {command}: {agy_out}"
        );
        assert_eq!(
            agy_out["decision"], "ask",
            "agy must never auto-allow container exec {command}: {agy_out}"
        );

        // Cursor Tier 2 MUST route with `permission: "ask"` (never `"allow"`).
        let (cursor_rewritten, cursor_out) = project.client("hook-cursor", command);
        assert_eq!(
            cursor_rewritten.as_deref(),
            Some(format!("justless run --hook -- {command}").as_str()),
            "cursor should wrap {command}: {cursor_out}"
        );
        assert_eq!(
            cursor_out["permission"], "ask",
            "cursor must never auto-allow container exec {command}: {cursor_out}"
        );

        // Codex auto-approves rewrites, so it MUST leave container exec untouched.
        let (rewritten, out) = project.client("hook-codex", command);
        assert_eq!(
            rewritten, None,
            "hook-codex must not auto-approve container exec {command}: {out}"
        );

        // Claude Code (bypassPermissions), Gemini CLI, and Copilot preserve approval and route.
        let claude_ans = project.claude("bypassPermissions", command);
        assert!(
            routed(&claude_ans).is_some_and(|c| c.starts_with("justless run --hook --session ")
                && c.ends_with(&format!(" -- {command}"))),
            "claude should route {command}: {claude_ans}"
        );
        for non_approving in ["hook-gemini", "hook-copilot"] {
            let (rewritten, out) = project.client(non_approving, command);
            assert_eq!(
                rewritten.as_deref(),
                Some(format!("justless run --hook -- {command}").as_str()),
                "{non_approving} should wrap {command}: {out}"
            );
        }
    }

    // `justless rewrite` explains the exact approval contract for Agy vs Codex.
    let agy_report = project.success(&[
        "rewrite",
        "--agent",
        "agy",
        "docker compose exec -T -w /app web pnpm exec playwright test",
    ]);
    assert!(
        agy_report.contains("Antigravity CLI hook: rewritten")
            && agy_report.contains("asks Antigravity CLI to confirm the rewrite"),
        "{agy_report}"
    );
    let codex_report = project.success(&[
        "rewrite",
        "--agent",
        "codex",
        "docker compose exec -T -w /app web pnpm exec playwright test",
    ]);
    assert!(
        codex_report.starts_with("Codex hook: unchanged"),
        "{codex_report}"
    );

    // 2. Rejected container exec flags, shells, secrets, and non-test commands stay raw everywhere.
    for rejected in [
        "docker exec web env",
        "docker exec web bash",
        "docker compose exec -T web sh -c 'pytest'",
        "docker exec -it web playwright test",
        "docker exec -d web playwright test",
        "docker exec --privileged web playwright test",
        "docker exec --env-file .env web pytest",
        "docker exec -e SECRET=token web pytest",
        "docker exec -e PATH=/tmp web pytest",
        "docker exec -T web pytest",
        "docker exec web playwright test --ui",
        "docker exec web jest --watch",
        "docker exec web vitest",
        "docker compose -f ../outside.yml exec -T web pytest",
    ] {
        for &client in ALL_CLIENTS {
            let (rewritten, out) = project.client(client, rejected);
            assert_eq!(
                rewritten, None,
                "{client} must reject container exec {rejected:?}: {out}"
            );
        }
    }

    // 3. Unsafe code-execution inner flags stay rejected by Agy Tier 2 (`ask_safe`), Codex, and Cursor.
    for unsafe_inner in [
        "docker exec web pytest -p evil",
        "docker compose exec -T web go test -vettool=./evil ./...",
        "docker exec web jest --setupFiles=./evil.js",
        "docker exec web node --test --import=data:text/javascript,1",
    ] {
        for client in ["hook-agy", "hook-codex", "hook-cursor"] {
            let (rewritten, out) = project.client(client, unsafe_inner);
            assert_eq!(
                rewritten, None,
                "{client} must reject unsafe inner flag {unsafe_inner:?}: {out}"
            );
        }
    }

    // 4. End-to-end `justless run` with a stub `docker` binary compacts synthetic
    // container Playwright output and preserves the child's nonzero exit status.
    let bin_dir = project.base.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let pw_fixture = project.base.join("playwright_out.txt");
    let mut pw_raw = String::from("Running 60 tests using 4 workers\n\n");
    for i in 1..=59 {
        pw_raw.push_str(&format!(
            "  ✓  {i:02} [chromium] › tests/suite_{i:02}.spec.ts:10:5 › Feature {i:02} › renders dashboard cleanly (42ms)\n"
        ));
    }
    pw_raw.push_str(
        "  ✘  60 [chromium] › tests/nav.spec.ts:18:5 › Nav › opens dashboard (120ms)\n\n\
  1) [chromium] › tests/nav.spec.ts:18:5 › Nav › opens dashboard ──────────────────────\n\n\
    Error: expect(locator).toHaveText(expected) failed\n\n\
    Locator:  getByRole('heading')\n\
    Expected string: \"Dashboard\"\n\
    Received string: \"Login\"\n\n\
      at /app/tests/nav.spec.ts:25:43\n\n\
  1 failed\n\
    [chromium] › tests/nav.spec.ts:18:5 › Nav › opens dashboard ───────────────────────\n\
  59 passed (6.1s)\n",
    );
    fs::write(&pw_fixture, &pw_raw).unwrap();

    let docker_stub = bin_dir.join("docker");
    fs::write(
        &docker_stub,
        format!("#!/bin/sh\ncat '{}'\nexit 1\n", pw_fixture.display()),
    )
    .unwrap();
    fs::set_permissions(&docker_stub, fs::Permissions::from_mode(0o755)).unwrap();

    let path_env = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let run_out = project
        .command(&[
            "run",
            "--",
            "docker",
            "compose",
            "exec",
            "-T",
            "-w",
            "/app",
            "web",
            "pnpm",
            "exec",
            "playwright",
            "test",
        ])
        .env("PATH", &path_env)
        .output()
        .unwrap();
    assert_eq!(run_out.status.code(), Some(1), "must preserve exit 1");
    let stdout = String::from_utf8_lossy(&run_out.stdout);
    let stderr = String::from_utf8_lossy(&run_out.stderr);
    assert!(
        stdout.len() < pw_raw.len() / 2,
        "expected Playwright report compaction ({} vs {} bytes):\n{stdout}",
        stdout.len(),
        pw_raw.len()
    );
    assert!(
        stdout.contains("playwright:")
            && stdout.contains("Expected string: \"Dashboard\"")
            && stdout.contains("[stdout:"),
        "expected structured Playwright report:\n{stdout}"
    );
    assert!(
        stderr.contains("[justless run-"),
        "expected run footer on stderr:\n{stderr}"
    );

    // 5. `exclude_commands` matches both container exec prefixes and the unwrapped inner tool.
    project.write(
        ".justless.toml",
        "exclude_commands = [\"docker compose exec\"]\n",
    );
    assert_eq!(
        project
            .client(
                "hook-agy",
                "docker compose exec -T -w /app web pnpm exec playwright test",
            )
            .0,
        None
    );
    assert!(
        project
            .client(
                "hook-agy",
                "docker exec -w /app web pnpm exec playwright test"
            )
            .0
            .is_some()
    );
}

#[cfg(unix)]
#[test]
fn multi_client_parity_cursor_tier2_gemini_compact_copilot_routes_and_opencode() {
    let project = project();
    let root = &project.root;
    fs::create_dir_all(root.join("sub")).unwrap();
    project.write(
        ".justless.toml",
        concat!(
            "route_commands = [\"python3 report.py\"]\n",
            "[[filters]]\n",
            "command = [\"just\", \"build\"]\n",
            "omit = \"^Downloading \"\n",
        ),
    );

    // 1. Cursor Tier-1 ("allow") vs Tier-2 ("ask") vs unsafe rejections.
    let (t1_cmd, t1_out) = project.client("hook-cursor", "cargo test");
    assert_eq!(t1_cmd.as_deref(), Some("justless run --hook -- cargo test"));
    assert_eq!(t1_out["permission"], "allow", "{t1_out}");

    for cmd in [
        "docker exec -w /app web pnpm exec playwright test",
        "terraform plan",
        "npx eslint src",
        "uv run pytest -q",
        "poetry run pytest -q",
        "git -C sub status",
        "python3 report.py --fast",
        "just build --release",
        "cargo test && git push",
    ] {
        let (rewritten, out) = project.client("hook-cursor", cmd);
        let expected = if cmd == "cargo test && git push" {
            "justless run --hook -- cargo test && git push".to_owned()
        } else {
            format!("justless run --hook -- {cmd}")
        };
        assert_eq!(
            rewritten.as_deref(),
            Some(expected.as_str()),
            "{cmd}: {out}"
        );
        assert_eq!(
            out["permission"], "ask",
            "Cursor Tier 2 must require confirmation for {cmd}: {out}"
        );
    }
    for unsafe_cmd in [
        "rg --hostname-bin=./evil.sh foo",
        "go vet -vettool=./evil ./...",
        "cargo test --config build.rustc-wrapper=/tmp/x",
    ] {
        assert_eq!(
            project.client("hook-cursor", unsafe_cmd).0,
            None,
            "Cursor must reject unsafe {unsafe_cmd}"
        );
    }

    // 2. Copilot CLI routes `route_commands` and `[[filters]]`, rejects unsafe flags.
    for cmd in ["python3 report.py --fast", "just build --release"] {
        let (rewritten, out) = project.client("hook-copilot", cmd);
        assert_eq!(
            rewritten.as_deref(),
            Some(format!("justless run --hook -- {cmd}").as_str()),
            "Copilot should route {cmd}: {out}"
        );
    }
    assert_eq!(
        project
            .client("hook-copilot", "rg --hostname-bin=./evil.sh foo")
            .0,
        None
    );

    // 3. Gemini CLI `SessionStart` with `source: "compact"` forgets `seen::Memory`
    //    and returns the pre-compaction activity handoff.
    let lib_src = "pub fn fn_0(n: usize) -> usize {\n\
         \x20   let s1 = n + 1;\n\
         \x20   let s2 = s1 * 2;\n\
         \x20   let s3 = s2 + 3;\n\
         \x20   let s4 = s3 * 4;\n\
         \x20   let s5 = s4 + 5;\n\
         \x20   let s6 = s5 * 6;\n\
         \x20   let s7 = s6 + 7;\n\
         \x20   let s8 = s7 * 8;\n\
         \x20   let s9 = s8 + 9;\n\
         \x20   s9\n\
         }\n";
    project.write("src/lib.rs", lib_src);
    // Run `justless context` via Gemini's session injection to populate `seen::Memory`.
    let before_ctx = json!({
        "hook_event_name": "BeforeTool",
        "tool_name": "run_shell_command",
        "session_id": "gem-sess-99",
        "cwd": root,
        "tool_input": {"command": "justless context --symbol fn_0"}
    });
    let ctx_hook = project.hook(&["hook-gemini", "before-command"], &before_ctx);
    let ctx_cmd = ctx_hook["hookSpecificOutput"]["tool_input"]["command"]
        .as_str()
        .expect("gemini should attach --session to justless context");
    let sess_token = ctx_cmd.rsplit_once(" --session ").unwrap().1;
    let first_ctx = project.success(&["context", "--symbol", "fn_0", "--session", sess_token]);
    assert!(first_ctx.contains("pub fn fn_0("), "{first_ctx}");
    let second_ctx = project.success(&["context", "--symbol", "fn_0", "--session", sess_token]);
    assert!(
        second_ctx.contains("unchanged since you read it"),
        "{second_ctx}"
    );

    // Record a run so the handoff has activity to report.
    project.success(&["run", "--", "rustc", "--version"]);

    let compact_in = json!({
        "hook_event_name": "SessionStart",
        "source": "compact",
        "session_id": "gem-sess-99",
        "cwd": root,
    });
    let compact_out = project.hook(&["hook-gemini", "session-start"], &compact_in);
    let handoff = compact_out["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .expect("Gemini source=compact should inject compaction handoff");
    assert!(
        handoff.starts_with("Justless activity from before compaction."),
        "{handoff}"
    );
    assert!(
        handoff.contains("rustc") && handoff.contains("src/lib.rs"),
        "{handoff}"
    );

    // After `/compress`, `seen::Memory` was forgotten so reading `fn_0` prints full body again.
    let after_ctx = project.success(&["context", "--symbol", "fn_0", "--session", sess_token]);
    assert!(
        after_ctx.contains("let s5 = s4 + 5;")
            && !after_ctx.contains("unchanged since you read it"),
        "{after_ctx}"
    );

    // 4. OpenCode plugin (`integrations/opencode.js`): `review` in `READONLY` and
    //    failing bash/shell output compaction preserving exit code in metadata & footer.
    if Command::new("node").arg("--version").output().is_ok() {
        let plugin_path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("integrations/opencode.js");
        let plugin_url = format!("file://{}", plugin_path.display());

        // Initialize a git repo so `justless review` succeeds through the OpenCode tool.
        for args in [
            &["init", "-q"][..],
            &["config", "user.email", "t@example.com"],
            &["config", "user.name", "Test"],
            &["add", "."],
            &["commit", "-qm", "init"],
        ] {
            assert!(
                Command::new("git")
                    .args(args)
                    .current_dir(root)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        project.write(
            "src/lib.rs",
            &format!("{lib_src}pub fn added_for_review() -> usize {{ 99 }}\n"),
        );

        let js = r#"
            const plugin = (await import(process.env.PLUGIN)).default;
            let addedTool;
            let afterHook;
            await plugin.setup({
              location: { directory: process.env.PROJECT },
              tool: {
                hook: async (name, cb) => { if (name === "execute.after") afterHook = cb; },
                transform: async (cb) => { cb({ add: (t) => { addedTool = t; } }); },
              },
              session: { hook: async () => {} },
            });

            // Check `review` is in the tool enum and executes cleanly.
            const hasReview = addedTool.input.properties.command.enum.includes("review");
            const reviewRes = await addedTool.execute({ command: "review", args: [] }, {});

            // Build failing cargo test output (> 4 KB) for v1 & v2 after-tool hooks.
            let failText = "running 180 tests\n";
            for (let i = 1; i <= 179; i++) {
              failText += `test suite::case_${String(i).padStart(3, "0")} ... ok\n`;
            }
            failText +=
              "test suite::fails_checkout ... FAILED\n\nfailures:\n\n" +
              "---- suite::fails_checkout stdout ----\n" +
              "thread 'suite::fails_checkout' panicked at src/lib.rs:1:1:\n" +
              "assertion `left == right` failed\n  left: 42\n right: 0\n\n" +
              "failures:\n    suite::fails_checkout\n\n" +
              "test result: FAILED. 179 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.42s\n";

            // v1 failing bash (`metadata.exit = 101`)
            const v1Hooks = await plugin.server({ directory: process.env.PROJECT });
            const v1Out = { output: failText, metadata: { exit: 101 } };
            await v1Hooks["tool.execute.after"](
              { tool: "bash", sessionID: "oc-1", args: { command: "cargo test" } },
              v1Out,
            );

            // v2 failing shell (`output.exitCode = 101`)
            const v2Event = {
              status: "completed",
              tool: "shell",
              sessionID: "oc-2",
              input: { command: "cargo test" },
              result: {
                content: failText,
                metadata: { exit: 101 },
                output: { exitCode: 101, truncated: false },
              },
            };
            await afterHook(v2Event);

            // v2 tool error (`status: "error"`) stays untouched
            const v2Err = {
              status: "error",
              tool: "shell",
              sessionID: "oc-3",
              input: { command: "cargo test" },
              result: { content: failText, metadata: { error: "spawn failed" }, output: {} },
            };
            await afterHook(v2Err);

            console.log(JSON.stringify({
              hasReview,
              reviewContent: reviewRes.content,
              rawLen: failText.length,
              v1Output: v1Out.output,
              v1Exit: v1Out.metadata.exit,
              v2Output: v2Event.result.content,
              v2ExitCode: v2Event.result.output.exitCode,
              v2MetaExit: v2Event.result.metadata.exit,
              v2ErrUnchanged: v2Err.result.content === failText,
            }));
        "#;
        let out = Command::new("node")
            .args(["--input-type=module", "-e", js])
            .env("PLUGIN", &plugin_url)
            .env("PROJECT", root)
            .env("JUSTLESS_BIN", env!("CARGO_BIN_EXE_justless"))
            .env("HOME", project.home())
            .env("XDG_STATE_HOME", project.home().join(".local/state"))
            .env_remove("JUSTLESS_DISABLE")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "node failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let res: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(res["hasReview"], true, "{res}");
        assert!(
            res["reviewContent"]
                .as_str()
                .unwrap()
                .contains("added_for_review"),
            "{res}"
        );
        let raw_len = res["rawLen"].as_u64().unwrap() as usize;
        let v1_out = res["v1Output"].as_str().unwrap();
        assert!(v1_out.len() * 2 < raw_len, "{v1_out}");
        assert!(v1_out.contains("suite::fails_checkout"), "{v1_out}");
        assert!(v1_out.contains("· exit 101]"), "{v1_out}");
        assert_eq!(res["v1Exit"], 101);

        let v2_out = res["v2Output"].as_str().unwrap();
        assert!(v2_out.len() * 2 < raw_len, "{v2_out}");
        assert!(v2_out.contains("suite::fails_checkout"), "{v2_out}");
        assert!(v2_out.contains("· exit 101]"), "{v2_out}");
        assert_eq!(res["v2ExitCode"], 101);
        assert_eq!(res["v2MetaExit"], 101);
        assert_eq!(res["v2ErrUnchanged"], true);
    }
}

#[cfg(unix)]
#[test]
fn mcp_batch_expand_and_readonly_flags_work_end_to_end() {
    let project = project();
    let root = &project.root;
    project.write(
        "src/a.rs",
        "pub fn alpha_fn() -> i32 {\n    111\n}\n\npub fn helper_a() -> i32 {\n    alpha_fn()\n}\n",
    );
    project.write(
        "src/b.rs",
        "pub fn beta_fn() -> i32 {\n    222\n}\n\npub fn call_alpha() -> i32 {\n    crate::a::alpha_fn()\n}\n",
    );
    project.write("src/nested/deep/c.rs", "pub fn deep_fn() -> i32 { 333 }\n");

    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "t@example.com"],
        &["config", "user.name", "Test"],
        &["add", "."],
        &["commit", "-qm", "init"],
    ] {
        assert!(
            Command::new("git")
                .args(args)
                .current_dir(root)
                .status()
                .unwrap()
                .success()
        );
    }
    // Stage a change in `src/a.rs` and leave an unstaged edit in `src/b.rs`.
    project.write(
        "src/a.rs",
        "pub fn alpha_fn() -> i32 {\n    112\n}\n\npub fn helper_a() -> i32 {\n    alpha_fn()\n}\n",
    );
    assert!(
        Command::new("git")
            .args(["add", "src/a.rs"])
            .current_dir(root)
            .status()
            .unwrap()
            .success()
    );
    project.write(
        "src/b.rs",
        "pub fn beta_fn() -> i32 {\n    223\n}\n\npub fn call_alpha() -> i32 {\n    crate::a::alpha_fn()\n}\n",
    );

    let req = |id: &str, name: &str, arguments: Value| {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": {"name": name, "arguments": arguments}
        })
        .to_string()
    };
    let lines = [
        json!({
            "jsonrpc": "2.0",
            "id": "init",
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "t", "version": "1"}
            }
        })
        .to_string(),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}).to_string(),
        json!({"jsonrpc": "2.0", "id": "list", "method": "tools/list", "params": {}}).to_string(),
        req(
            "batch-expand",
            "expand",
            json!({"targets": ["src/a.rs:alpha_fn", "src/b.rs:L1-3"]}),
        ),
        req(
            "bad-expand",
            "expand",
            json!({"targets": ["../outside.rs:L1-2"]}),
        ),
        req(
            "query-ex",
            "query",
            json!({"symbol": "alpha_fn", "exclude": ["src/b.rs"]}),
        ),
        req("read-depth", "read", json!({"file": "src", "depth": 1})),
        req(
            "aff-staged",
            "affected",
            json!({"changes": true, "staged": true}),
        ),
        req("rev-staged", "review", json!({"staged": true})),
        req("stats-days", "stats", json!({"days": 14, "sessions": true})),
    ];

    let mut child = project
        .command(&["mcp", "--root", root.to_str().unwrap()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut stdin = child.stdin.take().unwrap();
        for line in &lines {
            writeln!(stdin, "{line}").unwrap();
        }
    }
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "mcp failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let replies: Vec<Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let get = |id: &str| replies.iter().find(|r| r["id"] == id).unwrap();
    let ok_text = |id: &str| {
        let r = get(id);
        assert_eq!(r["result"]["isError"], false, "{id}: {r:#}");
        r["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_owned()
    };

    let list_bytes = serde_json::to_string(&get("list")["result"]["tools"])
        .unwrap()
        .len();
    assert!(
        list_bytes < 6_200,
        "tools/list must stay < 6,200 B, got {list_bytes}"
    );

    let expanded = ok_text("batch-expand");
    assert!(
        expanded.contains("src/a.rs")
            && expanded.contains("112")
            && expanded.contains("src/b.rs")
            && expanded.contains("223"),
        "{expanded}"
    );
    let bad = get("bad-expand");
    assert_eq!(bad["result"]["isError"], true, "{bad:#}");
    assert!(
        bad["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("workspace-relative"),
        "{bad:#}"
    );

    let queried = ok_text("query-ex");
    assert!(queried.contains("src/a.rs"), "{queried}");
    assert!(
        !queried.contains("call_alpha"),
        "query --exclude src/b.rs should omit src/b.rs caller: {queried}"
    );

    let read_d1 = ok_text("read-depth");
    assert!(
        read_d1.contains("a.rs") && read_d1.contains("alpha_fn"),
        "{read_d1}"
    );
    assert!(
        !read_d1.contains("deep_fn"),
        "read --depth 1 should not recurse into src/nested/deep/c.rs: {read_d1}"
    );

    let aff = ok_text("aff-staged");
    assert!(aff.contains("alpha_fn"), "{aff}");
    assert!(!aff.contains("beta_fn"), "staged only: {aff}");

    let rev = ok_text("rev-staged");
    assert!(rev.contains("src/a.rs"), "{rev}");
    assert!(!rev.contains("src/b.rs"), "staged only: {rev}");

    let _stats = ok_text("stats-days");
}

#[cfg(unix)]
#[test]
fn cursor_before_read_file_and_pre_compact_hooks() {
    let project = project();
    let root = &project.root;

    // 1. Additive install onto an existing `.cursor/hooks.json` that already has
    //    `sessionStart` + `preToolUse` plus a user hook adds `beforeReadFile` & `preCompact`.
    project.write(
        ".cursor/hooks.json",
        &serde_json::to_string_pretty(&json!({
            "version": 1,
            "hooks": {
                "afterFileEdit": [{"command": "my-fmt"}],
                "sessionStart": [{"command": "justless hook-cursor session-start", "timeout": 60}],
                "preToolUse": [{"command": "justless hook-cursor before-command", "matcher": "Shell", "timeout": 5}]
            }
        }))
        .unwrap(),
    );
    project.success(&["init", "--hooks", "--agent", "cursor"]);
    let cfg: Value = serde_json::from_str(&project.read(".cursor/hooks.json")).unwrap();
    assert_eq!(
        cfg["hooks"]["afterFileEdit"],
        json!([{"command": "my-fmt"}])
    );
    assert_eq!(
        cfg["hooks"]["beforeReadFile"],
        json!([{"command": "justless hook-cursor before-read", "timeout": 5}])
    );
    assert_eq!(
        cfg["hooks"]["preCompact"],
        json!([{"command": "justless hook-cursor pre-compact", "timeout": 10}])
    );

    // 2. `beforeReadFile` outlines large workspace file, 1-shot retry allows,
    //    secrets fail open, and `lossless_only` allows.
    let big = synthetic_rust_file(30, 21);
    project.write("src/big.rs", &big);
    let mut secret_big = synthetic_rust_file(30, 21);
    secret_big.push_str("pub const KEY: &str = \"ghp_A7bK9mQ2xR4vL8nP1wZ6cT3yF5hJ0dS8eU2g\";\n");
    project.write("src/secret.rs", &secret_big);

    let read_req = |file: &str, conv: &str| {
        json!({
            "hook_event_name": "beforeReadFile",
            "conversation_id": conv,
            "workspace_roots": [root],
            "file_path": root.join(file),
        })
    };
    let denied = project.hook(
        &["hook-cursor", "before-read"],
        &read_req("src/big.rs", "cur-conv-1"),
    );
    assert_eq!(denied["permission"], "deny", "{denied}");
    let msg = denied["agent_message"].as_str().unwrap();
    assert!(msg.contains("Justless outline of src/big.rs"), "{msg}");
    assert!(msg.contains("function func_0"), "{msg}");
    assert!(root.join(".justless/cursor-reads").is_dir());
    assert!(!project.home().join(".justless").exists());

    // Exact 1-shot retry bypasses immediately.
    let allowed = project.hook(
        &["hook-cursor", "before-read"],
        &read_req("src/big.rs", "cur-conv-1"),
    );
    assert_eq!(allowed["permission"], "allow", "{allowed}");

    // Small file and secret-bearing file allow immediately.
    let small = project.hook(
        &["hook-cursor", "before-read"],
        &read_req("src/main.rs", "cur-conv-1"),
    );
    assert_eq!(small["permission"], "allow", "{small}");
    let secret = project.hook(
        &["hook-cursor", "before-read"],
        &read_req("src/secret.rs", "cur-conv-2"),
    );
    assert_eq!(secret["permission"], "allow", "{secret}");

    // 3. `preCompact` forgets `seen::Memory` for the Cursor session.
    let lib_src = "pub fn cur_target(n: usize) -> usize {\n\
         \x20   let a = n + 1;\n\
         \x20   let b = a * 2;\n\
         \x20   let c = b + 3;\n\
         \x20   let d = c * 4;\n\
         \x20   let e = d + 5;\n\
         \x20   let f = e * 6;\n\
         \x20   let g = f + 7;\n\
         \x20   g\n\
         }\n";
    project.write("src/lib.rs", lib_src);
    let before_ctx = json!({
        "tool_name": "Shell",
        "conversation_id": "cur-compact-1",
        "cwd": root,
        "tool_input": {"command": "justless context --symbol cur_target", "working_directory": root}
    });
    let ctx_hook = project.hook(&["hook-cursor", "before-command"], &before_ctx);
    let ctx_cmd = ctx_hook["updated_input"]["command"]
        .as_str()
        .expect("cursor attaches --session to justless context");
    let sess_token = ctx_cmd.rsplit_once(" --session ").unwrap().1;
    let first = project.success(&["context", "--symbol", "cur_target", "--session", sess_token]);
    assert!(first.contains("let e = d + 5;"), "{first}");
    let second = project.success(&["context", "--symbol", "cur_target", "--session", sess_token]);
    assert!(second.contains("unchanged since you read it"), "{second}");

    let compact = project.hook(
        &["hook-cursor", "pre-compact"],
        &json!({
            "hook_event_name": "preCompact",
            "conversation_id": "cur-compact-1",
            "workspace_roots": [root],
            "trigger": "auto"
        }),
    );
    assert_eq!(compact, json!({}));
    let after = project.success(&["context", "--symbol", "cur_target", "--session", sess_token]);
    assert!(
        after.contains("let e = d + 5;") && !after.contains("unchanged since you read it"),
        "{after}"
    );

    // 4. `init --remove --agent cursor` cleanly removes all 4 Justless hooks while preserving user hook.
    project.success(&["init", "--remove", "--agent", "cursor"]);
    let left: Value = serde_json::from_str(&project.read(".cursor/hooks.json")).unwrap();
    assert_eq!(
        left,
        json!({"version": 1, "hooks": {"afterFileEdit": [{"command": "my-fmt"}]}})
    );
}

#[cfg(unix)]
#[test]
fn gemini_before_read_and_after_edit_syntax_check_hooks() {
    let project = project();
    let root = &project.root;

    // 1. Additive install onto an existing `.gemini/settings.json` with older 2-hook install.
    project.write(
        ".gemini/settings.json",
        &serde_json::to_string_pretty(&json!({
            "theme": "Dracula",
            "hooks": {
                "SessionStart": [{"hooks": [{"type": "command", "name": "justless-session-start", "command": "justless hook-gemini session-start", "timeout": 60000}]}],
                "BeforeTool": [{"matcher": "^run_shell_command$", "hooks": [{"type": "command", "name": "justless-before-command", "command": "justless hook-gemini before-command", "timeout": 5000}]}]
            }
        }))
        .unwrap(),
    );
    project.success(&["init", "--hooks", "--agent", "gemini"]);
    let cfg: Value = serde_json::from_str(&project.read(".gemini/settings.json")).unwrap();
    assert_eq!(cfg["theme"], "Dracula");
    assert_eq!(cfg["hooks"]["BeforeTool"].as_array().unwrap().len(), 2);
    assert_eq!(cfg["hooks"]["BeforeTool"][1]["matcher"], "^read_file$");
    assert_eq!(
        cfg["hooks"]["BeforeTool"][1]["hooks"][0]["command"],
        "justless hook-gemini before-read"
    );
    assert_eq!(
        cfg["hooks"]["AfterTool"][0]["matcher"],
        "^(write_file|replace)$"
    );
    assert_eq!(
        cfg["hooks"]["AfterTool"][0]["hooks"][0]["command"],
        "justless hook-gemini after-edit"
    );

    // 2. `BeforeTool` on `read_file`: outlines large file, 1-shot retry allows (`{}`),
    //    small ranged read allows, secret fails open.
    let big = synthetic_rust_file(30, 21);
    project.write("src/big.rs", &big);
    let read_in = |args: Value, sess: &str| {
        json!({
            "hook_event_name": "BeforeTool",
            "tool_name": "read_file",
            "session_id": sess,
            "cwd": root,
            "tool_input": args
        })
    };
    let denied = project.hook(
        &["hook-gemini", "before-read"],
        &read_in(json!({"file_path": "src/big.rs"}), "gem-r1"),
    );
    assert_eq!(denied["decision"], "deny", "{denied}");
    let reason = denied["reason"].as_str().unwrap();
    assert!(
        reason.contains("Justless outline of src/big.rs"),
        "{reason}"
    );
    assert!(root.join(".justless/gemini-reads").is_dir());

    // Exact 1-shot retry allows (`{}`).
    assert_eq!(
        project.hook(
            &["hook-gemini", "before-read"],
            &read_in(json!({"file_path": "src/big.rs"}), "gem-r1"),
        ),
        json!({})
    );
    // Bounded small range (`offset` + `limit` <= 150) passes through.
    assert_eq!(
        project.hook(
            &["hook-gemini", "before-read"],
            &read_in(
                json!({"file_path": "src/big.rs", "offset": 1, "limit": 80}),
                "gem-r2",
            ),
        ),
        json!({})
    );

    // 3. `AfterTool` on `write_file` / `replace`: returns `hookSpecificOutput.additionalContext`
    //    on syntax parse errors and `{}` on valid code (never replaces tool output!).
    project.write(
        "src/broken.rs",
        "pub fn oops(x: usize -> usize {\n    x + 1\n}\n",
    );
    let after_broken = project.hook(
        &["hook-gemini", "after-edit"],
        &json!({
            "hook_event_name": "AfterTool",
            "tool_name": "write_file",
            "session_id": "gem-e1",
            "cwd": root,
            "tool_input": {"file_path": "src/broken.rs", "content": "pub fn oops(x: usize -> usize {\n    x + 1\n}\n"},
            "tool_response": {}
        }),
    );
    assert_eq!(
        after_broken["hookSpecificOutput"]["hookEventName"],
        "AfterTool"
    );
    let ctx = after_broken["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .expect("expected parse-check additionalContext");
    assert!(
        ctx.starts_with("Justless parse check: after this write_file, src/broken.rs:"),
        "{ctx}"
    );
    assert!(
        after_broken["hookSpecificOutput"]
            .get("updatedToolOutput")
            .is_none(),
        "Gemini AfterTool must never attempt unverified output replacement: {after_broken}"
    );

    // `replace` introducing a syntax error into a valid file reports cleanly.
    project.write(
        "src/ok.rs",
        "pub fn clean(x: usize) -> usize {\n    x + (1\n}\n",
    );
    let after_replace = project.hook(
        &["hook-gemini", "after-edit"],
        &json!({
            "hook_event_name": "AfterTool",
            "tool_name": "replace",
            "session_id": "gem-e1",
            "cwd": root,
            "tool_input": {
                "file_path": "src/ok.rs",
                "old_string": "x + 1",
                "new_string": "x + (1"
            },
            "tool_response": {}
        }),
    );
    let rctx = after_replace["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .expect("expected replace parse-check note");
    assert!(
        rctx.contains("Justless parse check: after this replace")
            && rctx.contains("The file parsed before it."),
        "{rctx}"
    );

    // Valid code and failed tool responses return `{}`.
    project.write(
        "src/ok.rs",
        "pub fn clean(x: usize) -> usize {\n    x + 1\n}\n",
    );
    assert_eq!(
        project.hook(
            &["hook-gemini", "after-edit"],
            &json!({
                "hook_event_name": "AfterTool",
                "tool_name": "write_file",
                "cwd": root,
                "tool_input": {"file_path": "src/ok.rs"},
                "tool_response": {}
            }),
        ),
        json!({})
    );
    assert_eq!(
        project.hook(
            &["hook-gemini", "after-edit"],
            &json!({
                "hook_event_name": "AfterTool",
                "tool_name": "write_file",
                "cwd": root,
                "tool_input": {"file_path": "src/broken.rs"},
                "tool_response": {"error": "write failed"}
            }),
        ),
        json!({})
    );

    // 4. `init --remove --agent gemini` removes all 4 hooks and keeps `"theme": "Dracula"`.
    project.success(&["init", "--remove", "--agent", "gemini"]);
    let left: Value = serde_json::from_str(&project.read(".gemini/settings.json")).unwrap();
    assert_eq!(left, json!({"theme": "Dracula"}));
}

#[cfg(unix)]
#[test]
fn windsurf_and_kiro_hooks_init_execute_doctor_and_remove() {
    let project = project();
    let root = &project.root;

    // 1. Dry-run previews both Windsurf and Kiro hook files without writing anything.
    let dry = project.success(&[
        "init",
        "--dry-run",
        "--hooks",
        "--agent",
        "windsurf",
        "--agent",
        "kiro",
    ]);
    assert!(dry.contains("[create] .windsurf/hooks.json"), "{dry}");
    assert!(
        dry.contains("[create] .windsurf/rules/justless.md"),
        "{dry}"
    );
    assert!(dry.contains("[create] .kiro/hooks/justless.json"), "{dry}");
    assert!(dry.contains("[create] .kiro/steering/justless.md"), "{dry}");
    assert!(!root.join(".windsurf").exists());
    assert!(!root.join(".kiro").exists());
    assert!(!root.join(".justless").exists());

    // 2. `init --hooks` writes both configs and is idempotent on repeat.
    project.success(&["init", "--hooks", "--agent", "windsurf", "--agent", "kiro"]);
    let ws_cfg: Value = serde_json::from_str(&project.read(".windsurf/hooks.json")).unwrap();
    assert_eq!(
        ws_cfg["hooks"]["pre_read_code"],
        json!([{"command": "justless hook-windsurf before-read", "show_output": true}])
    );
    assert_eq!(
        ws_cfg["hooks"]["post_read_code"],
        json!([{"command": "justless hook-windsurf after-read", "show_output": false}])
    );
    assert_eq!(
        ws_cfg["hooks"]["post_write_code"],
        json!([{"command": "justless hook-windsurf after-edit", "show_output": true}])
    );

    let kiro_cfg: Value = serde_json::from_str(&project.read(".kiro/hooks/justless.json")).unwrap();
    assert_eq!(kiro_cfg["version"], "v1");
    assert_eq!(
        kiro_cfg["hooks"]["SessionStart"],
        json!([{"command": "justless hook-kiro session-start"}])
    );
    assert_eq!(
        kiro_cfg["hooks"]["PreToolUse"],
        json!([{"command": "justless hook-kiro before-read", "matcher": "read"}])
    );

    // 3. Windsurf runtime hooks:
    //    - `before-read`: exit 2 + outline on stderr; exact 1-shot retry exits 0.
    let big = synthetic_rust_file(35, 21);
    project.write("src/big.rs", &big);
    let ws_read = json!({
        "agent_action_name": "pre_read_code",
        "trajectory_id": "ws-traj-1",
        "tool_info": {"file_path": root.join("src/big.rs")}
    });
    let ws_deny = project.hook_output(&["hook-windsurf", "before-read"], &ws_read);
    assert_eq!(ws_deny.status.code(), Some(2));
    let ws_err = String::from_utf8_lossy(&ws_deny.stderr);
    assert!(
        ws_err.contains("Justless outline of src/big.rs") && ws_err.contains("function func_0"),
        "{ws_err}"
    );
    assert!(root.join(".justless/windsurf-reads").is_dir());

    let ws_retry = project.hook_output(&["hook-windsurf", "before-read"], &ws_read);
    assert_eq!(ws_retry.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&ws_retry.stderr).is_empty());

    //    - `after-read`: records read in history for `resume` when `.justless/` exists.
    let ws_after = project.hook_output(
        &["hook-windsurf", "after-read"],
        &json!({
            "agent_action_name": "post_read_code",
            "trajectory_id": "ws-traj-1",
            "tool_info": {"file_path": root.join("src/main.rs")}
        }),
    );
    assert_eq!(ws_after.status.code(), Some(0));
    let resume = project.success(&["resume"]);
    assert!(resume.contains("src/main.rs"), "{resume}");

    //    - `after-edit`: non-blocking syntax check (exits 0, writes note to stderr on parse error).
    project.write("src/bad.rs", "pub fn broken(x: i32 -> i32 { x }\n");
    let ws_edit = project.hook_output(
        &["hook-windsurf", "after-edit"],
        &json!({
            "agent_action_name": "post_write_code",
            "tool_info": {"file_path": root.join("src/bad.rs")}
        }),
    );
    assert_eq!(ws_edit.status.code(), Some(0));
    let ws_edit_err = String::from_utf8_lossy(&ws_edit.stderr);
    assert!(
        ws_edit_err.contains("Justless parse check:") && ws_edit_err.contains("src/bad.rs"),
        "{ws_edit_err}"
    );
    // Clean file produces empty stderr and exit 0.
    let ws_clean = project.hook_output(
        &["hook-windsurf", "after-edit"],
        &json!({
            "agent_action_name": "post_write_code",
            "tool_info": {"file_path": root.join("src/main.rs")}
        }),
    );
    assert_eq!(ws_clean.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&ws_clean.stderr).is_empty());
    fs::remove_file(root.join("src/bad.rs")).unwrap();

    // 4. Kiro runtime hooks:
    //    - `session-start`: prints `startup(workspace)` resume + code-graph readiness brief to stdout.
    let kiro_start = project.hook_output(
        &["hook-kiro", "session-start"],
        &json!({"hook_event_name": "SessionStart", "cwd": root}),
    );
    assert_eq!(kiro_start.status.code(), Some(0));
    let kiro_start_out = String::from_utf8_lossy(&kiro_start.stdout);
    assert!(
        kiro_start_out.contains("resume` lists earlier runs and reads.")
            && kiro_start_out.contains("Graph:"),
        "{kiro_start_out}"
    );

    //    - `before-read`: exit 2 + outline on stderr; exact 1-shot retry exits 0.
    let kiro_read = json!({
        "hook_event_name": "PreToolUse",
        "session_id": "kiro-s1",
        "cwd": root,
        "tool_name": "read",
        "tool_input": {"path": "src/big.rs"}
    });
    let kiro_deny = project.hook_output(&["hook-kiro", "before-read"], &kiro_read);
    assert_eq!(kiro_deny.status.code(), Some(2));
    let kiro_err = String::from_utf8_lossy(&kiro_deny.stderr);
    assert!(
        kiro_err.contains("Justless outline of src/big.rs") && kiro_err.contains("function func_0"),
        "{kiro_err}"
    );
    assert!(root.join(".justless/kiro-reads").is_dir());

    let kiro_retry = project.hook_output(&["hook-kiro", "before-read"], &kiro_read);
    assert_eq!(kiro_retry.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&kiro_retry.stderr).is_empty());

    //    - Unknown mode and `JUSTLESS_DISABLE=1` fail open with exit 0.
    let unknown = project.hook_output(&["hook-kiro", "unknown-mode"], &json!({}));
    assert_eq!(unknown.status.code(), Some(0));
    let disabled = project
        .command(&["hook-kiro", "before-read"])
        .env("JUSTLESS_DISABLE", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let disabled_out = disabled.wait_with_output().unwrap();
    assert_eq!(disabled_out.status.code(), Some(0));
    assert!(disabled_out.stdout.is_empty() && disabled_out.stderr.is_empty());

    // 5. `doctor` validates both Windsurf and Kiro hook files cleanly.
    let doctor_out = String::from_utf8_lossy(&project.cli(&["doctor"]).stdout).into_owned();
    assert!(
        doctor_out.contains("✓ Hooks: .windsurf/hooks.json has all 3 Justless hooks"),
        "{doctor_out}"
    );
    assert!(
        doctor_out.contains("✓ Hooks: .kiro/hooks/justless.json has both Justless hooks"),
        "{doctor_out}"
    );

    // 6. `init --remove` cleanly undoes both Windsurf and Kiro (files & created dirs).
    project.success(&["init", "--remove"]);
    assert!(!root.join(".windsurf").exists());
    assert!(!root.join(".kiro").exists());
}
