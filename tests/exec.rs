//! `justless exec`: scripts over large data, with archived output, a time limit and
//! intent-ranked previews.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;

/// A workspace root and its canonical path, which is what the binary reports.
fn workspace() -> (TempDir, PathBuf) {
    let directory = TempDir::new().unwrap();
    fs::write(directory.path().join(".justless.toml"), "").unwrap();
    let root = directory.path().canonicalize().unwrap();
    (directory, root)
}

fn justless(cwd: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_justless"));
    command
        .current_dir(cwd)
        .env_remove("JUSTLESS_SESSION")
        .env_remove("JUSTLESS_FILE")
        .env_remove("NO_COLOR");
    command
}

fn cli(cwd: &Path, args: &[&str]) -> Output {
    justless(cwd).args(args).output().unwrap()
}

fn exec(cwd: &Path, args: &[&str]) -> Output {
    justless(cwd).arg("exec").args(args).output().unwrap()
}

fn sh(cwd: &Path, script: &str) -> Output {
    exec(cwd, &["--lang", "sh", script])
}

fn exec_with_stdin(cwd: &Path, args: &[&str], input: &[u8]) -> Output {
    let mut child = justless(cwd)
        .arg("exec")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // A script that never reads its stdin may exit before all of it is written.
    let _ = child.stdin.take().unwrap().write_all(input);
    child.wait_with_output().unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[track_caller]
fn contains(text: &str, needle: &str) {
    assert!(text.contains(needle), "{needle:?} not in:\n{text}");
}

#[track_caller]
fn starts(text: &str, prefix: &str) {
    assert!(
        text.starts_with(prefix),
        "{prefix:?} does not start:\n{text}"
    );
}

#[track_caller]
fn ends(text: &str, suffix: &str) {
    assert!(text.ends_with(suffix), "{suffix:?} does not end:\n{text}");
}

fn words(text: &str) -> Vec<&str> {
    text.split_whitespace().collect()
}

fn history(root: &Path) -> String {
    stdout(&cli(root, &["history"]))
}

/// The run ID in the footer, as in `[justless run-… · exit 1]`.
fn run_id(output: &Output) -> String {
    let text = stderr(output);
    let start = text.find("[justless run-").expect("run footer") + "[justless ".len();
    text[start..].split([' ', ']']).next().unwrap().to_owned()
}

/// IDs of recorded runs.
fn runs(root: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(root.join(".justless/runs")) else {
        return Vec::new();
    };
    entries
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.join("record.json").is_file())
        .map(|path| path.file_name().unwrap().to_str().unwrap().to_owned())
        .collect()
}

/// The one run recorded since `before`, which a verbatim success does not name.
fn new_run(root: &Path, before: &[String]) -> String {
    let added: Vec<_> = runs(root)
        .into_iter()
        .filter(|id| !before.contains(id))
        .collect();
    assert_eq!(added.len(), 1, "{added:?}");
    added[0].clone()
}

fn record(root: &Path, id: &str) -> Value {
    let path = root.join(".justless/runs").join(id).join("record.json");
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

fn run_directories(root: &Path) -> usize {
    fs::read_dir(root.join(".justless/runs")).map_or(0, |entries| entries.count())
}

fn have(program: &str) -> bool {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path).any(|directory| directory.join(program).is_file())
}

/// Whether a process exists, polled for up to two seconds until it is gone. A zombie
/// waiting for its reaper counts as gone.
#[cfg(unix)]
fn alive(pid: &str) -> bool {
    let check = format!(
        "kill -0 {pid} 2>/dev/null || exit 1; s=$(ps -o stat= -p {pid} 2>/dev/null) && case \"$s\" in *Z*) exit 1;; esac; exit 0"
    );
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let exists = Command::new("sh")
            .args(["-c", &check])
            .status()
            .unwrap()
            .success();
        if !exists || Instant::now() > deadline {
            return exists;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Whether the process whose ID the script wrote to `file` is gone.
#[cfg(unix)]
fn stopped(root: &Path, file: &str) -> bool {
    !alive(fs::read_to_string(root.join(file)).unwrap().trim())
}

const NUMBERED: &str = "i=1; while [ $i -le 3000 ]; do echo \"line $i ok\"; i=$((i + 1)); done";

#[test]
fn inline_sh_prints_only_script_output_and_archives_the_run() {
    let (_directory, root) = workspace();
    let output = sh(&root, "echo hi; echo oops >&2; exit 3");
    assert_eq!(output.status.code(), Some(3), "{}", stderr(&output));
    assert_eq!(stdout(&output), "hi\n");
    // The agent footer, not the footer printed for a person.
    let id = run_id(&output);
    assert_eq!(stderr(&output), format!("oops\n[justless {id} · exit 3]\n"));

    let replay = cli(&root, &["log", &id, "--stream", "stdout"]);
    assert_eq!(replay.stdout, b"hi\n");
    let replay = cli(&root, &["log", &id, "--stream", "stderr"]);
    assert_eq!(replay.stderr, b"oops\n");
    contains(&history(&root), &format!("{id} · exec sh · exit 3"));
    let stats: Value = serde_json::from_slice(&cli(&root, &["stats", "--json"]).stdout).unwrap();
    let families: Vec<_> = stats["commands"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["family"].as_str().unwrap())
        .collect();
    assert_eq!(families, ["exec sh"]);
    // Hooks did not route the run, so `doctor` and the status line do not count it.
    let record = record(&root, &id);
    assert_eq!(record["hook"], false, "{record}");
    assert_eq!(record["family"], "exec sh", "{record}");
}

#[test]
fn output_that_fits_is_shown_verbatim_without_a_footer() {
    let (_directory, root) = workspace();
    let output = sh(&root, "echo ok");
    assert!(output.status.success());
    assert_eq!(stdout(&output), "ok\n");
    assert_eq!(stderr(&output), "");
    let id = new_run(&root, &[]);
    contains(&history(&root), &format!("{id} · exec sh · exit 0"));
    // An intent is ignored when the output fits, and identical runs always show it.
    let rows = "i=1; while [ $i -le 40 ]; do echo \"row $i\"; i=$((i + 1)); done";
    let forty: String = (1..=40).map(|i| format!("row {i}\n")).collect();
    let short = ["--lang", "sh", "--intent", "anything", "echo short"];
    for (args, expected) in [
        (&short[..], "short\n"),
        (&["--lang", "sh", rows], &forty),
        (&["--lang", "sh", rows], &forty),
    ] {
        let output = exec(&root, args);
        assert_eq!(stdout(&output), expected, "{args:?}");
        assert_eq!(stderr(&output), "", "{args:?}");
    }
}

#[test]
fn clipped_output_gets_the_short_footer_and_keeps_the_full_log() {
    let (_directory, root) = workspace();
    let output = exec(&root, &["--lang", "sh", "--max-bytes", "1024", NUMBERED]);
    assert!(output.status.success());
    assert!(output.stdout.len() <= 1024, "{}", output.stdout.len());
    let footer = stderr(&output);
    let id = run_id(&output);
    starts(&footer, &format!("[justless {id} · "));
    ends(&footer, " shown]\n");
    contains(&footer, " of ");
    let replay = cli(&root, &["log", &id, "--stream", "stdout"]);
    let full = String::from_utf8(replay.stdout).unwrap();
    assert_eq!(full.lines().count(), 3000);

    // Whole lines from both ends, and a line naming the rest, whose command replays
    // exactly what is missing.
    let text = stdout(&output);
    let (head, rest) = text.split_once("[justless] stdout lines ").unwrap();
    let (marker, tail) = rest.split_once('\n').unwrap();
    starts(head, "line 1 ok\n");
    ends(head, " ok\n");
    ends(tail, "line 3000 ok\n");
    let command = marker.split_once(" · ").unwrap().1;
    let words: Vec<&str> = command.split(' ').collect();
    assert_eq!(&words[..5], ["justless", "log", &id, "--stream", "stdout"]);
    let missing = cli(&root, &words[1..]);
    assert_eq!(format!("{head}{}{tail}", stdout(&missing)), full);
    assert!(text.len() > 900, "{}", text.len());
}

#[test]
fn file_paths_reach_argv_and_env_in_order() {
    let (_directory, root) = workspace();
    fs::write(root.join("data.txt"), "a\n").unwrap();
    fs::write(root.join("other.txt"), "b\n").unwrap();
    let code = "printf '%s\\n' \"$@\"; echo \"F=$JUSTLESS_FILE\"; echo \"NO_COLOR=$NO_COLOR\"";
    let mut args = words("--lang sh --file data.txt --file other.txt");
    args.extend([code, "--", "extra"]);
    let output = exec(&root, &args);
    assert!(output.status.success(), "{}", stderr(&output));
    let (data, other) = (root.join("data.txt"), root.join("other.txt"));
    let (data, other) = (data.display(), other.display());
    let expected = format!("{data}\n{other}\nextra\nF={data}\nNO_COLOR=1\n");
    assert_eq!(stdout(&output), expected);

    let output = justless(&root)
        .args(["exec", "--lang", "sh", "echo \"F=${JUSTLESS_FILE-unset}\""])
        .env("JUSTLESS_FILE", "stale")
        .env("NO_COLOR", "0")
        .output()
        .unwrap();
    assert_eq!(stdout(&output), "F=unset\n");
}

#[test]
fn script_file_takes_arguments_after_double_dash_and_runs_in_the_current_directory() {
    let (_directory, root) = workspace();
    fs::create_dir_all(root.join("tools/sub")).unwrap();
    fs::write(root.join("tools/tool.sh"), "printf '%s\\n' \"$@\"; pwd\n").unwrap();
    fs::write(root.join("tools/sub/data.txt"), "x\n").unwrap();
    let sub = root.join("tools/sub");
    let args = words("--script ../tool.sh --file data.txt -- --top 20");
    let output = exec(&sub, &args);
    assert!(output.status.success(), "{}", stderr(&output));
    let data = sub.join("data.txt");
    let expected = format!("{}\n--top\n20\n{}\n", data.display(), sub.display());
    assert_eq!(stdout(&output), expected);
    contains(&history(&root), "exec sh");
}

/// Bad arguments and code that cannot run exit 2 before anything runs or is archived.
/// An expected message that ends in a newline is the whole of stderr, one that starts
/// with `justless: ` is its start, and any other is part of it.
#[test]
fn usage_errors_exit_2_before_running() {
    let (_directory, root) = workspace();
    fs::write(root.join("x.py"), "print(1)\n").unwrap();
    let large = vec![b'#'; 1024 * 1024 + 1];
    type Case<'a> = (&'a [&'a str], Option<&'a [u8]>, &'a str);
    let cases: [Case; 12] = [
        (
            &["--lang", "sh", "--file", "nope.json", "touch ran"],
            None,
            "justless: --file nope.json: ",
        ),
        (&["--lang", "sh"], None, "as - to read it from stdin"),
        // Piped data is never executed as code without an explicit `-`.
        (&["--lang", "sh"], Some(b"touch ran\n"), ""),
        (
            &["--lang", "sh", "--script", "missing.sh"],
            None,
            "justless: --script missing.sh: ",
        ),
        (
            &["--lang", "python3", "x.py"],
            None,
            "justless: x.py is a file; run it with --script x.py\n",
        ),
        (
            &["--lang", "sh", "-"],
            Some(b""),
            "the script on stdin is empty",
        ),
        (
            &["--lang", "sh", "-"],
            Some(&large),
            "exceeds 1 MiB; hand data to it with --file",
        ),
        (
            &["#!/usr/bin/env Rscript\nprint(1)"],
            None,
            "justless: the #! line names Rscript; pass --lang\n",
        ),
        (&["echo hi"], None, "name the language with --lang"),
        (
            &["--lang", "sh", "--max-bytes", "100", "touch ran"],
            None,
            "at least 512",
        ),
        (
            &["--lang", "sh", "--timeout", "abc", "touch ran"],
            None,
            "--timeout expects a whole number of seconds",
        ),
        (
            &["--lang", "sh", "--intent", "what is the", "touch ran"],
            None,
            "common words",
        ),
    ];
    for (args, input, expected) in cases {
        eprintln!("case: {args:?}");
        let output = match input {
            Some(input) => exec_with_stdin(&root, args, input),
            None => exec(&root, args),
        };
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        let message = stderr(&output);
        if expected.ends_with('\n') {
            assert_eq!(message, expected, "{args:?}");
        } else if expected.starts_with("justless: ") {
            starts(&message, expected);
        } else {
            contains(&message, expected);
        }
        assert!(!message.contains("[justless run-"), "{message}");
        assert!(!root.join("ran").exists(), "{args:?}");
    }
    assert_eq!(run_directories(&root), 0);
}

#[test]
fn stdin_holds_the_code_after_dash_and_reaches_a_script_given_as_an_argument() {
    let (_directory, root) = workspace();
    let output = exec_with_stdin(&root, &["--lang", "sh", "-"], b"echo from-stdin\n");
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stdout(&output), "from-stdin\n");
    let output = exec_with_stdin(&root, &["--lang", "sh", "wc -l"], b"a\nb\n");
    assert_eq!(stdout(&output).trim(), "2");
    let output = exec_with_stdin(&root, &["--lang", "sh", "-"], b"cat; echo done\n");
    assert_eq!(stdout(&output), "done\n");
}

#[test]
fn language_comes_from_lang_then_shebang_then_extension() {
    let (_directory, root) = workspace();
    let output = exec(&root, &["#!/bin/sh\necho ok"]);
    assert_eq!(stdout(&output), "ok\n", "{}", stderr(&output));
    contains(&history(&root), "exec sh");
    let output = sh(&root, "#!/usr/bin/env python3\necho sh-won");
    assert_eq!(stdout(&output), "sh-won\n");
    if have("python3") {
        let code = "#!/usr/bin/env -S python3 -u\nimport sys\nprint(sys.version_info[0])";
        let output = exec(&root, &[code]);
        assert_eq!(stdout(&output), "3\n", "{}", stderr(&output));
        fs::create_dir(root.join("tools")).unwrap();
        fs::write(root.join("tools/x.py"), "print('from file')\n").unwrap();
        let before = runs(&root);
        let output = exec(&root, &["--script", "tools/x.py"]);
        assert_eq!(stdout(&output), "from file\n", "{}", stderr(&output));
        let id = new_run(&root, &before);
        contains(&history(&root), &format!("{id} · exec python3"));
    }
}

#[test]
fn python_runs_from_run_directory_without_cwd_shadowing() {
    if !have("python3") {
        return;
    }
    let (_directory, root) = workspace();
    fs::write(root.join("json.py"), "raise SystemExit('shadowed')\n").unwrap();
    let code = "import json; print(json.dumps([1]))";
    let output = exec(&root, &["--lang", "python3", code]);
    assert_eq!(stdout(&output), "[1]\n", "{}", stderr(&output));
    let id = new_run(&root, &[]);
    let script = root.join(".justless/runs").join(id).join("script.py");
    assert_eq!(fs::read(&script).unwrap(), code.as_bytes());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&script).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

#[test]
fn python_traceback_leads_to_the_saved_script_line() {
    if !have("python3") {
        return;
    }
    let (_directory, root) = workspace();
    let code = "import json\nprint(json.load(open('missing.json')))";
    let output = exec(&root, &["--lang", "python3", code]);
    assert_eq!(output.status.code(), Some(1));
    let id = run_id(&output);
    let context = stdout(&cli(&root, &["context", "--run", &id]));
    contains(&context, &format!(".justless/runs/{id}/script.py:2"));
    contains(&context, "2 | print(json.load(open('missing.json')))");
    assert!(!context.contains("Source changed"), "{context}");
}

#[test]
fn node_require_works_under_type_module_project() {
    if !have("node") {
        return;
    }
    let (_directory, root) = workspace();
    fs::write(root.join("package.json"), r#"{"type":"module"}"#).unwrap();
    let code = "const fs = require('fs'); console.log(typeof fs.readFileSync)";
    let output = exec(&root, &["--lang", "node", code]);
    assert_eq!(stdout(&output), "function\n", "{}", stderr(&output));
    let version = Command::new("node").arg("--version").output().unwrap();
    let version = String::from_utf8_lossy(&version.stdout);
    let mut parts = version
        .trim()
        .trim_start_matches('v')
        .split('.')
        .map(|part| part.parse::<u32>().unwrap_or(0));
    let (major, minor) = (parts.next().unwrap_or(0), parts.next().unwrap_or(0));
    if (major, minor) >= (22, 7) {
        let code = "import fs from 'fs'; console.log(typeof fs.readFileSync)";
        let output = exec(&root, &["--lang", "js", code]);
        assert_eq!(stdout(&output), "function\n", "{}", stderr(&output));
    }
}

#[test]
fn ruby_and_perl_receive_file_argument() {
    let (_directory, root) = workspace();
    fs::write(root.join("data.txt"), "x\n").unwrap();
    let expected = format!("{}\n", root.join("data.txt").display());
    for (lang, code) in [("ruby", "puts ARGV[0]"), ("perl", "print \"$ARGV[0]\\n\"")] {
        if !have(lang) {
            continue;
        }
        let output = exec(&root, &["--lang", lang, "--file", "data.txt", code]);
        assert_eq!(stdout(&output), expected, "{lang}: {}", stderr(&output));
    }
}

/// Deno, Bun and a `python`-only system, through stub interpreters that print argv.
#[cfg(unix)]
#[test]
fn interpreter_table_builds_each_command_line() {
    use std::os::unix::fs::PermissionsExt;
    let (_directory, root) = workspace();
    fs::write(root.join("data.txt"), "x\n").unwrap();
    let stubs = TempDir::new().unwrap();
    for name in ["deno", "bun", "python"] {
        let stub = stubs.path().join(name);
        fs::write(&stub, "#!/bin/sh\nprintf '%s\\n' \"$@\"\n").unwrap();
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let data = root.join("data.txt").display().to_string();
    let deno_line = "#!/usr/bin/env -S deno run --allow-read=./data\ncode";
    for (lang, code, prefix, extension) in [
        ("deno", "code", &["run", "--allow-all", "--quiet"][..], "ts"),
        ("bun", "code", &["run"], "ts"),
        ("python3", "code", &[], "py"),
        // A narrower grant on the `#!` line replaces the default `--allow-all`.
        ("deno", deno_line, &["run", "--allow-read=./data"], "ts"),
    ] {
        let output = justless(&root)
            .args([
                "exec", "--lang", lang, "--file", "data.txt", code, "--", "arg",
            ])
            .env("PATH", stubs.path())
            .output()
            .unwrap();
        assert!(output.status.success(), "{lang}: {}", stderr(&output));
        let text = stdout(&output);
        let argv: Vec<_> = text.lines().collect();
        // The saved script is named relative to the working directory.
        let id = argv[prefix.len()].rsplit('/').nth(1).unwrap();
        let script = format!(".justless/runs/{id}/script.{extension}");
        let mut expected: Vec<&str> = prefix.to_vec();
        expected.extend([script.as_str(), data.as_str(), "arg"]);
        assert_eq!(argv, expected, "{lang}");
        assert_eq!(fs::read(root.join(&script)).unwrap(), code.as_bytes());
    }
}

/// Options on the `#!` line reach the interpreter, so `-e` and `-u` keep their effect
/// on the exit status.
#[cfg(unix)]
#[test]
fn shebang_options_keep_the_exit_status() {
    use std::os::unix::fs::PermissionsExt;
    let (_directory, root) = workspace();
    fs::create_dir(root.join("tools")).unwrap();
    let check = root.join("tools/check.sh");
    fs::write(&check, "#!/bin/sh -e\nfalse\necho continued past failure\n").unwrap();
    fs::set_permissions(&check, fs::Permissions::from_mode(0o755)).unwrap();
    let direct = Command::new(&check).current_dir(&root).output().unwrap();
    let output = exec(&root, &["--script", "tools/check.sh"]);
    assert_eq!(output.status.code(), direct.status.code());
    let inline = exec(&root, &["#!/bin/sh -e\nfalse\necho continued"]);
    for (case, output) in [("--script", &output), ("inline", &inline)] {
        eprintln!("case: {case}");
        assert_eq!(output.status.code(), Some(1), "{}", stderr(output));
        assert_eq!(stdout(output), "");
    }
    if have("bash") {
        let code = "#!/usr/bin/env -S bash -eu\necho \"$UNSET_VAR_X\"\necho continued";
        let output = exec(&root, &[code]);
        assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
        assert_eq!(stdout(&output), "");
        contains(&stderr(&output), "UNSET_VAR_X: unbound variable");
    }
    // Variables set by `env` on the `#!` line reach the script.
    let output = exec(
        &root,
        &["#!/usr/bin/env GREETING=hi sh\necho \"$GREETING\""],
    );
    assert_eq!(stdout(&output), "hi\n", "{}", stderr(&output));
    // A `#!` line for another language than --lang contributes no options.
    let output = sh(&root, "#!/usr/bin/env -S python3 -u\necho sh-ran");
    assert_eq!(stdout(&output), "sh-ran\n", "{}", stderr(&output));
}

#[test]
fn missing_interpreter_is_a_clear_error() {
    let (_directory, root) = workspace();
    let empty = TempDir::new().unwrap();
    for (lang, message) in [
        ("ruby", "justless: ruby is not on PATH\n"),
        ("deno", "justless: deno is not on PATH\n"),
        (
            "python3",
            "justless: python3 is not on PATH (tried python3, python)\n",
        ),
    ] {
        let output = justless(&root)
            .args(["exec", "--lang", lang, "1"])
            .env("PATH", empty.path())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{lang}");
        assert_eq!(stderr(&output), message);
    }
    assert_eq!(run_directories(&root), 0);
}

#[test]
fn a_later_success_supersedes_failed_attempts_in_pack() {
    let (_directory, root) = workspace();
    fs::write(root.join("data.txt"), "x\n").unwrap();
    let run = |code| exec(&root, &["--lang", "sh", "--file", "data.txt", code]);
    let pack = || stdout(&cli(&root, &["pack", "why does it fail"]));
    let id = run_id(&run("echo boom; exit 1"));
    contains(&pack(), &id);
    run("echo ok");
    assert!(!pack().contains(&id), "{}", pack());
}

#[cfg(unix)]
#[test]
fn timeout_stops_the_group_keeps_partial_output_and_exits_124() {
    let (_directory, root) = workspace();
    let started = Instant::now();
    let code = "echo started; sleep 30 & echo $! > bg.pid; wait";
    let output = exec(&root, &["--lang", "sh", "--timeout", "1", code]);
    assert!(started.elapsed() < Duration::from_secs(6));
    assert_eq!(output.status.code(), Some(124));
    assert_eq!(stdout(&output), "started\n");
    let message = stderr(&output);
    contains(&message, " · exit 124]\n");
    ends(&message, "[justless] stopped at --timeout 1s\n");
    assert!(stopped(&root, "bg.pid"), "background sleep survived");
    let replay = cli(&root, &["log", &run_id(&output), "--stream", "stdout"]);
    assert_eq!(replay.stdout, b"started\n");
}

#[cfg(unix)]
#[test]
fn timeout_interrupt_shows_where_python_stopped() {
    if !have("python3") {
        return;
    }
    let (_directory, root) = workspace();
    let code = "import time\nprint('scanning')\nwhile True: time.sleep(0.1)";
    let output = exec(&root, &["--lang", "python3", "--timeout", "1", code]);
    assert_eq!(output.status.code(), Some(124));
    assert_eq!(stdout(&output), "scanning\n");
    let message = stderr(&output);
    contains(&message, "script.py\", line 3");
    contains(&message, "KeyboardInterrupt");
}

#[cfg(unix)]
#[test]
fn killing_justless_stops_the_script() {
    let (_directory, root) = workspace();
    let code = "echo $$ > sh.pid; sleep 30 & echo $! > bg.pid; wait";
    let mut child = justless(&root)
        .args(["exec", "--lang", "sh", "--timeout", "0", code])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !fs::read_to_string(root.join("bg.pid")).is_ok_and(|pid| pid.ends_with('\n')) {
        assert!(Instant::now() < deadline, "the script did not start");
        std::thread::sleep(Duration::from_millis(20));
    }
    child.kill().unwrap();
    child.wait().unwrap();
    for file in ["sh.pid", "bg.pid"] {
        assert!(stopped(&root, file), "{file} survived");
    }
    // Like a `run` whose Justless was killed, the run stays listed as unfinished,
    // and it does not disturb later commands.
    let left = runs(&root);
    assert_eq!(left.len(), 1);
    let record = record(&root, &left[0]);
    assert_eq!(record["unfinished"], true, "{record}");
    for args in [&["history"][..], &["stats"], &["resume"]] {
        let output = cli(&root, args);
        assert!(output.status.success(), "{args:?}: {}", stderr(&output));
    }
    contains(&history(&root), "exec sh · unfinished");
    let output = sh(&root, "echo after");
    assert_eq!(stdout(&output), "after\n", "{}", stderr(&output));
}

#[cfg(unix)]
#[test]
fn background_children_do_not_outlive_a_normal_exit() {
    let (_directory, root) = workspace();
    let started = Instant::now();
    let output = sh(&root, "sleep 30 & echo $! > bg.pid; echo done");
    assert!(output.status.success(), "{}", stderr(&output));
    // The sleep gets two seconds to finish, then is stopped, and the notice names the
    // run although every byte was shown.
    let elapsed = started.elapsed();
    let expected = Duration::from_millis(1900)..Duration::from_secs(10);
    assert!(expected.contains(&elapsed), "{elapsed:?}");
    assert_eq!(stdout(&output), "done\n");
    let id = new_run(&root, &[]);
    let notice =
        "stopped processes the script left running; output they had not written is missing";
    assert_eq!(stderr(&output), format!("[justless {id}] {notice}\n"));
    assert!(stopped(&root, "bg.pid"), "background sleep survived");
}

/// Output that a process substitution writes after the shell exits is archived whole.
#[cfg(unix)]
#[test]
fn readers_the_script_leaves_running_finish_writing() {
    if !have("bash") || !have("seq") {
        return;
    }
    let (_directory, root) = workspace();
    let bash = |code| exec(&root, &["--lang", "bash", code]);
    let output = bash("seq 1 100000 > >(sort -rn | head -3)");
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stdout(&output), "100000\n99999\n99998\n");
    assert_eq!(stderr(&output), "");

    // A reader that starts late still finishes within the two seconds.
    let late = "exec > >(sleep 0.2; while read -r l; do echo \"p $l\"; done); seq 1 2000";
    for (code, count, last) in [
        ("seq 1 100000 > >(sort -rn)", 100000, "1"),
        (late, 2000, "p 2000"),
    ] {
        eprintln!("case: {code}");
        let before = runs(&root);
        let output = bash(code);
        assert!(output.status.success(), "{}", stderr(&output));
        assert!(!stderr(&output).contains("stopped"), "{}", stderr(&output));
        let id = new_run(&root, &before);
        let replay = stdout(&cli(&root, &["log", &id, "--stream", "stdout"]));
        assert_eq!(replay.lines().count(), count, "{code}");
        assert_eq!(replay.lines().last(), Some(last), "{code}");
    }
}

/// A script that ignores SIGINT is killed when the grace period ends.
#[cfg(unix)]
#[test]
fn timeout_kills_a_script_that_ignores_the_interrupt() {
    let (_directory, root) = workspace();
    let started = Instant::now();
    let code = "trap '' INT; echo waiting; sleep 30 & echo $! > bg.pid; wait";
    let output = exec(&root, &["--lang", "sh", "--timeout", "1", code]);
    let elapsed = started.elapsed();
    assert_eq!(output.status.code(), Some(124), "{}", stderr(&output));
    let expected = Duration::from_millis(2900)..Duration::from_secs(15);
    assert!(expected.contains(&elapsed), "{elapsed:?}");
    assert_eq!(stdout(&output), "waiting\n");
    ends(&stderr(&output), "[justless] stopped at --timeout 1s\n");
    assert!(stopped(&root, "bg.pid"), "background sleep survived");
}

/// Signals a script sends its own group do not disable the time limit.
#[cfg(unix)]
#[test]
fn timeout_holds_when_the_script_signals_its_group() {
    let (_directory, root) = workspace();
    let started = Instant::now();
    let code = "trap '' USR1; kill -USR1 0; echo signalled; sleep 30; echo finished";
    let output = exec(&root, &["--lang", "sh", "--timeout", "1", code]);
    assert_eq!(output.status.code(), Some(124), "{}", stderr(&output));
    assert!(started.elapsed() < Duration::from_secs(15));
    assert_eq!(stdout(&output), "signalled\n");
}

/// An interpreter that moves to another process group is still stopped.
#[cfg(unix)]
#[test]
fn timeout_stops_an_interpreter_that_leaves_its_group() {
    if !have("python3") {
        return;
    }
    let (_directory, root) = workspace();
    let started = Instant::now();
    let code = "import os, signal, time\nsignal.signal(signal.SIGINT, signal.SIG_IGN)\nos.setpgid(0, os.getpgid(os.getppid()))\nprint('left', flush=True)\ntime.sleep(30)\nprint('finished')";
    let output = exec(&root, &["--lang", "python3", "--timeout", "1", code]);
    let elapsed = started.elapsed();
    assert_eq!(output.status.code(), Some(124), "{}", stderr(&output));
    assert!(elapsed < Duration::from_secs(15), "{elapsed:?}");
    assert_eq!(stdout(&output), "left\n");
}

/// Shells and Ruby print the saved script's path as given, relative to the directory
/// the script runs in.
#[test]
fn saved_script_path_is_relative_to_the_working_directory() {
    let (_directory, root) = workspace();
    fs::create_dir(root.join("src")).unwrap();
    let output = sh(&root.join("src"), "echo \"$0\"");
    let id = new_run(&root, &[]);
    let expected = format!("../.justless/runs/{id}/script.sh\n");
    assert_eq!(stdout(&output), expected, "{}", stderr(&output));
    if have("ruby") {
        let output = exec(&root.join("src"), &["--lang", "ruby", "raise 'boom'"]);
        let id = run_id(&output);
        starts(
            &stderr(&output),
            &format!("../.justless/runs/{id}/script.rb:1:"),
        );
        let context = stdout(&cli(&root, &["context", "--run", &id]));
        contains(&context, &format!(".justless/runs/{id}/script.rb:1"));
    }
}

/// Each name before `:N` is resolved once per stream, so a repeated file location keeps
/// every diagnostic and timestamps never become one.
#[test]
fn repeated_locations_resolve_once_and_timestamps_stay_data() {
    let (_directory, root) = workspace();
    fs::write(root.join("price.py"), "def price():\n    return 1\n").unwrap();
    let script = "i=0; while [ $i -lt 2000 ]; do echo \"2025-03-10T00:$((i % 60)):00 INFO row $i\"; if [ $((i % 700)) -eq 0 ]; then echo \"price.py:2: bad row $i\"; fi; i=$((i + 1)); done; exit 1";
    let output = sh(&root, script);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let id = run_id(&output);
    let context = stdout(&cli(&root, &["context", "--run", &id, "--budget", "12000"]));
    for line in [2, 703, 1404] {
        contains(&context, &format!("price.py:2 · log stdout:{line}"));
    }
    starts(&context, &format!("Run {id} · 3 source locations\n"));
}

#[cfg(unix)]
#[test]
fn signal_death_maps_to_128_plus_n() {
    let (_directory, root) = workspace();
    let output = sh(&root, "kill -TERM $$");
    assert_eq!(output.status.code(), Some(143));
    ends(&stderr(&output), " · exit 143]\n");
}

/// 3000 lines of filler with matching lines at 1500 and 2900.
const TIMEOUTS: &str = "i=1; while [ $i -le 3000 ]; do if [ $i -eq 1500 ] || [ $i -eq 2900 ]; then echo \"payments timeout at $i\"; else echo \"line $i ok\"; fi; i=$((i + 1)); done";

fn markers(text: &str) -> Vec<usize> {
    text.lines()
        .filter_map(|line| line.strip_prefix("stdout:"))
        .map(|rest| rest.split(':').next().unwrap().parse().unwrap())
        .collect()
}

/// `exec --lang sh FLAGS --intent INTENT SCRIPT`.
fn focus(root: &Path, flags: &str, intent: &str, script: &str) -> Output {
    let mut args = vec!["--lang", "sh"];
    args.extend(words(flags));
    args.extend(["--intent", intent, script]);
    exec(root, &args)
}

#[test]
fn intent_ranks_long_stdout_within_budget() {
    let (_directory, root) = workspace();
    let output = focus(&root, "--max-bytes 1024", "payments timeouts", TIMEOUTS);
    assert!(output.status.success());
    let text = stdout(&output);
    assert!(text.len() <= 1024, "{}", text.len());
    starts(
        &text,
        "[focus] \"payments timeouts\": 2 of 3000 lines match every term, 0 match some\n",
    );
    for expected in [
        "stdout:1500: payments timeout at 1500\n",
        "stdout:2900: payments timeout at 2900\n",
        "stdout:1: line 1 ok\n",
        "stdout:3000: line 3000 ok\n",
    ] {
        contains(&text, expected);
    }
    let lines = markers(&text);
    assert!(lines.windows(2).all(|pair| pair[0] < pair[1]), "{text}");
    ends(&text, "[focus] every match is shown\n");
    contains(&stderr(&output), " shown]");
    // The marker expands to the original line.
    let id = run_id(&output);
    let range = format!("log {id} --stream stdout --from 1500 --to 1500");
    let line = cli(&root, &words(&range));
    assert_eq!(line.stdout, b"payments timeout at 1500\n");

    let again = focus(&root, "--max-bytes 1024", "payments timeouts", TIMEOUTS);
    assert_eq!(again.stdout, output.stdout);
    let plain = exec(&root, &["--lang", "sh", "--max-bytes", "1024", TIMEOUTS]);
    assert!(!stdout(&plain).contains("[focus]"));
}

#[test]
fn intent_names_lines_left_out_for_log() {
    let (_directory, root) = workspace();
    let script = "i=1; while [ $i -le 400 ]; do echo \"$i: payments timeout request_id=$i\"; echo \"$i: orders timeout\"; i=$((i + 1)); done";
    let output = focus(&root, "", "payments timeouts", script);
    let text = stdout(&output);
    assert!(text.len() <= 4096, "{}", text.len());
    starts(
        &text,
        "[focus] \"payments timeouts\": 400 of 800 lines match every term, 400 match some\n",
    );
    let shown = markers(&text);
    // Lines that contain every term rank above those that contain one.
    for line in text.lines().filter(|line| line.starts_with("stdout:")) {
        let number: usize = markers(line)[0];
        assert!(number == 800 || line.contains("payments"), "{line}");
    }
    // The trailer lists matching lines that were left out and how to read the first.
    let id = run_id(&output);
    let trailer = text.lines().last().unwrap();
    let (counts, command) = trailer
        .split_once(" · ")
        .unwrap_or_else(|| panic!("{trailer}"));
    contains(counts, " more match every term (");
    let words: Vec<&str> = command.split(' ').collect();
    assert_eq!(&words[..5], ["justless", "log", &id, "--stream", "stdout"]);
    let from: usize = words[6].parse().unwrap();
    assert!(!shown.contains(&from), "{from} is already shown: {text}");
    let replay = cli(&root, &words[1..]);
    contains(stdout(&replay).lines().next().unwrap(), "payments timeout");
}

#[test]
fn intent_fits_one_line_at_minimum_budget() {
    let (_directory, root) = workspace();
    let script = "x=$(printf '%5000s' '' | tr ' ' x); i=1; while [ $i -le 20 ]; do echo \"$x payments timeout $x\"; i=$((i + 1)); done";
    let extra: String = (0..20).map(|n| format!("extra{n} ")).collect();
    let output = focus(
        &root,
        "--max-bytes 512",
        &format!("payments timeout {extra}"),
        script,
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(text.len() <= 512, "{}", text.len());
    let shown: Vec<_> = text
        .lines()
        .filter(|line| line.starts_with("stdout:"))
        .collect();
    assert!(!shown.is_empty(), "{text}");
    assert!(shown.iter().all(|line| line.contains('…')), "{text}");
    contains(shown[0], "payments");
}

#[test]
fn intent_respects_utf8_and_long_lines() {
    let (_directory, root) = workspace();
    let script = "pad=$(printf '%2500s' '' | sed 's/ /é/g'); i=1; while [ $i -le 30 ]; do echo \"$pad café ✓ payments timeout $i $pad\"; echo \"filler $i\"; i=$((i + 1)); done";
    let output = focus(
        &root,
        "--max-bytes 1024",
        "\"café ✓ payments\" timeout",
        script,
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let text = String::from_utf8(output.stdout).expect("UTF-8 preview");
    assert!(text.len() <= 1024, "{}", text.len());
    contains(&text, "café ✓ payments timeout");
    for line in text.lines().filter(|line| line.starts_with("stdout:")) {
        let excerpt = line.split_once(": ").unwrap().1;
        assert!(excerpt.len() <= 240, "{}", excerpt.len());
    }
}

/// A match past the part of a line that was ranked is never denied, and the preview
/// names the search that reads whole lines.
#[test]
fn intent_points_to_search_when_a_line_is_too_long_to_rank() {
    if !have("yes") || !have("head") {
        return;
    }
    let (_directory, root) = workspace();
    let code = "yes ok | head -c 4300000 | tr '\\n' ' '; echo quota_exceeded";
    let output = focus(&root, "", "quota_exceeded", code);
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    starts(
        &text,
        "[focus] no line matches \"quota_exceeded\" in its first 4 MiB;",
    );
    let id = run_id(&output);
    ends(
        &text,
        &format!("[focus] justless search {id} TEXT reads whole lines\n"),
    );
    let search = stdout(&cli(&root, &["search", &id, "quota_exceeded"]));
    starts(&search, "stdout:1: ");
}

/// One long line, such as `print(json.dumps(rows))`, fills the preview with the parts
/// that hold every term.
#[test]
fn intent_shows_several_parts_of_one_long_line() {
    let (_directory, root) = workspace();
    let script = "i=1; while [ $i -le 300 ]; do if [ $((i % 10)) -eq 3 ]; then s=PNUTUSDT; else s=BTCUSDT; fi; if [ $((i % 2)) -eq 1 ]; then d=SELL; else d=BUY; fi; printf '{\"id\": %d, \"symbol\": \"%s\", \"side\": \"%s\"}, ' $i $s $d; i=$((i + 1)); done; echo";
    let output = focus(&root, "", "PNUTUSDT SELL", script);
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    let parts: Vec<&str> = text
        .lines()
        .filter(|line| line.starts_with("stdout:1: "))
        .collect();
    assert!(parts.len() >= 10, "{text}");
    for part in &parts {
        contains(part, "\"symbol\": \"PNUTUSDT\", \"side\": \"SELL\"");
    }
    assert!(text.len() > 3000, "{}", text.len());
    contains(text.lines().last().unwrap(), "print one record per line");
}

#[test]
fn intent_without_a_match_falls_back_to_marked_head_and_tail() {
    let (_directory, root) = workspace();
    let text = stdout(&focus(&root, "--max-bytes 1024", "zebra", NUMBERED));
    assert!(text.len() <= 1024, "{}", text.len());
    starts(
        &text,
        "[focus] no line matches \"zebra\"; first and last of 3000 lines:\n",
    );
    contains(&text, "stdout:1: line 1 ok\n");
    ends(&text, "stdout:3000: line 3000 ok\n");
}

#[test]
fn intent_folds_word_endings_and_matches_quoted_phrases() {
    let (_directory, root) = workspace();
    let script = "i=1; while [ $i -le 300 ]; do echo \"filler line $i\"; i=$((i + 1)); done; echo 'parsed config'; echo 'parsing config'; echo 'parse config'; echo 'connection reset by peer'; echo 'Connection Reset'; echo 'connection was reset'; echo end";
    let text = stdout(&focus(&root, "--max-bytes 1024", "parse", script));
    starts(&text, "[focus] \"parse\": 3 of 307 lines match\n");
    for line in [301, 302, 303] {
        contains(&text, &format!("stdout:{line}: "));
    }
    let text = stdout(&focus(
        &root,
        "--max-bytes 1024",
        "\"connection reset\"",
        script,
    ));
    starts(
        &text,
        "[focus] \"connection reset\": 2 of 307 lines match\n",
    );
    contains(&text, "stdout:304: connection reset by peer\n");
    contains(&text, "stdout:305: Connection Reset\n");
    assert!(!text.contains("stdout:306:"), "{text}");
}

#[test]
fn hooks_leave_exec_unwrapped() {
    let (_directory, root) = workspace();
    fs::create_dir(root.join("src")).unwrap();
    let hook = |handler: &str, input: Value| -> Value {
        let mut child = Command::new(env!("CARGO_BIN_EXE_justless"))
            .args([handler, "before-command"])
            .current_dir(&root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(input.to_string().as_bytes()).unwrap();
        drop(stdin);
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let bash = |command: &str| json!({"hook_event_name":"PreToolUse","tool_name":"Bash","cwd":root,"session_id":"s1","tool_input":{"command":command}});
    let agy = |command: &str| json!({"workspacePaths":[root],"toolCall":{"name":"run_command","args":{"CommandLine":command,"Cwd":root}}});
    let rewrite = |output: &Value| {
        let command = &output["hookSpecificOutput"]["updatedInput"]["command"];
        command.as_str().unwrap_or_default().to_owned()
    };
    let unchanged = |handler: &str, command: &str| hook(handler, bash(command)) == json!({});
    let overwrites = |command: &str| hook("hook-agy", agy(command)).get("overwrite").is_some();

    // Positive controls: the same inputs do rewrite a supported command.
    for handler in ["hook-claude", "hook-codex"] {
        let output = hook(handler, bash("git status"));
        ends(&rewrite(&output), "-- git status");
    }
    assert!(overwrites("git status"));

    for command in [
        "justless exec --lang python3 - <<'PY'\nprint(1)\nPY",
        "justless exec --lang sh --file a.log 'grep -c ERROR \"$1\"'",
        "cd src && justless exec --lang sh 'ls'",
    ] {
        for handler in ["hook-claude", "hook-codex"] {
            assert!(unchanged(handler, command), "{handler}: {command}");
        }
        assert!(!overwrites(command), "{command}");
    }
    let mixed = "cargo test && justless exec --lang sh 'echo hi'";
    let claude = hook("hook-claude", bash(mixed));
    let rewritten = rewrite(&claude);
    starts(&rewritten, "justless run --hook ");
    ends(&rewritten, &format!("-- {mixed}"));
    let decision = claude["hookSpecificOutput"].get("permissionDecision");
    assert!(decision.is_none(), "{claude}");
    assert!(unchanged("hook-codex", mixed));
    let agy_mixed = hook("hook-agy", agy(mixed));
    assert_eq!(agy_mixed["decision"], "ask", "{agy_mixed}");
    let agy_cmd = agy_mixed["overwrite"]["CommandLine"].as_str().unwrap();
    starts(agy_cmd, "justless run --hook ");
    ends(agy_cmd, &format!("-- {mixed}"));
}

/// Script output goes through the same pipes as `run`, so `max_run_bytes` caps what
/// each stream stores while the script still runs to completion.
#[test]
fn exec_output_is_capped_by_max_run_bytes() {
    let (_directory, root) = workspace();
    fs::write(root.join(".justless.toml"), "max_run_bytes = 1000\n").unwrap();
    let line = "abcdefghijklmnopqrstuvwxyz0123456789abcdefghij";
    let code = format!(
        "i=0; while [ $i -lt 100 ]; do echo '{line}'; i=$((i + 1)); done; echo done >&2; exit 4"
    );
    let output = sh(&root, &code);
    assert_eq!(output.status.code(), Some(4), "{}", stderr(&output));
    let id = run_id(&output);
    let directory = root.join(".justless/runs").join(&id);
    assert_eq!(fs::metadata(directory.join("stdout")).unwrap().len(), 1000);
    assert_eq!(fs::read(directory.join("stderr")).unwrap(), b"done\n");
    let message = stderr(&output);
    contains(&message, "[stdout archive truncated at 1000 B of 4.6 KB]");
}

/// UTF-8 BOM RFC 4180 CSV compacts cleanly via `csvview` (both bounded Tier 2 and
/// `lossless_only = true` Tier 1) while archiving and replaying the exact BOM bytes.
#[test]
fn exec_compacts_utf8_bom_csv_and_replays_exact_bytes() {
    let (_directory, root) = workspace();
    let script = r#"
printf '\357\273\277"id","service","env","region","status","amount_usd","note"\n'
i=1
while [ $i -le 1000 ]; do
  case $((i % 4)) in
    0) region=us-east-1 ;;
    1) region=eu-west-1 ;;
    2) region=us-west-2 ;;
    *) region=ap-south-1 ;;
  esac
  if [ $((i % 25)) -eq 0 ]; then status=timeout; else status=ok; fi
  printf '"%d","checkout","prod","%s","%s","%d.50","trace,span_%06d"\n' \
    "$i" "$region" "$status" "$((10 + (i % 400)))" "$i"
  i=$((i + 1))
done
"#;
    let output = sh(&root, script);
    assert!(output.status.success(), "{}", stderr(&output));
    let shown = stdout(&output);
    starts(
        &shown,
        "[CSV 1000 rows × 7 cols · exact data in full log]\n",
    );
    contains(&shown, "service=checkout");
    contains(&shown, "env=prod");
    contains(&shown, "status?=ok");
    contains(&shown, "[stdout:10-997]");
    assert!(shown.len() <= 4096, "len={}", shown.len());

    let id = run_id(&output);
    let replay = cli(&root, &["log", &id, "--stream", "stdout"]);
    assert!(replay.status.success(), "{}", stderr(&replay));
    assert!(
        replay
            .stdout
            .starts_with(b"\xef\xbb\xbf\"id\",\"service\","),
        "exact UTF-8 BOM prefix must be preserved in archive"
    );
    assert!(
        shown.len() * 15 < replay.stdout.len(),
        "expected >93% CSV compaction: shown={} raw={}",
        shown.len(),
        replay.stdout.len()
    );

    // Under `lossless_only = true`, a smaller UTF-8 BOM CSV emits Tier 1 bijective output without dropping rows.
    fs::write(root.join(".justless.toml"), "lossless_only = true\n").unwrap();
    let small_script = r#"
printf '\357\273\277"id","service","env","status","amount_usd"\n'
i=1
while [ $i -le 80 ]; do
  if [ $((i % 20)) -eq 0 ]; then status=err; else status=ok; fi
  printf '"%d","checkout","prod","%s","%d.25"\n' "$i" "$status" "$((10 + i))"
  i=$((i + 1))
done
"#;
    let lossless = exec(&root, &["--lang", "sh", "--max-bytes", "512", small_script]);
    assert!(lossless.status.success(), "{}", stderr(&lossless));
    let lossless_out = stdout(&lossless);
    starts(&lossless_out, "[CSV 80 rows × 5 cols");
    assert!(!lossless_out.contains("rows omitted"), "{lossless_out}");
    contains(&lossless_out, "service=checkout");
    contains(&lossless_out, "79\t.\t89.25");
    contains(&lossless_out, "80\terr\t90.25");
}

/// Mixed Zap/Pino/K8s JSON log bursts emitted by `justless exec` route to `logview`,
/// fold repetitive info lines, pin errors/warnings verbatim, and replay exact lines.
#[test]
fn exec_compacts_json_log_burst_and_pins_errors_with_exact_replay() {
    let (_directory, root) = workspace();
    let script = r#"
i=1
while [ $i -le 120 ]; do
  printf '{"level":"info","ts":17120016%02d.500000,"service":"billing","msg":"processed invoice inv-%04d in %dms"}\n' "$((i % 60))" "$i" "$((5 + i % 20))"
  i=$((i + 1))
done
printf '{"level":"error","ts":1712001690.500000,"service":"billing","caller":"billing/charge.go:91","msg":"stripe charge declined","error":"card_declined","req_id":"req-9001"}\n'
i=1
while [ $i -le 80 ]; do
  printf '{"time":%d,"level":30,"service":"gateway","msg":"proxy ok 10.0.0.%d GET /orders/%d 200 %dms"}\n' "$((1712001700000 + i * 1000))" "$((i % 20 + 1))" "$((1000 + i))" "$((i + 2))"
  i=$((i + 1))
done
printf '{"time":1712001790000,"level":40,"service":"gateway","msg":"slow upstream","route":"/checkout","latency_ms":2450}\n'
"#;
    let output = sh(&root, script);
    assert!(output.status.success(), "{}", stderr(&output));
    let shown = stdout(&output);
    contains(&shown, "×120 [billing] INFO processed invoice");
    contains(&shown, "×80 [gateway] INFO proxy ok");
    contains(&shown, "ERROR stripe charge declined");
    contains(&shown, "req_id=req-9001");
    contains(&shown, "[stdout:121]");
    contains(&shown, "WARN slow upstream");
    contains(&shown, "route=/checkout");
    contains(&shown, "[stdout:202]");

    let id = run_id(&output);
    let raw = cli(&root, &["log", &id, "--stream", "stdout"]);
    assert!(raw.status.success(), "{}", stderr(&raw));
    assert!(
        shown.len() * 8 < raw.stdout.len(),
        "expected >87% JSON log compaction: shown={} raw={}",
        shown.len(),
        raw.stdout.len()
    );
    let pinned_err = stdout(&cli(
        &root,
        &[
            "log", &id, "--stream", "stdout", "--from", "121", "--to", "121",
        ],
    ));
    assert_eq!(
        pinned_err,
        "{\"level\":\"error\",\"ts\":1712001690.500000,\"service\":\"billing\",\"caller\":\"billing/charge.go:91\",\"msg\":\"stripe charge declined\",\"error\":\"card_declined\",\"req_id\":\"req-9001\"}\n"
    );
}

/// Ad-hoc scripts emitting dependency trees (`cargo tree`, `go mod graph`, `dotnet list package`)
/// auto-compact through `deptree` with exact `[stdout:A-B]` pointers and exact `justless log` replay.
#[test]
fn exec_compacts_deptree_outputs_with_exact_replay_and_secret_redaction() {
    let (_directory, root) = workspace();
    let secret = format!("ghp_{}", "aB3dE6gH9jK2mN5pQ8rS1tU4vW7xY0zC3eF6");
    let script = format!(
        r#"
echo "acme-app v0.1.0 (/workspace)"
i=1
while [ $i -le 35 ]; do
  printf '├── svc_%02d v1.0.%d\n' "$i" "$i"
  echo "│   ├── serde v1.0.219"
  echo "│   │   └── serde_derive v1.0.219 (proc-macro)"
  echo "│   ├── tokio v1.42.0"
  echo "│   │   ├── bytes v1.9.0"
  echo "│   │   ├── mio v1.0.3"
  echo "│   │   └── pin-project-lite v0.2.15"
  echo "│   ├── reqwest v0.12.9"
  echo "│   │   ├── hyper v1.5.1"
  echo "│   │   └── rustls v0.23.19"
  echo "│   └── syn v2.0.98 (*)"
  i=$((i + 1))
done
echo "warning: auth token {secret} expired"
echo "└── anyhow v1.0.95"
"#
    );
    let output = sh(&root, &script);
    assert!(output.status.success(), "{}", stderr(&output));
    let shown = stdout(&output);
    assert!(shown.len() <= 4096, "len={}", shown.len());
    contains(&shown, "cargo tree");
    contains(&shown, "[stdout:");
    assert!(!shown.contains(&secret), "secret leaked:\n{shown}");
    contains(&shown, "[redacted:");

    let id = run_id(&output);
    let replay = cli(&root, &["log", &id, "--stream", "stdout"]);
    assert!(replay.status.success(), "{}", stderr(&replay));
    assert!(
        shown.len() * 4 < replay.stdout.len(),
        "expected >75% deptree compaction: shown={} raw={}",
        shown.len(),
        replay.stdout.len()
    );
    let unredacted = cli(&root, &["log", &id, "--stream", "stdout", "--unredacted"]);
    assert!(unredacted.status.success(), "{}", stderr(&unredacted));
    contains(&stdout(&unredacted), &secret);
    assert_eq!(stdout(&unredacted).lines().count(), 1 + 35 * 11 + 2);
}

/// Ad-hoc scripts emitting `logfmt` and CLF HTTP access logs auto-compact via `logview`,
/// fold routine chatter, pin errors/5xx verbatim, redact secrets first, and replay exact lines.
#[test]
fn exec_compacts_logfmt_and_clf_access_logs_with_exact_replay() {
    let (_directory, root) = workspace();
    let secret = format!("ghp_{}", "zY9xW8vU7tS6rQ5pO4nM3lK2jI1hG0fE9dC8");

    // 1. Logfmt stream
    let logfmt_script = format!(
        r#"
i=1
while [ $i -le 140 ]; do
  printf 'time=2026-12-27T10:00:%02dZ level="info" component=billing msg="synced ledger" batch=%d dur=%dms\n' "$((i % 60))" "$i" "$((4 + i % 10))"
  i=$((i + 1))
done
printf 'time=2026-12-27T10:04:00Z level="error" component=billing msg="ledger lock timeout" token=%s shard=7\n' '{secret}'
"#
    );
    let out = sh(&root, &logfmt_script);
    assert!(out.status.success(), "{}", stderr(&out));
    let shown = stdout(&out);
    assert!(shown.len() <= 4096);
    contains(&shown, "ledger lock timeout");
    contains(&shown, "[stdout:141]");
    assert!(!shown.contains(&secret), "secret leaked:\n{shown}");
    contains(&shown, "[redacted:");
    let id = run_id(&out);
    let raw = cli(&root, &["log", &id, "--stream", "stdout", "--unredacted"]);
    assert!(shown.len() * 8 < raw.stdout.len());
    let line141 = stdout(&cli(
        &root,
        &[
            "log",
            &id,
            "--stream",
            "stdout",
            "--from",
            "141",
            "--to",
            "141",
            "--unredacted",
        ],
    ));
    contains(&line141, &secret);

    // 2. CLF / Combined HTTP access log stream
    let clf_script = r#"
i=1
while [ $i -le 180 ]; do
  printf '10.0.0.%d - - [27/Dec/2026:10:00:%02d +0000] "GET /api/v1/orders/%d HTTP/1.1" 200 %d "-" "curl/8.7.1"\n' "$((i % 30 + 1))" "$((i % 60))" "$((1000 + i))" "$((400 + i))"
  i=$((i + 1))
done
echo '10.0.0.9 - - [27/Dec/2026:10:03:05 +0000] "POST /api/v1/checkout HTTP/1.1" 503 190 "-" "curl/8.7.1"'
"#;
    let out = sh(&root, clf_script);
    assert!(out.status.success(), "{}", stderr(&out));
    let shown = stdout(&out);
    assert!(shown.len() <= 4096);
    contains(&shown, "503");
    contains(&shown, "[stdout:181]");
    let id = run_id(&out);
    let raw = cli(&root, &["log", &id, "--stream", "stdout"]);
    assert!(shown.len() * 8 < raw.stdout.len());
    let line181 = stdout(&cli(
        &root,
        &[
            "log", &id, "--stream", "stdout", "--from", "181", "--to", "181",
        ],
    ));
    contains(&line181, "\"POST /api/v1/checkout HTTP/1.1\" 503");
}

/// Ad-hoc scripts emitting unified diffs and Wave 15-17 stacktraces (.NET/PHP/Elixir)
/// compact cleanly, keep failure-first diagnostics on stderr-only failures, and archive exact bytes.
#[test]
fn exec_compacts_unified_diffs_modern_stacktraces_and_stderr_failures() {
    let (_directory, root) = workspace();

    // 1. Unified diff on stdout
    let diff_script = r#"
f=0
while [ $f -lt 8 ]; do
  printf 'diff --git a/src/file_%d.rs b/src/file_%d.rs\nindex 1111111..2222222 100644\n--- a/src/file_%d.rs\n+++ b/src/file_%d.rs\n@@ -1,20 +1,20 @@\n' "$f" "$f" "$f" "$f"
  l=0
  while [ $l -lt 18 ]; do
    printf ' fn unchanged_%d_%d() { /* context padding text */ }\n' "$f" "$l"
    l=$((l + 1))
  done
  printf -- '-let old_%d = 1;\n+let new_%d = 2;\n' "$f" "$f"
  f=$((f + 1))
done
"#;
    let out = sh(&root, diff_script);
    assert!(out.status.success(), "{}", stderr(&out));
    let shown = stdout(&out);
    assert!(shown.len() <= 4096);
    contains(&shown, "src/file_0.rs");
    let id = run_id(&out);
    let raw = cli(&root, &["log", &id, "--stream", "stdout"]);
    assert!(shown.len() < raw.stdout.len());

    // 2. Stderr-only failing script with deep .NET stacktrace (exit 9 preserved,
    //    external frames collapsed, workspace frames kept, exact stderr replay).
    let dotnet_err_script = format!(
        r#"
cat >&2 <<'EOF'
Unhandled exception. System.InvalidOperationException: Ledger batch locked
   at Acme.Billing.Ledger.Commit(String id) in {}/src/Ledger.cs:line 88
EOF
i=1
while [ $i -le 55 ]; do
  printf '   at Microsoft.AspNetCore.Mvc.Executor.Execute(Object o) in /_/src/Mvc/Executor.cs:line %d\n' "$((100 + i))" >&2
  i=$((i + 1))
done
printf '   at Acme.Billing.Program.Main(String[] args) in %s/src/Program.cs:line 14\n' '{}' >&2
exit 9
"#,
        root.display(),
        root.display()
    );
    let out = sh(&root, &dotnet_err_script);
    assert_eq!(out.status.code(), Some(9), "{}", stderr(&out));
    assert_eq!(stdout(&out), "");
    let err_shown = stderr(&out);
    contains(
        &err_shown,
        "System.InvalidOperationException: Ledger batch locked",
    );
    contains(&err_shown, "Ledger.cs:line 88");
    contains(&err_shown, "Program.cs:line 14");
    contains(&err_shown, "runtime/dependency frames");
    let id = run_id(&out);
    let replay_err = cli(&root, &["log", &id, "--stream", "stderr"]);
    assert_eq!(stderr(&replay_err).lines().count(), 58);
    assert!(err_shown.len() * 3 < replay_err.stderr.len());
}

/// Edge cases: multi-stream stdout+stderr budgets, empty output, and binary/non-UTF-8 output
/// preserve exact archived bytes and exit status without panicking.
#[test]
fn exec_handles_multistream_budgets_empty_output_and_binary_bytes_safely() {
    let (_directory, root) = workspace();

    // 1. Empty output
    let before = runs(&root);
    let empty = sh(&root, ":");
    assert!(empty.status.success());
    assert_eq!(empty.stdout, b"");
    assert_eq!(empty.stderr, b"");
    let empty_id = new_run(&root, &before);
    assert_eq!(
        cli(&root, &["log", &empty_id, "--stream", "both"]).stdout,
        b""
    );

    // 2. Multi-stream stdout + stderr budgets (each stream bounded by --max-bytes 1024)
    let multi_script = r#"
i=1
while [ $i -le 400 ]; do
  printf 'stdout row %04d payload_padding_0123456789\n' "$i"
  printf 'stderr row %04d warning_padding_0123456789\n' "$i" >&2
  i=$((i + 1))
done
exit 5
"#;
    let multi = exec(
        &root,
        &["--lang", "sh", "--max-bytes", "1024", multi_script],
    );
    assert_eq!(multi.status.code(), Some(5));
    assert!(multi.stdout.len() <= 1024, "stdout={}", multi.stdout.len());
    // Stderr holds preview (<= 1024) plus one short footer line.
    assert!(multi.stderr.len() <= 1200, "stderr={}", multi.stderr.len());
    let id = run_id(&multi);
    let replay_out = cli(&root, &["log", &id, "--stream", "stdout"]);
    let replay_err = cli(&root, &["log", &id, "--stream", "stderr"]);
    assert_eq!(stdout(&replay_out).lines().count(), 400);
    assert_eq!(stderr(&replay_err).lines().count(), 400);

    // 3. Binary / NUL / invalid UTF-8 stdout (> 4 KB) does not panic and archives exact bytes.
    if have("python3") {
        let bin_script = "import sys; sys.stdout.buffer.write(b'\\x00\\xff\\xfeHDR\\n' + b'A\\x00\\xffB\\n' * 1200)";
        let bin = exec(
            &root,
            &["--lang", "python3", "--max-bytes", "1024", bin_script],
        );
        assert!(bin.status.success(), "{}", stderr(&bin));
        assert!(bin.stdout.len() <= 1024, "bin stdout={}", bin.stdout.len());
        let id = run_id(&bin);
        let replay = cli(&root, &["log", &id, "--stream", "stdout"]);
        assert!(replay.status.success());
        let mut expected = b"\x00\xff\xfeHDR\n".to_vec();
        for _ in 0..1200 {
            expected.extend_from_slice(b"A\x00\xffB\n");
        }
        assert_eq!(replay.stdout, expected);
    }
}

#[cfg(unix)]
fn install_stub(dir: &Path, name: &str, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(name);
    fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(unix)]
fn path_with_stubs(stubs: &Path) -> std::ffi::OsString {
    let mut paths = vec![stubs.to_path_buf()];
    if let Some(existing) = std::env::var_os("PATH") {
        paths.extend(std::env::split_paths(&existing));
    }
    std::env::join_paths(paths).unwrap()
}

#[cfg(unix)]
fn run_with_stubs(cwd: &Path, stubs: &Path, args: &[&str]) -> Output {
    justless(cwd)
        .env("PATH", path_with_stubs(stubs))
        .args(args)
        .output()
        .unwrap()
}

#[cfg(unix)]
#[test]
fn wave31_8_helm_history_and_status_compact_with_exact_replay_and_fail_closed() {
    use std::fmt::Write as _;

    let (_dir, root) = workspace();
    let stubs = TempDir::new().unwrap();

    let mut hist_raw = String::from(
        "REVISION\tUPDATED                 \tSTATUS    \tCHART        \tAPP VERSION\tDESCRIPTION\n",
    );
    for r in 1..=20 {
        let _ = writeln!(
            hist_raw,
            "{r}\tMon Dec 01 10:00:{:02} 2026\tsuperseded\tweb-1.0.{r}\t1.0.{r}\tUpgrade complete",
            r % 60
        );
    }
    hist_raw.push_str(
        "21\tMon Dec 02 11:00:00 2026\tfailed\tweb-1.0.21\t1.0.21\tUpgrade failed: timed out waiting for condition\n",
    );
    hist_raw
        .push_str("22\tMon Dec 02 11:05:00 2026\tdeployed\tweb-1.0.22\t1.0.22\tRollback to 20\n");

    let mut status_raw = String::from(
        "NAME: web\nLAST DEPLOYED: Mon Dec  2 11:05:00 2026\nNAMESPACE: prod\nSTATUS: deployed\nREVISION: 22\nTEST SUITE: None\nRESOURCES:\n==> v1/Pod(related)\nNAME                    READY   STATUS             RESTARTS   AGE\n",
    );
    for i in 1..=16 {
        let _ = writeln!(
            status_raw,
            "web-worker-{i:02}           1/1     Running            0          4h"
        );
    }
    status_raw.push_str("web-migrate-01          0/1     CrashLoopBackOff   5          12m\n");
    status_raw.push_str("NOTES:\n");
    for i in 1..=25 {
        let _ = writeln!(
            status_raw,
            "Note line {i:02}: run kubectl port-forward svc/web 8080:80 to inspect the chart."
        );
    }

    let json_raw = "[{\"revision\":22,\"status\":\"deployed\",\"chart\":\"web-1.0.22\"}]\n";
    let hist_file = stubs.path().join("hist.txt");
    let status_file = stubs.path().join("status.txt");
    let json_file = stubs.path().join("helm.json");
    fs::write(&hist_file, &hist_raw).unwrap();
    fs::write(&status_file, &status_raw).unwrap();
    fs::write(&json_file, json_raw).unwrap();

    install_stub(
        stubs.path(),
        "helm",
        &format!(
            r#"for a in "$@"; do
  case "$a" in
    -o|--output|--output=*|-o*|--json|--yaml|--debug) cat '{}'; exit 0 ;;
  esac
done
case "$1" in
  history|hist) cat '{}' ;;
  status) cat '{}' ;;
  *) echo "unexpected: $*" >&2; exit 2 ;;
esac"#,
            json_file.display(),
            hist_file.display(),
            status_file.display(),
        ),
    );

    // 1. `helm history web` compacts cleanly with exact `[stdout:A-B]` & exact log replay.
    let hist_out = run_with_stubs(
        &root,
        stubs.path(),
        &["run", "--", "helm", "history", "web"],
    );
    assert!(hist_out.status.success(), "{}", stderr(&hist_out));
    let hist_shown = stdout(&hist_out);
    assert!(hist_shown.len() < hist_raw.len(), "{hist_shown}");
    contains(&hist_shown, "helm history: 22 revisions");
    contains(&hist_shown, "#21  failed");
    contains(&hist_shown, "[stdout:");
    let hist_id = run_id(&hist_out);
    let hist_replay = cli(&root, &["log", &hist_id, "--stream", "stdout"]);
    assert_eq!(stdout(&hist_replay), hist_raw);

    // 2. `helm status web --show-resources` pins unhealthy pod & replays exact log.
    let st_out = run_with_stubs(
        &root,
        stubs.path(),
        &["run", "--", "helm", "status", "web", "--show-resources"],
    );
    assert!(st_out.status.success(), "{}", stderr(&st_out));
    let st_shown = stdout(&st_out);
    assert!(st_shown.len() < status_raw.len(), "{st_shown}");
    contains(&st_shown, "helm status: web");
    contains(&st_shown, "CrashLoopBackOff");
    contains(&st_shown, "[stdout:");
    let st_id = run_id(&st_out);
    let st_replay = cli(&root, &["log", &st_id, "--stream", "stdout"]);
    assert_eq!(stdout(&st_replay), status_raw);

    // 3. Machine-format and debug flags fail closed and pass through untouched.
    for args in [
        &["run", "--", "helm", "history", "web", "-o", "json"][..],
        &["run", "--", "helm", "history", "web", "--output=yaml"][..],
        &["run", "--", "helm", "history", "web", "--json"][..],
        &["run", "--", "helm", "status", "web", "--yaml"][..],
        &["run", "--", "helm", "status", "web", "--debug"][..],
    ] {
        let out = run_with_stubs(&root, stubs.path(), args);
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        assert_eq!(stdout(&out), json_raw, "{args:?}");
    }
}

#[cfg(unix)]
#[test]
fn wave31_8_compose_ps_variants_compact_with_exact_replay_and_fail_closed() {
    use std::fmt::Write as _;

    let (_dir, root) = workspace();
    let stubs = TempDir::new().unwrap();

    let mut compose_v2 = String::from(
        "NAME                 IMAGE                  COMMAND                   SERVICE     CREATED       STATUS                       PORTS\n",
    );
    for i in 1..=10 {
        let _ = writeln!(
            compose_v2,
            "shop-worker-{i:<2}       ghcr.io/acme/wrk:1.4   \"worker --queues=all\"     worker      3 hours ago   Up 3 hours (healthy)         8080/tcp"
        );
    }
    for i in 1..=6 {
        let _ = writeln!(
            compose_v2,
            "shop-edge-{i:<2}         ghcr.io/acme/edge:1.4  \"nginx -g 'daemon off;'\"  edge        3 hours ago   running                      0.0.0.0:808{i}->80/tcp"
        );
    }
    compose_v2.push_str(
        "shop-migrate-1       ghcr.io/acme/api:1.4   \"./migrate up\"            migrate     6 min ago     Exited (1) 5 minutes ago\n",
    );

    let mut podman_raw = String::from(
        "CONTAINER ID  IMAGE                  COMMAND           CREATED       STATUS                     PORTS      NAMES\n",
    );
    for i in 1..=12 {
        let _ = writeln!(
            podman_raw,
            "a1b2c3d4e5{i:02}  ghcr.io/acme/api:1.4   \"./api-server\"    2 hours ago   Up 2 hours (healthy)       8080/tcp   app_api_{i}"
        );
    }
    podman_raw.push_str(
        "f9e8d7c6b5a4  ghcr.io/acme/cron:1.4  \"./cron-runner\"   1 hour ago    Exited (137) 4 minutes ago            app_cron_1\n",
    );

    let raw_passthrough = "shop-worker-1\nshop-edge-1\nshop-migrate-1\n";
    let v2_file = stubs.path().join("compose_v2.txt");
    let podman_file = stubs.path().join("podman_ps.txt");
    let pass_file = stubs.path().join("pass.txt");
    fs::write(&v2_file, &compose_v2).unwrap();
    fs::write(&podman_file, &podman_raw).unwrap();
    fs::write(&pass_file, raw_passthrough).unwrap();

    let compose_script = |normal_file: &Path| {
        format!(
            r#"for a in "$@"; do
  case "$a" in
    --format|--format=*|-q|--quiet|--services|--json) cat '{}'; exit 0 ;;
  esac
done
cat '{}'"#,
            pass_file.display(),
            normal_file.display(),
        )
    };
    install_stub(stubs.path(), "docker", &compose_script(&v2_file));
    install_stub(stubs.path(), "docker-compose", &compose_script(&v2_file));
    install_stub(stubs.path(), "podman", &compose_script(&podman_file));
    install_stub(
        stubs.path(),
        "podman-compose",
        &compose_script(&podman_file),
    );

    for (args, expected_prefix, expected_unhealthy, expected_raw) in [
        (
            &["run", "--", "docker", "compose", "ps", "-a"][..],
            "docker compose ps: 17 containers (1 need attention, 16 healthy)",
            "shop-migrate-1",
            compose_v2.as_str(),
        ),
        (
            &["run", "--", "docker-compose", "ps"][..],
            "docker compose ps: 17 containers (1 need attention, 16 healthy)",
            "shop-migrate-1",
            compose_v2.as_str(),
        ),
        (
            &["run", "--", "podman", "compose", "ps", "-a"][..],
            "podman compose ps: 13 containers (1 need attention, 12 healthy)",
            "app_cron_1",
            podman_raw.as_str(),
        ),
        (
            &["run", "--", "podman-compose", "ps", "-a"][..],
            "podman compose ps: 13 containers (1 need attention, 12 healthy)",
            "app_cron_1",
            podman_raw.as_str(),
        ),
    ] {
        let out = run_with_stubs(&root, stubs.path(), args);
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        let shown = stdout(&out);
        assert!(shown.len() < expected_raw.len(), "{args:?}:\n{shown}");
        contains(&shown, expected_prefix);
        contains(&shown, expected_unhealthy);
        contains(&shown, "[stdout:");
        let id = run_id(&out);
        let replay = cli(&root, &["log", &id, "--stream", "stdout"]);
        assert_eq!(stdout(&replay), expected_raw, "{args:?}");
    }

    // Machine/quiet/service-list flags fail closed and pass through untouched.
    for args in [
        &["run", "--", "docker", "compose", "ps", "--format", "json"][..],
        &["run", "--", "docker", "compose", "ps", "-q"][..],
        &["run", "--", "docker", "compose", "ps", "--services"][..],
        &["run", "--", "podman", "compose", "ps", "--quiet"][..],
        &["run", "--", "docker-compose", "ps", "--json"][..],
        &["run", "--", "podman-compose", "ps", "--format=json"][..],
    ] {
        let out = run_with_stubs(&root, stubs.path(), args);
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        assert_eq!(stdout(&out), raw_passthrough, "{args:?}");
    }
}

#[cfg(unix)]
#[test]
fn wave31_8_gcloud_and_az_service_views_compact_with_exact_replay_and_fail_closed() {
    use std::fmt::Write as _;

    let (_dir, root) = workspace();
    let stubs = TempDir::new().unwrap();

    let mut gcloud_run = String::from(
        "   SERVICE              REGION       URL                                             LAST DEPLOYED BY     LAST DEPLOYED AT\n",
    );
    for i in 1..=16 {
        let _ = writeln!(
            gcloud_run,
            "✔  orders-svc-{i:02}        us-central1  https://orders-svc-{i:02}-abc.a.run.app       ci@acme.iam.gservice  2026-12-01T10:00:00Z"
        );
    }
    gcloud_run.push_str(
        "X  checkout-svc         us-central1  https://checkout-svc-abc.a.run.app            ci@acme.iam.gservice  2026-12-02T11:00:00Z\n",
    );

    let mut gcloud_gke = String::from(
        "NAME             LOCATION     MASTER_VERSION   MASTER_IP       MACHINE_TYPE   NODE_VERSION     NUM_NODES  STATUS\n",
    );
    for i in 1..=14 {
        let _ = writeln!(
            gcloud_gke,
            "prod-cluster-{i:02}  us-central1  1.31.2-gke.1000  34.10.20.{i:<3}    e2-standard-4  1.31.2-gke.1000  6          RUNNING"
        );
    }
    gcloud_gke.push_str(
        "staging-cluster  us-east1     1.31.2-gke.1000  34.10.20.99     e2-standard-4  1.31.2-gke.1000  3          DEGRADED\n",
    );

    let mut az_webapp = String::from(
        "Name               Location    State    ResourceGroup  DefaultHostName\n\
         -----------------  ----------  -------  -------------  -------------------------------\n",
    );
    for i in 1..=15 {
        let _ = writeln!(
            az_webapp,
            "acme-web-{i:02}        eastus      Running  rg-prod        acme-web-{i:02}.azurewebsites.net"
        );
    }
    az_webapp.push_str(
        "acme-billing-api   eastus      Stopped  rg-prod        acme-billing-api.azurewebsites.net\n",
    );

    let mut az_containerapp = String::from(
        "Name               Location    ResourceGroup  ProvisioningState  RunningStatus\n\
         -----------------  ----------  -------------  -----------------  -------------\n",
    );
    for i in 1..=15 {
        let _ = writeln!(
            az_containerapp,
            "ca-worker-{i:02}       westus2     rg-apps        Succeeded          Running"
        );
    }
    az_containerapp
        .push_str("ca-ingest-01       westus2     rg-apps        Failed             Stopped\n");

    let machine_raw = "[{\"name\":\"checkout-svc\",\"status\":\"FAILED\"}]\n";
    let f_run = stubs.path().join("gcloud_run.txt");
    let f_gke = stubs.path().join("gcloud_gke.txt");
    let f_web = stubs.path().join("az_web.txt");
    let f_ca = stubs.path().join("az_ca.txt");
    let f_mach = stubs.path().join("machine.json");
    fs::write(&f_run, &gcloud_run).unwrap();
    fs::write(&f_gke, &gcloud_gke).unwrap();
    fs::write(&f_web, &az_webapp).unwrap();
    fs::write(&f_ca, &az_containerapp).unwrap();
    fs::write(&f_mach, machine_raw).unwrap();

    install_stub(
        stubs.path(),
        "gcloud",
        &format!(
            r#"for a in "$@"; do
  case "$a" in
    --format|--format=*) cat '{}'; exit 0 ;;
  esac
done
case "$1" in
  run) cat '{}' ;;
  container) cat '{}' ;;
  *) echo "unexpected: $*" >&2; exit 2 ;;
esac"#,
            f_mach.display(),
            f_run.display(),
            f_gke.display(),
        ),
    );
    install_stub(
        stubs.path(),
        "az",
        &format!(
            r#"prev=""
for a in "$@"; do
  if [ "$prev" = "-o" ] || [ "$prev" = "--output" ]; then
    [ "$a" != "table" ] && {{ cat '{}'; exit 0; }}
  fi
  case "$a" in
    --query|--query=*|-ojson|-oyaml|-otsv|--output=json|--output=yaml|--output=tsv) cat '{}'; exit 0 ;;
  esac
  prev="$a"
done
case "$1" in
  webapp) cat '{}' ;;
  containerapp) cat '{}' ;;
  *) echo "unexpected: $*" >&2; exit 2 ;;
esac"#,
            f_mach.display(),
            f_mach.display(),
            f_web.display(),
            f_ca.display(),
        ),
    );

    for (args, expected_label, expected_unhealthy, expected_raw) in [
        (
            &["run", "--", "gcloud", "run", "services", "list"][..],
            "gcloud run services list: 17 row(s) (1 unhealthy/attention, 16 healthy)",
            "checkout-svc",
            gcloud_run.as_str(),
        ),
        (
            &["run", "--", "gcloud", "container", "clusters", "list"][..],
            "gcloud container clusters list: 15 row(s) (1 unhealthy/attention, 14 healthy)",
            "staging-cluster",
            gcloud_gke.as_str(),
        ),
        (
            &["run", "--", "az", "webapp", "list", "-o", "table"][..],
            "az webapp list: 16 row(s) (1 unhealthy/attention, 15 healthy)",
            "acme-billing-api",
            az_webapp.as_str(),
        ),
        (
            &["run", "--", "az", "containerapp", "list", "-o", "table"][..],
            "az containerapp list: 16 row(s) (1 unhealthy/attention, 15 healthy)",
            "ca-ingest-01",
            az_containerapp.as_str(),
        ),
    ] {
        let out = run_with_stubs(&root, stubs.path(), args);
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        let shown = stdout(&out);
        assert!(shown.len() < expected_raw.len(), "{args:?}:\n{shown}");
        contains(&shown, expected_label);
        contains(&shown, expected_unhealthy);
        contains(&shown, "[stdout:");
        let id = run_id(&out);
        let replay = cli(&root, &["log", &id, "--stream", "stdout"]);
        assert_eq!(stdout(&replay), expected_raw, "{args:?}");
    }

    // Machine-format and query flags fail closed and pass through untouched.
    for args in [
        &[
            "run", "--", "gcloud", "run", "services", "list", "--format", "json",
        ][..],
        &[
            "run",
            "--",
            "gcloud",
            "container",
            "clusters",
            "list",
            "--format=yaml",
        ][..],
        &["run", "--", "az", "webapp", "list", "-o", "json"][..],
        &["run", "--", "az", "webapp", "list", "-o", "tsv"][..],
        &[
            "run",
            "--",
            "az",
            "containerapp",
            "list",
            "--query",
            "[].name",
        ][..],
    ] {
        let out = run_with_stubs(&root, stubs.path(), args);
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        assert_eq!(stdout(&out), machine_raw, "{args:?}");
    }
}

#[cfg(unix)]
#[test]
fn wave31_8_pip_audit_and_bundle_audit_compact_with_wrappers_reruns_and_fail_closed() {
    use std::fmt::Write as _;

    let (_dir, root) = workspace();
    let stubs = TempDir::new().unwrap();

    let mut pip_raw = String::from(
        "Name            Version  ID                  Fix Versions  Description\n\
         --------------  -------  ------------------  ------------  ------------------------------------------------------------------\n",
    );
    // Enough advisories that the raw table overflows the preview budget, so the
    // grouped view (which only replaces a preview when it is smaller) takes over.
    for i in 1..=60 {
        let _ = writeln!(
            pip_raw,
            "low-pkg-{i:02}      1.0.{i:<3}  PYSEC-2025-{i:04}     1.0.{:<8}  Minor advisory description text for package {i} with remediation details",
            i + 1
        );
    }
    let _ = writeln!(
        pip_raw,
        "cryptography    41.0.1   GHSA-xxxx-yyyy-9999 42.0.5        Critical remote authentication bypass vulnerability in TLS parser"
    );

    let mut ba_raw = String::new();
    for i in 1..=10 {
        let _ = write!(
            ba_raw,
            "Name: gem-low-{i:02}\nVersion: 1.0.{i}\nCVE: CVE-2025-{i:04}\nCriticality: Low\nURL: https://nvd.nist.gov/vuln/detail/CVE-2025-{i:04}\nTitle: Minor issue in gem {i} during serialization\nSolution: upgrade to >= 1.0.{}\n\n",
            i + 1
        );
    }
    ba_raw.push_str(
        "Name: actionpack\nVersion: 7.0.4\nCVE: CVE-2024-55555\nCriticality: Critical\nURL: https://nvd.nist.gov/vuln/detail/CVE-2024-55555\nTitle: Critical XSS vulnerability in actionpack\nSolution: upgrade to ~> 7.0.8\n\nVulnerabilities found!\n",
    );

    let pass_raw = "{\"dependencies\":[]}\n";
    let pip_file = stubs.path().join("pip.txt");
    let ba_file = stubs.path().join("ba.txt");
    let pass_file = stubs.path().join("pass.json");
    fs::write(&pip_file, &pip_raw).unwrap();
    fs::write(&ba_file, &ba_raw).unwrap();
    fs::write(&pass_file, pass_raw).unwrap();

    install_stub(
        stubs.path(),
        "pip-audit",
        &format!(
            r#"for a in "$@"; do
  case "$a" in
    --fix|-f|-f*|--format|--format=*|--json) cat '{}'; exit 0 ;;
  esac
done
cat '{}'
exit 1"#,
            pass_file.display(),
            pip_file.display(),
        ),
    );
    install_stub(stubs.path(), "uv", r#"shift; exec "$@""#);

    let ba_script = format!(
        r#"for a in "$@"; do
  case "$a" in
    update|-F|-F*|-lu|--update|--json) cat '{}'; exit 0 ;;
  esac
done
cat '{}'
exit 1"#,
        pass_file.display(),
        ba_file.display(),
    );
    install_stub(stubs.path(), "bundle-audit", &ba_script);
    install_stub(stubs.path(), "bundler-audit", &ba_script);
    install_stub(
        stubs.path(),
        "bundle",
        &format!(
            r#"case "$1" in
  exec) shift; exec "$@" ;;
  audit) shift; exec bundle-audit "$@" ;;
  *) echo "unexpected: $*" >&2; exit 2 ;;
esac"#
        ),
    );

    // 1. Direct & wrapped `pip-audit` and `bundle-audit`/`bundler-audit`/`bundle audit`.
    for (args, expected_needle, expected_raw) in [
        (
            &["run", "--fresh", "--", "pip-audit", "--desc"][..],
            "cryptography",
            pip_raw.as_str(),
        ),
        (
            &["run", "--fresh", "--", "uv", "run", "pip-audit", "--desc"][..],
            "cryptography",
            pip_raw.as_str(),
        ),
        (
            &["run", "--fresh", "--", "bundle-audit", "check"][..],
            "actionpack",
            ba_raw.as_str(),
        ),
        (
            &["run", "--fresh", "--", "bundler-audit"][..],
            "actionpack",
            ba_raw.as_str(),
        ),
        (
            &["run", "--fresh", "--", "bundle", "audit"][..],
            "actionpack",
            ba_raw.as_str(),
        ),
        (
            &["run", "--fresh", "--", "bundle", "exec", "bundle-audit"][..],
            "actionpack",
            ba_raw.as_str(),
        ),
    ] {
        let out = run_with_stubs(&root, stubs.path(), args);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {}", stderr(&out));
        let shown = stdout(&out);
        assert!(shown.len() < expected_raw.len(), "{args:?}:\n{shown}");
        contains(&shown, expected_needle);
        contains(&shown, "[stdout:");
        let id = run_id(&out);
        let replay = cli(&root, &["log", &id, "--stream", "stdout"]);
        assert_eq!(stdout(&replay), expected_raw, "{args:?}");
    }

    // 2. Fail-closed pass-through on mutating / machine-format flags.
    for args in [
        &["run", "--", "pip-audit", "--fix"][..],
        &["run", "--", "pip-audit", "-fjson"][..],
        &["run", "--", "pip-audit", "--json"][..],
        &["run", "--", "uv", "run", "pip-audit", "--fix"][..],
        &["run", "--", "bundle-audit", "update"][..],
        &["run", "--", "bundle-audit", "check", "-Fjson"][..],
        &["run", "--", "bundle-audit", "check", "-lu"][..],
        &["run", "--", "bundle-audit", "check", "--json"][..],
        &["run", "--", "bundle", "exec", "bundle-audit", "update"][..],
    ] {
        let out = run_with_stubs(&root, stubs.path(), args);
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        assert_eq!(stdout(&out), pass_raw, "{args:?}");
    }
}

#[cfg(unix)]
#[test]
fn wave33_rerun_deltas_status_flips_and_resume_coalescing_e2e() {
    let (_dir, root) = workspace();
    let stubs = TempDir::new().unwrap();
    let state_file = stubs.path().join("pytest_stage");

    let stage1 = "\
============================= test session starts ==============================
collected 6 items

tests/test_billing.py .FF...                                             [100%]

=================================== FAILURES ===================================
_____________________________ test_apply_discount ______________________________

    def test_apply_discount():
>       assert apply_discount(100, 10) == 90
E       AssertionError: assert 95 == 90

tests/test_billing.py:14: AssertionError
_____________________________ test_compute_tax _________________________________

    def test_compute_tax():
>       assert compute_tax(100) == 20
E       AssertionError: assert 18 == 20

tests/test_billing.py:22: AssertionError
=========================== short test summary info ============================
FAILED tests/test_billing.py::test_apply_discount - AssertionError: assert 95 == 90
FAILED tests/test_billing.py::test_compute_tax - AssertionError: assert 18 == 20
========================= 2 failed, 4 passed in 0.12s ==========================
";
    let stage2 = "\
============================= test session starts ==============================
collected 6 items

tests/test_billing.py ..F...                                             [100%]

=================================== FAILURES ===================================
_____________________________ test_compute_tax _________________________________

    def test_compute_tax():
>       assert compute_tax(100) == 20
E       AssertionError: assert 18 == 20

tests/test_billing.py:22: AssertionError
=========================== short test summary info ============================
FAILED tests/test_billing.py::test_compute_tax - AssertionError: assert 18 == 20
========================= 1 failed, 5 passed in 0.11s ==========================
";
    let stage3 = "\
============================= test session starts ==============================
collected 6 items

tests/test_billing.py ......                                             [100%]

============================== 6 passed in 0.09s ===============================
";
    let stage4 = "\
============================= test session starts ==============================
collected 6 items

tests/test_billing.py .....F                                             [100%]

=================================== FAILURES ===================================
_____________________________ test_refund_edge _________________________________

    def test_refund_edge():
>       assert refund(50) == 50
E       AssertionError: assert 0 == 50

tests/test_billing.py:39: AssertionError
=========================== short test summary info ============================
FAILED tests/test_billing.py::test_refund_edge - AssertionError: assert 0 == 50
========================= 1 failed, 5 passed in 0.10s ==========================
";
    let f1 = stubs.path().join("s1.txt");
    let f2 = stubs.path().join("s2.txt");
    let f3 = stubs.path().join("s3.txt");
    let f4 = stubs.path().join("s4.txt");
    fs::write(&f1, stage1).unwrap();
    fs::write(&f2, stage2).unwrap();
    fs::write(&f3, stage3).unwrap();
    fs::write(&f4, stage4).unwrap();

    install_stub(
        stubs.path(),
        "pytest",
        &format!(
            r#"stage=$(cat '{}')
case "$stage" in
  1) cat '{}'; exit 1 ;;
  2) cat '{}'; exit 1 ;;
  3) cat '{}'; exit 0 ;;
  4) cat '{}'; exit 1 ;;
esac"#,
            state_file.display(),
            f1.display(),
            f2.display(),
            f3.display(),
            f4.display(),
        ),
    );

    let run_pytest = |stage: &str| {
        fs::write(&state_file, stage).unwrap();
        run_with_stubs(&root, stubs.path(), &["run", "--", "pytest"])
    };

    // 1. Initial failure (2 failing tests).
    let o1 = run_pytest("1");
    assert_eq!(o1.status.code(), Some(1));
    let id1 = run_id(&o1);
    contains(&stdout(&o1), "test_apply_discount");
    contains(&stdout(&o1), "test_compute_tax");

    // 2. Identical rerun -> maximally compact unchanged notice, preserving exit 1.
    let o2 = run_pytest("1");
    assert_eq!(o2.status.code(), Some(1));
    let id2 = run_id(&o2);
    assert_eq!(stdout(&o2), format!("Output unchanged since {id1}.\n"));

    // 3. Partial fix (`test_apply_discount` resolved, `test_compute_tax` still failing at shifted line).
    let o3 = run_pytest("2");
    assert_eq!(o3.status.code(), Some(1));
    let id3 = run_id(&o3);
    let s3 = stdout(&o3);
    contains(&s3, &format!("Compared with {id2}:\n"));
    contains(&s3, "- tests/test_billing.py::test_apply_discount ");
    contains(&s3, "Still failing: 1 unchanged [stdout:");

    // 4. All passing (`nonzero -> 0`).
    let o4 = run_pytest("3");
    assert_eq!(o4.status.code(), Some(0));
    let id4 = run_id(&o4);
    let s4 = stdout(&o4);
    contains(&s4, &format!("Compared with {id3}:\n"));
    contains(&s4, "- tests/test_billing.py::test_compute_tax ");
    contains(&s4, "All 1 prior failure(s) resolved.");

    // 5. Regression (`0 -> nonzero`).
    let o5 = run_pytest("4");
    assert_eq!(o5.status.code(), Some(1));
    let id5 = run_id(&o5);
    let s5 = stdout(&o5);
    contains(&s5, &format!("Compared with {id4}:\n"));
    contains(&s5, "+ tests/test_billing.py::test_refund_edge ");
    contains(&s5, "[stdout:");

    // 6. `justless resume` coalesces all 5 `pytest` runs onto 1 crisp line with
    //    latest handle, latest exit 1, repeat count ×5, earliest handle, and prior exit 0.
    let resumed = stdout(&cli(&root, &["resume"]));
    let run_lines: Vec<&str> = resumed
        .lines()
        .filter(|line| line.starts_with("run-"))
        .collect();
    assert_eq!(run_lines.len(), 1, "{resumed}");
    contains(
        run_lines[0],
        &format!("{id5} · pytest · exit 1 · ×5 (since {id1}, was exit 0)"),
    );
}
