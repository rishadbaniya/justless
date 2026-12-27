//! Compact Claude Code Bash output that the command hook left alone.
//!
//! The command hook routes a supported command only when it can rewrite it in
//! place. Pipes such as `cargo test 2>&1 | tail -50`, lists it passes through and
//! Claude Code's own `grep` reach the agent whole. This PostToolUse handler
//! archives such a result as a run and replaces it with the compaction
//! `justless run --hook` gives the same command, followed by the run marker.
//! Secrets in the replacement are redacted as in any run's preview, and the
//! archive keeps the exact output for `log --unredacted`.
//!
//! Contract, from the hooks reference
//! (<https://code.claude.com/docs/en/hooks#posttooluse-decision-control>):
//! PostToolUse "fire[s] after a tool has already executed successfully" and
//! `updatedToolOutput` "Replaces the tool's output with the provided value before
//! it is sent to Claude. The value must match the tool's output shape." The page's
//! example names the Bash shape: "`Bash` returns an object with `stdout`, `stderr`,
//! `interrupted`, and `isImage` fields", and "a value that doesn't match the tool's
//! output schema is ignored and the original output is used". A command that exits
//! with another status fires PostToolUseFailure, which "can't rewrite a result", so
//! a failure this handler sees has been masked by the command line itself, such as
//! by `| tail`. The tools reference
//! (<https://code.claude.com/docs/en/tools-reference#output-limits>) says a result
//! over roughly 30,000 characters reaches Claude as "the path of a file saved to
//! the session directory and truncated past 64 MiB, plus a preview of up to the
//! first 2,000 characters", and that exit 1 is a valid result only for `grep`,
//! `rg`, `egrep`, `fgrep`, `find`, `diff`, `test`, `[`, `git diff` and `git grep`.
//!
//! The reference lists no per-field Bash schema. These fields come from the output
//! schema in the Claude Code 2.1.327 binary
//! (`~/.local/share/claude/versions/2.1.327`, read-only): `stdout`, `stderr` and
//! `interrupted` are required, and the optional fields include `isImage`,
//! `backgroundTaskId`, `timedOutAfterMs`, `returnCodeInterpretation` ("Semantic
//! interpretation for non-error exit codes with special meaning"),
//! `structuredContent`, `persistedOutputPath` ("Path to the persisted full output
//! in tool-results dir (set when output is too large for inline)"),
//! `persistedOutputSize` and `stdoutHoldsOutputEnd`. There is no exit code. The
//! same binary validates a rewrite against that schema and renders it with the
//! tool's own mapper, which shows a persisted path and preview whenever
//! `persistedOutputPath` is set. Claude Code's shell captures stderr into
//! `stdout`; in transcripts `stderr` only ever held its own `Shell cwd was reset`
//! note, so it is left as it is.
use std::borrow::Cow;
use std::ffi::OsString;
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Value, json};

use justless_core::workspace::{Workspace, write_json};
use justless_state::capture::{self, Origin};

/// The largest output this hook archives, in lines and bytes. Grouping looks up a
/// path for each line, and a review measured up to about 145 µs per line, so a
/// larger result could outrun the hook's 10-second timeout. Claude Code shows such
/// a result as the path of its saved copy and a short preview, so it passes through.
pub const MAX_LINES: usize = 20_000;
pub const MAX_BYTES: usize = 2 * 1024 * 1024;
/// Claude Code's preview of a result it saved to a file: up to the first 2,000
/// characters. A report that replaces such a result must be no larger.
pub const PREVIEW_CHARS: usize = 2_000;
/// Lines of the original that the shown text left out and that report an error.
const ERROR_LINES: usize = 8;
/// Programs whose output is file content an agent may be about to edit or copy.
const READERS: &[&str] = &[
    "cat", "head", "tail", "sed", "awk", "gawk", "less", "more", "bat", "batcat", "nl", "cut",
    "base64", "xxd", "od", "hexdump", "strings", "git", "echo", "printf",
];
/// Readers that, right after a pipe, only pass on lines of the output before them.
const LINE_FILTERS: &[&str] = &[
    "head", "tail", "cut", "sed", "awk", "gawk", "nl", "less", "more",
];
/// Words that start a command and print nothing, or only the words given to them.
const SILENT: &[&str] = &[
    "echo", "printf", "cd", "pwd", "true", "false", ":", "set", "export", "unset", "local",
    "declare", "typeset", "readonly", "test", "[", "sleep", "wait", "shift", "break", "continue",
    "return", "exit", "trap", "umask", "mkdir", "touch",
];
/// Shell words that open or close a compound command, and those a command follows.
const KEYWORDS: &[&str] = &[
    "if", "then", "else", "elif", "fi", "for", "while", "until", "do", "done", "case", "esac",
    "select", "function", "time", "!", "{", "}", "[[",
];
/// Search and listing programs, whose lines the rules for supported commands
/// and read lists know in the forms they take.
const SEARCHERS: &[&str] = &[
    "grep", "egrep", "fgrep", "ugrep", "rg", "ag", "ack", "find", "fd", "bfs", "ls", "tree", "wc",
];
/// Shells that run the text of a word after `-c`.
const SHELLS: &[&str] = &["sh", "bash", "zsh", "dash", "ksh", "fish"];
const BEFORE_A_COMMAND: &[&str] = &[
    "if", "then", "else", "elif", "while", "until", "do", "time", "!", "{",
];
const NOTE: &str = "Captured from a Claude Code Bash result after the command ran. The archive holds the output Claude Code recorded, with stdout and stderr interleaved, and Claude Code may have shortened it at its own output limits. The exit status is the whole command line's as Claude Code reported it: 0, or 1 where Claude Code read exit 1 as a valid result, so a pipe can hide its first command's failure.";

/// A run marker that `justless run` already printed, alone on its line.
static RUN_MARKER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^\[justless run-[A-Za-z0-9]+(?:\]| · )").expect("run marker pattern")
});
/// Lines that report an error wherever they appear in merged output, at the start
/// of the line, as compilers, Git, Go, Node and Python print them.
static ERROR_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:error(?:\[[A-Za-z0-9]+\])?:|fatal(?: error)?:|FATAL[: ]|Error:|ERROR:|panic:|npm ERR!|Traceback \(most recent call last\):)",
    )
    .expect("error line pattern")
});
/// Lines of a failing test: a Rust panic and its assertion, a Go `--- FAIL:`, a
/// pytest `FAILED` line, or a Dart/Flutter test failure. A test report that names
/// no failing test, such as one whose `FAILED` line a `| tail` cut off, is
/// followed by these instead.
static FAILURE_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:thread '[^']*' (?:\(\d+\) )?panicked at |assertion|  left: | right: |--- FAIL: |FAILED |\s*(?:FAIL|TIMEOUT) \[|failures:\s*$|\s*\d{2,}:\d{2}\s+\+\d+(?:\s+~\d+)?\s+-\d+:.*\[E\]|Some tests failed\.?$)",
    )
    .expect("test failure pattern")
});
/// Leading structured-log indicators used to recognize noisy multi-line log
/// streams from unrouted commands (e.g. app servers, workers, scripts) without
/// matching code search output, diffs or plain progress messages.
static STRUCTURED_LOG_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^(?:",
        r"\[pod/[^\]]+\]\s+",
        r"|[IWEF]\d{4}\s+\d{2}:\d{2}:\d{2}(?:\.\d+)?\s+",
        r"|\[?\d{4}[-/]\d{2}[-/]\d{2}[T ]\d{2}:\d{2}:\d{2}(?:[.,]\d+)?(?:Z|[+-]\d{2}:?\d{2})?\]?(?:\s|$)",
        r"|\[?\d{2}:\d{2}:\d{2}(?:[.,]\d+)?\]?\s+",
        r"|(?:Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec)\s+\d{1,2}\s+\d{2}:\d{2}:\d{2}\s+\S+",
        r"|\[?(?:TRACE|DEBUG|INFO|WARN(?:ING)?|ERROR|FATAL|CRITICAL|NOTICE)\]?(?::|\s)\s*\S",
        r"|\[\s*(?i:trace|debug|info|warn(?:ing)?|error|fatal|critical|notice)\s*\]\s+\S",
        r"|(?:ts|time|timestamp|level|lvl|severity)=\S+",
        r")",
    ))
    .expect("structured log line pattern")
});
/// Standalone Common/Combined Log Format HTTP access log line (Nginx, Apache,
/// Gunicorn, Caddy) such as
/// `10.0.0.42 - - [25/Nov/2026:10:00:01 +0000] "GET /api/orders HTTP/1.1" 200 1234`.
static CLF_ACCESS_LOG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"^\S+\s+\S+\s+\S+\s+\[\d{2}/(?:Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec)/\d{4}:\d{2}:\d{2}:\d{2}(?:\s+[+-]\d{4})?\]\s+"(?:GET|POST|PUT|PATCH|DELETE|HEAD|OPTIONS|CONNECT|TRACE)\s+"#,
    )
    .expect("CLF access log pattern")
});
/// Compose-style service prefix (`api-1  | ...`) followed by a structured log
/// payload (timestamp, level, JSON object, or HTTP request/status).
static COMPOSE_LOG_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[A-Za-z][A-Za-z0-9._-]{0,31}\s+\|\s+(.+)$").expect("compose log line pattern")
});
/// Programs whose own messages, such as `find: x: Permission denied`, can sit among
/// the records of a search or listing in merged output.
const TOOLS: &[&str] = &[
    "grep", "ugrep", "egrep", "fgrep", "rg", "find", "bfs", "fd", "ls", "tree", "git", "ag", "ack",
    "sh", "bash", "zsh", "xargs", "env", "timeout",
];
const TOOL_ERRORS: &[&str] = &[
    "error",
    "no such file",
    "permission denied",
    "not permitted",
    "cannot ",
    "not found",
    "invalid",
    "is a directory",
    "not a directory",
];

/// Whether a Bash result's `stderr` holds nothing the command printed: it is
/// empty, or only the note Claude Code adds on a line of its own after a command
/// left the session's working directories, `Shell cwd was reset to DIR`. Claude
/// Code's main session adds it to every `cd` to a folder outside them.
pub fn no_stderr(stderr: &str) -> bool {
    let note = stderr.trim_matches('\n');
    note.is_empty()
        || note
            .strip_prefix("Shell cwd was reset to ")
            .is_some_and(|dir| !dir.is_empty() && !dir.contains('\n'))
}

/// Extract the command's exit status from a `tool_response` object. Preserves
/// explicit non-zero exit codes (`exitCode`, `exit_code`, `returnCode`,
/// `exitStatus`, integer `status`) and falls back to `returnCodeInterpretation`
/// (parsing an explicit non-zero code when phrased like `Exit code N`, else 1).
pub fn response_exit_status(response: &serde_json::Map<String, Value>) -> i32 {
    for key in [
        "exitCode",
        "exit_code",
        "returnCode",
        "exitStatus",
        "status",
    ] {
        if let Some(code) = response
            .get(key)
            .and_then(Value::as_i64)
            .and_then(|n| i32::try_from(n).ok())
        {
            return code;
        }
    }
    if let Some(text) = response
        .get("returnCodeInterpretation")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        return parse_interpretation_code(text).unwrap_or(1);
    }
    0
}

fn parse_interpretation_code(text: &str) -> Option<i32> {
    let bytes = text.as_bytes();
    for needle in [&b"exit code"[..], b"exit status", b"return code", b"status"] {
        if let Some(pos) = find_ascii_icase(bytes, needle) {
            let rest = text[pos + needle.len()..]
                .trim_start_matches(|c: char| c.is_ascii_whitespace() || c == ':' || c == '=');
            let digits_end = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
            if digits_end > 0
                && let Ok(code) = rest[..digits_end].parse::<i32>()
                && code != 0
            {
                return Some(code);
            }
        }
    }
    None
}

use justless_core::view_util::find_ascii_ci_bytes as find_ascii_icase;

#[inline]
fn has_run_marker(text: &str) -> bool {
    text.contains("[justless run-") && RUN_MARKER.is_match(text)
}

/// Claude Code PostToolUse handler for the Bash tool. Returns `None` to leave the
/// result unchanged: a command already routed through Justless, a background,
/// interrupted or image result, output the run path would show verbatim, and any
/// command line whose output is not one supported command's lines.
pub fn claude_bash(ws: &Workspace, input: &Value) -> Option<Value> {
    if input["hook_event_name"] != "PostToolUse" || input["tool_name"] != "Bash" {
        return None;
    }
    let call = &input["tool_input"];
    let command = call["command"].as_str()?;
    // While `.justless.toml` fails to load, the output stays as the command left it.
    let exclusions = crate::rewrite::Exclusions::of(ws).ok()?;
    if call["run_in_background"] == true
        || command_disables_justless(command)
        || excluded(&exclusions, command)
    {
        return None;
    }
    let response = input["tool_response"].as_object()?;
    let stdout = response.get("stdout")?.as_str()?;
    response.get("stderr")?.as_str()?;
    if response.get("interrupted")?.as_bool()?
        || response
            .get("isImage")
            .is_some_and(|image| image != &Value::Bool(false))
        || [
            "backgroundTaskId",
            "timedOutAfterMs",
            "structuredContent",
            "rawOutputPath",
        ]
        .iter()
        .any(|key| response.get(*key).is_some_and(|value| !value.is_null()))
    {
        return None;
    }
    // Output with a run marker was already routed, unless it is the text of a
    // `git show` blob, which the read below matches byte for byte.
    let routed = has_run_marker(stdout);
    // The read parsers take the line with the plain variables it sets itself
    // filled in and its globs expanded, as the shell ran it. The reports below
    // read it as written.
    let session = input["cwd"].as_str().map_or(ws.cwd.as_path(), Path::new);
    let expanded = (!cfg!(windows))
        .then(|| crate::batch::as_run(command, Some(session)))
        .flatten();
    let reads = expanded.as_deref().unwrap_or(command);
    let read = (!cfg!(windows))
        .then(|| crate::shellread::parse(reads))
        .flatten();
    // A read that ends in `| cat` printed the read's bytes, so it is handled as
    // the read alone.
    let reads = read.as_ref().map_or(reads, |read| read.unpiped(reads));
    let command = if expanded.is_some() { command } else { reads };
    if let Some(read) = read {
        // A `git show` blob that is not outlined gets the ordinary report below.
        let object = read.object();
        if routed && !object {
            return None;
        }
        // A wide read the range outline cannot show, such as a shell script,
        // keeps the read list's excerpt, and so does a read of a file outside
        // the workspace, which the single-file read never takes.
        let outside = !read.inside(&ws.root, session);
        let compacted = crate::shellread::claude(ws, input, &read, || {
            read_list(reads)
                .or_else(|| crate::batch::Batch::parse_read(reads).filter(|_| outside))
                .filter(|_| !object)
                .and_then(|batch| batch.compact(ws, input))
        });
        if compacted.is_some() || !object {
            return compacted;
        }
    }
    // A batch the recheck cannot verify, such as a diff shaped by repository
    // settings, still gets the report for its one kind of command below.
    if !cfg!(windows)
        && !routed
        && let Some(compacted) = read_list(reads).and_then(|batch| batch.compact(ws, input))
    {
        return Some(compacted);
    }
    if routed {
        return None;
    }
    let settings = ws.settings().ok()?;
    let persisted = response.get("persistedOutputPath").and_then(Value::as_str);
    if persisted.is_none() && stdout.len() <= settings.context_budget {
        return None;
    }
    // A line no rule above reads, such as a script, a loop or a tool no hook
    // knows, gets the clipped preview of a run, unless it prints file content.
    // For a result Claude Code saved to a file, an unknown command is replaced
    // only when a structured view (JSON tables, logview, inventory, or stack
    // trace collapsing) compacts it within Claude Code's preview budget.
    let (plan, unknown_persisted) = match plan(command) {
        Some(plan) => (plan, false),
        None if persisted.is_none() => (unknown_plan(command)?, false),
        None => (unknown_plan(command)?, true),
    };
    // A window of the lines, such as `| sed -n 'A,Bp'`, is compacted only from the
    // text Claude Code shows inline.
    if plan.strict() && persisted.is_some() {
        return None;
    }
    let cwd = input["cwd"]
        .as_str()
        .map_or_else(|| ws.cwd.clone(), PathBuf::from)
        .canonicalize()
        .ok()?;
    if !cwd.starts_with(&ws.root) {
        return None;
    }
    let directory = entered(&cwd, &ws.root, &plan.cd)?;
    let run_ws = Workspace {
        root: ws.root.clone(),
        cwd: directory,
        state: ws.state.clone(),
        // The agent's shell runs a printed command from where this line started.
        origin: cwd.clone(),
    };
    let args: Vec<OsString> = plan.words.iter().map(OsString::from).collect();
    // The preview budget `justless run` would give these words, which adapts to
    // how often agents reopened the family's clipped logs. The run path shows
    // output up to this size, or the context budget, verbatim.
    let run_budget = justless_state::adaptive::preview_budget(&run_ws, &args).ok()?;
    let threshold = settings.context_budget.max(run_budget);
    let output = match persisted {
        Some(path) => read_persisted(path, response.get("persistedOutputSize")?, stdout)?,
        None => stdout.as_bytes().to_vec(),
    };
    if output.len() <= threshold
        || output.len() > MAX_BYTES
        || output.iter().filter(|&&byte| byte == b'\n').count() > MAX_LINES
    {
        return None;
    }
    let column_width = plan.columns();
    let has_filters = !plan.filters.is_empty() || !plan.later.is_empty();
    let (clipped_columns, start_cut, end_cut, ends_early) =
        if column_width.is_none() && !has_filters {
            (false, false, false, false)
        } else {
            let shown_text = String::from_utf8_lossy(&output);
            let clipped_columns = column_width
                .is_some_and(|width| shown_text.lines().any(|line| line.len() >= width));
            // A line `cut -c1-N` may have clipped reads as a search match still, since a
            // match keeps its path and line number at the start, but not as a test, patch,
            // lint or listing line.
            if clipped_columns && plan.profile != Some(justless_shell::filters::Profile::Search) {
                return None;
            }
            let (start_cut, end_cut, ends_early) = plan.cut(shown_text.lines().count());
            (clipped_columns, start_cut, end_cut, ends_early)
        };
    // For a result Claude Code saved to a file, the agent would have seen the first
    // 2,000 characters. The report gets three quarters of that, so it fits with its
    // error lines and marker.
    let preview = persisted.map(|_| {
        stdout
            .chars()
            .take(PREVIEW_CHARS)
            .map(char::len_utf8)
            .sum::<usize>()
    });
    let budget = preview.map_or(run_budget, |preview| run_budget.min(preview * 3 / 4));
    // Preserve explicit non-zero exit codes and `returnCodeInterpretation` so
    // failing runs keep their exit status and failure signals through compaction.
    let status = response_exit_status(response);
    let session = input["session_id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .map_or_else(
            || "terminal".to_owned(),
            |id| capture::source_digest(id.as_bytes())[..24].to_owned(),
        );
    let mut note = NOTE.to_owned();
    if let Some(preview) = preview {
        note.push_str(&format!(
            " Claude Code saved this {}-byte output to a file and would have shown its first {PREVIEW_CHARS} characters, so raw_bytes counts those {preview} bytes.",
            output.len()
        ));
    }
    let origin = Origin {
        command: command.to_owned(),
        label: plan.label.clone(),
        note,
        outline: None,
    };
    // The same redactor the capture uses for the previews and footer. A
    // configuration it cannot read stops the capture too.
    let redactor = justless_core::redact::for_run(ws).ok()?;
    let record = |budget: usize| {
        capture::record_cut(
            &run_ws,
            &args,
            &output,
            status,
            budget,
            &session,
            (&origin, &[], ends_early),
        )
        .ok()
    };
    let mut shown = record(budget)?;
    let mut archive = ws.state.join("runs").join(&shown.run.id);
    let mut text: String = shown
        .previews
        .iter()
        .map(|(_, bytes)| String::from_utf8_lossy(bytes))
        .collect();
    let archive_complete = shown.run.produced_bytes.is_empty();
    let is_structured_view = text.starts_with("[JSON ")
        || text.starts_with("[table: ")
        || text.starts_with("[CSV ")
        || text.starts_with("[CSV; ")
        || text.starts_with("[TSV ");
    let was_clipped = text.contains("[output clipped. Full log retained.]");
    let cmd_refs: Vec<&str> = plan.source_words().iter().map(String::as_str).collect();
    let single_cmd = !plan.mixed_loose;
    let is_log_cmd = is_log_command(&cmd_refs);
    let lint_kind = single_cmd.then(|| lint_target(&cmd_refs)).flatten();
    let lossless_only = ws.settings().is_ok_and(|s| s.lossless_only)
        || run_ws.settings().is_ok_and(|s| s.lossless_only);
    let mut replaced = false;
    let mut used_logview =
        is_log_cmd && shown.report && shown.run.summary.kind.is_empty() && !is_structured_view;
    let mut used_lint = shown.run.summary.kind == "lint"
        || (lint_kind.is_some()
            && shown.report
            && shown.run.summary.kind.is_empty()
            && !is_structured_view);
    let will_try_replace = !lossless_only
        && archive_complete
        && !shown.report
        && !is_structured_view
        && !clipped_columns;
    let will_try_floor = !lossless_only && plan.strict() && !shown.report;
    let will_scan_errors = !(shown.footer.is_empty() || used_lint || used_logview);
    // Redact the full output once lazily only when post-run formatters, floor
    // compaction, or unshown error scans actually inspect it.
    let redacted_bytes = if will_try_replace || will_try_floor || will_scan_errors {
        redactor.map_or(Cow::Borrowed(output.as_slice()), |r| r.bytes(&output))
    } else {
        Cow::Borrowed(output.as_slice())
    };
    let redacted_text = if will_try_replace || will_try_floor {
        String::from_utf8_lossy(&redacted_bytes)
    } else {
        Cow::Borrowed("")
    };
    if will_try_replace {
        #[derive(Clone, Copy)]
        enum ReplacementKind {
            Other,
            Logview,
            Lint,
        }
        let mut replacement: Option<(
            String,
            ReplacementKind,
            Option<justless_reports::summary::Summary>,
        )> = None;
        // 1. Extended DevOps inventories (`kubectl get events|svc|ing|pvc|cj`,
        //    `helm list|ls`, `helm diff upgrade|release|revision|rollback`,
        //    `docker|podman images|network ls|volume ls`) when capture did not
        //    match them directly (e.g. flags before subcommands, aliases, or pipes).
        if single_cmd
            && !rejected_by_display_gate(&cmd_refs)
            && let Some(kind) = post_extra_inventory_kind(&cmd_refs)
            && let Some(view) = format_post_extra_inventory(kind, &redacted_text, budget)
            && view.len() <= budget
            && view.len() < output.len()
            && (was_clipped || view.len() + 64 < text.len())
        {
            replacement = Some((view, ReplacementKind::Other, None));
        }
        // 2. High-frequency CLI raw-dump compactors (`kubectl`/`oc describe|top|events`,
        //    `docker`/`podman stats --no-stream`, `docker compose ps`/`podman compose ps`/
        //    `docker-compose ps`/`podman-compose ps`, `gh`/`glab` views & lists,
        //    security audits including `cargo audit`/`pip-audit`/`bundle-audit`/
        //    `bundler-audit`/`bundle audit`, `outdated`/`pip list|freeze`, and
        //    `terraform`/`tofu state list`).
        if single_cmd
            && replacement.is_none()
            && let Some(view) = justless_views::cli_views::format(&cmd_refs, &redacted_text, budget)
            && view.len() <= budget
            && view.len() < output.len()
            && (was_clipped || view.len() + 64 < text.len())
        {
            replacement = Some((view, ReplacementKind::Other, None));
        }
        // 2a. Cloud & Kubernetes diff/rollout/validate/manifest/listing compactors
        //     (`kubectl`/`oc diff|rollout history`, `terraform`/`tofu validate`,
        //     `helm template`/`get manifest`/`history`/`status`, `aws s3 ls`/
        //     `ec2 describe-instances`/`cloudformation describe-stack-events`,
        //     `gcloud run services list`/`container clusters list`, and
        //     `az webapp list`/`containerapp list`).
        if single_cmd
            && replacement.is_none()
            && let Some(view) =
                justless_views::cloud_views::format(&cmd_refs, &redacted_text, budget)
            && view.len() <= budget
            && view.len() < output.len()
            && (was_clipped || view.len() + 64 < text.len())
        {
            replacement = Some((view, ReplacementKind::Other, None));
        }
        // 2b. BuildKit / Docker / Buildx / Compose / Podman build logs.
        if single_cmd
            && replacement.is_none()
            && justless_views::buildkit::is_build_command(&cmd_refs)
            && let Some(view) = justless_views::buildkit::format_for_command(
                &cmd_refs,
                &redacted_text,
                "",
                Some(shown.run.status),
                budget,
            )
            && view.len() <= budget
            && view.len() < output.len()
            && (was_clipped || view.len() + 64 < text.len())
        {
            replacement = Some((view, ReplacementKind::Other, None));
        }
        // 2c. Dependency trees and graphs across all 15 ecosystems (`cargo tree`,
        //     `npm ls`, `pnpm list`, `yarn list`, `pipdeptree`, `uv tree`,
        //     `poetry show --tree`, `composer show --tree`, `mix deps.tree`,
        //     `swift package show-dependencies`, `dotnet list package`,
        //     `go mod graph`, `mvn`, `gradle`, `dart`/`flutter pub deps`).
        if single_cmd
            && replacement.is_none()
            && let Some(view) = format_deptree(&cmd_refs, &redacted_text, budget)
            && view.len() <= budget
            && view.len() < output.len()
            && (was_clipped || view.len() + 64 < text.len())
        {
            replacement = Some((view, ReplacementKind::Other, None));
        }
        // 2c2. Unified linter & security-scanner grouped reports (`trivy`,
        //      `gitleaks`, `checkov`, `detekt`, `oxlint`, `tflint`, `bandit`,
        //      `semgrep`, `helm lint`, `cargo deny check`/`cargo-deny check`,
        //      `dart`/`flutter analyze`, and all Wave-6 & Profile::Lint tools).
        if single_cmd
            && replacement.is_none()
            && let Some(target) = lint_kind
            && let Some((view, summary)) = format_lint(
                &run_ws.root,
                &cmd_refs,
                target,
                &redacted_text,
                shown.run.status,
                budget,
            )
            && view.len() <= budget
            && view.len() < output.len()
            && (was_clipped || view.len() + 64 < text.len())
        {
            replacement = Some((view, ReplacementKind::Lint, summary));
        }
        // 2d. Structured polyglot test runner reports across all 15 runners
        //     (`bazel test`, `rails`/`rake`/`ruby -Itest` Minitest, `zig test`,
        //     `mocha`, `pytest`, `unittest`, `go test`, `dotnet`, `mvn`, `gradle`,
        //     `swift`, `ctest`, `mix`, `deno`, `dart test`, `flutter test`).
        if single_cmd
            && replacement.is_none()
            && let Some(runner) = polyglot_test_runner(&cmd_refs)
            && let Some(poly) = justless_reports::polyglot_tests::format(
                runner,
                &redacted_text,
                "",
                Some(shown.run.status),
                budget,
            )
            && poly.text.len() <= budget
            && poly.text.len() < output.len()
            && (was_clipped || poly.text.len() + 64 < text.len())
        {
            let mut summary = shown.run.summary.clone();
            summary.kind = "tests".to_owned();
            summary.items = poly
                .items
                .iter()
                .map(justless_reports::polyglot_tests::FailureItem::to_summary_item)
                .collect();
            replacement = Some((poly.text, ReplacementKind::Other, Some(summary)));
        }
        // 2e. Universal lossless / bounded tables (`psql`, `mysql`, `duckdb`,
        //     `sqlite3`, `aws --output table`, Markdown tables).
        if replacement.is_none()
            && !justless_views::floor::prints_file(&cmd_refs)
            && redacted_text.len() <= justless_views::tableview::LIMIT
            && let Some(view) = justless_views::tableview::format(&redacted_text, budget)
            && view.len() <= budget
            && view.len() < output.len()
            && (was_clipped || view.len() + 64 < text.len())
        {
            replacement = Some((view, ReplacementKind::Other, None));
        }
        // 2f. Universal bijective / bounded CSV & TSV views (`psql --csv`,
        //     `duckdb -csv`, `sqlite3 -csv`, CSV/TSV command outputs).
        if replacement.is_none()
            && !justless_views::floor::prints_file(&cmd_refs)
            && redacted_text.len() <= justless_views::csvview::LIMIT
            && let Some(view) = justless_views::csvview::format(&redacted_text, budget)
            && view.len() <= budget
            && view.len() < output.len()
            && (was_clipped || view.len() + 64 < text.len())
        {
            replacement = Some((view, ReplacementKind::Other, None));
        }
        // 3. Structured or container/JSON/systemd/logfmt/tracing/CLF log streams via `logview`.
        if replacement.is_none()
            && (is_log_cmd
                || (!plan.strict()
                    && plan.profile.is_none()
                    && looks_like_structured_logs(&redacted_text)))
            && let Some(folded) = justless_views::logview::format(&redacted_text, "", budget)
            && folded.len() <= budget
            && folded.len() < output.len()
            && (was_clipped || folded.len() + 64 < text.len())
            && (is_log_cmd || folded.len() * 4 <= output.len() * 3)
        {
            replacement = Some((folded, ReplacementKind::Logview, None));
        }
        // 4. Traceback-heavy outputs across 12 runtimes: collapse external runtime
        //    frames while keeping 100% of workspace frames & errors verbatim with
        //    `[stdout:A-B]` links, avoiding blind head/tail clipping whenever the
        //    result fits.
        if replacement.is_none()
            && let Some(collapsed) = justless_views::stacktrace::collapse(
                &redacted_text,
                Some(&run_ws.root),
                Some("stdout"),
            )
        {
            let candidate = if collapsed.len() <= budget {
                Some(collapsed)
            } else {
                justless_state::capture::compact_floor_stream(
                    &redacted_text,
                    &run_ws.root,
                    "stdout",
                )
                .filter(|floored| floored.len() <= budget)
            };
            if let Some(candidate) = candidate
                && candidate.len() < output.len()
                && (was_clipped || candidate.len() < text.len())
            {
                replacement = Some((candidate, ReplacementKind::Other, None));
            }
        }
        if let Some((mut body, kind, new_summary)) = replacement {
            if !body.is_empty() && !body.ends_with('\n') {
                body.push('\n');
            }
            if let Some(redactor) = redactor
                && let Cow::Owned(redacted) = redactor.text(&body)
            {
                body = redacted;
            }
            if let Some(summary) = new_summary {
                shown.run.summary = summary;
            }
            text = body;
            shown.run.preview_bytes = text.len();
            shown.footer = rebuild_footer(&shown.run, text.len());
            shown.run.footer_bytes = shown.footer.len();
            shown.run.replaced = Some("stdout".to_owned());
            shown.report = true;
            replaced = true;
            match kind {
                ReplacementKind::Logview => used_logview = true,
                ReplacementKind::Lint => used_lint = true,
                ReplacementKind::Other => {}
            }
        }
    }
    if unknown_persisted && !shown.report && !is_structured_view {
        let _ = fs::remove_dir_all(&archive);
        return None;
    }
    // A window with no report gets the floor, when that alone saves enough, and is
    // otherwise left as it is.
    if plan.strict() && !shown.report {
        let _ = fs::remove_dir_all(&archive);
        if lossless_only {
            return None;
        }
        let floor = justless_state::capture::compact_floor(&redacted_text)?;
        if output.len().saturating_sub(floor.len()) < (output.len() / 4).max(512) {
            return None;
        }
        // Within this budget the stream is shown whole, so it gets the floor.
        shown = record(output.len().saturating_mul(2))?;
        archive = ws.state.join("runs").join(&shown.run.id);
        text = shown
            .previews
            .iter()
            .map(|(_, bytes)| String::from_utf8_lossy(bytes))
            .collect();
    }
    // A lint report or logview report covers both streams by design. Other reports
    // were written for stdout alone, so error lines from the interleaved stderr that
    // they left out follow them, and so do the failure lines a test report could not
    // attribute.
    let summary = &shown.run.summary;
    let errors = if shown.footer.is_empty() || summary.kind == "lint" || used_lint || used_logview {
        String::new()
    } else {
        let failures = (status != 0 && summary.items.is_empty())
            || summary.kind.is_empty()
            || summary.kind == "tests" && summary.items.is_empty();
        // Past `max_run_bytes` the archive holds no lines, so `log` could not replay
        // an error line listed there by its number.
        let archived = shown.run.stream_bytes.first().map_or(usize::MAX, |&bytes| {
            usize::try_from(bytes).unwrap_or(usize::MAX)
        });
        let whole_lines = if archived >= output.len() {
            usize::MAX
        } else {
            output[..archived]
                .iter()
                .filter(|&&byte| byte == b'\n')
                .count()
        };
        unshown_errors(
            &redacted_bytes,
            &text,
            &plan.program,
            failures,
            budget / 4,
            whole_lines,
        )
    };
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    // A report of what a `head`, `tail` or `sed -n` window kept says so, since the
    // command may have printed more.
    let note = if start_cut || end_cut {
        let chain = justless_reports::summary::short(&plan.chains(), 160);
        format!("Covers only the lines `{chain}` passed on, not the command's whole output.\n")
    } else {
        String::new()
    };
    text.insert_str(0, &note);
    text.push_str(&errors);
    text.push_str(shown.footer.trim_start_matches('\n'));
    // Previews go through the redactor once more before they are printed, so the
    // whole replacement does too.
    if let Some(redactor) = redactor
        && let Cow::Owned(redacted) = redactor.text(&text)
    {
        text = redacted;
    }
    let small = match preview {
        Some(preview) => text.len() > preview,
        None => output.len().saturating_sub(text.len()) < (output.len() / 4).max(512),
    };
    // A search with context lines is shown as blocks or not at all: any other
    // preview would hide lines the agent asked for.
    let words: Vec<&str> = plan.words.iter().map(String::as_str).collect();
    let blocks =
        justless_reports::search::prints_context(justless_shell::filters::unwrap_tool(&words));
    if shown.footer.is_empty() || small || blocks && summary.kind != "search" {
        // The agent keeps the original, so the archive adds nothing.
        let _ = fs::remove_dir_all(&archive);
        return None;
    }
    if replaced || !errors.is_empty() || !note.is_empty() || preview.is_some() {
        shown.run.footer_bytes += errors.len() + note.len();
        // Savings count against what Claude Code would have shown.
        if let Some(preview) = preview {
            shown.run.raw_bytes = preview as u64;
        }
        let _ = write_json(&archive.join("record.json"), &shown.run);
    }
    let mut updated = input["tool_response"].clone();
    let fields = updated.as_object_mut()?;
    fields.insert("stdout".into(), json!(text));
    // The rewrite replaces the whole result, so the stderr it carries is redacted
    // like stdout.
    if let Some(redactor) = redactor
        && let Some(Value::String(stderr)) = fields.get_mut("stderr")
        && let Cow::Owned(redacted) = redactor.text(stderr)
    {
        *stderr = redacted;
    }
    // The compaction covers the whole output, so it is shown inline.
    for key in [
        "persistedOutputPath",
        "persistedOutputSize",
        "stdoutHoldsOutputEnd",
    ] {
        fields.remove(key);
    }
    Some(json!({"hookSpecificOutput":{
        "hookEventName":"PostToolUse",
        "updatedToolOutput":updated
    }}))
}

/// The full output Claude Code saved for a large result. The inline `stdout` is
/// only its start, so a file that is missing, larger than this hook archives or not
/// this result's leaves the result unchanged. Claude Code cuts its copy at 64 MiB,
/// far above that size.
pub fn read_persisted(path: &str, size: &Value, stdout: &str) -> Option<Vec<u8>> {
    let path = Path::new(path);
    if !path.is_absolute()
        || path
            .components()
            .any(|component| component == Component::ParentDir)
        || path
            .parent()
            .and_then(Path::file_name)
            .is_none_or(|name| name != "tool-results")
    {
        return None;
    }
    let size = size.as_u64()?;
    let metadata = fs::symlink_metadata(path).ok()?;
    if !metadata.is_file() || size > MAX_BYTES as u64 || metadata.len() < size {
        return None;
    }
    let mut bytes = Vec::new();
    justless_core::text::open_regular(path)
        .ok()?
        .take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    let start = stdout.trim_start();
    let start = &start[..start.floor_char_boundary(start.len().min(256))];
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(4096)]);
    (!start.is_empty() && head.trim_start().starts_with(start)).then_some(bytes)
}

/// Lines of `output` that report an error, or with `failures` a failing test, and
/// do not appear in `shown`, with their original stdout line numbers, within
/// `budget` bytes. Only the first `archived` lines, those the archive holds whole,
/// are listed.
fn unshown_errors(
    output: &[u8],
    shown: &str,
    program: &str,
    failures: bool,
    budget: usize,
    archived: usize,
) -> String {
    let text = String::from_utf8_lossy(output);
    let mut lines = String::new();
    let (mut listed, mut more) = (0, 0);
    for (index, line) in text.lines().enumerate().take(archived) {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || !(reports_error(line, program) || failures && matches_failure_line(line))
            || shown.contains(trimmed)
        {
            continue;
        }
        if listed >= ERROR_LINES {
            more += 1;
            continue;
        }
        let entry = format!(
            "stdout:{}: {}\n",
            index + 1,
            justless_reports::search::clip(trimmed)
        );
        if lines.len() + entry.len() <= budget {
            lines.push_str(&entry);
            listed += 1;
        } else {
            more += 1;
        }
    }
    if listed == 0 {
        return String::new();
    }
    if more > 0 {
        lines.push_str(&format!("+{more} more\n"));
    }
    format!("Error lines not shown above:\n{lines}")
}

#[inline]
fn matches_failure_line(line: &str) -> bool {
    let Some(&first) = line.as_bytes().first() else {
        return false;
    };
    (first.is_ascii_whitespace()
        || first.is_ascii_digit()
        || matches!(first, b't' | b'a' | b'-' | b'F' | b'T' | b'f' | b'S'))
        && FAILURE_LINE.is_match(line)
}

fn reports_error(line: &str, program: &str) -> bool {
    if line
        .as_bytes()
        .first()
        .is_some_and(|&b| matches!(b, b'e' | b'f' | b'F' | b'E' | b'p' | b'n' | b'T'))
        && ERROR_LINE.is_match(line)
    {
        return true;
    }
    let Some((tool, message)) = line.split_once(": ") else {
        return false;
    };
    if tool != program && !TOOLS.contains(&tool) {
        return false;
    }
    let bytes = message.as_bytes();
    TOOL_ERRORS
        .iter()
        .any(|needle| find_ascii_icase(bytes, needle.as_bytes()).is_some())
}

/// The directory a command's relative paths start from. Claude Code's main session
/// keeps a `cd` for later commands, so its `cwd` can already be the directory the
/// command entered, while a subagent's is not.
fn entered(cwd: &Path, root: &Path, cd: &Path) -> Option<PathBuf> {
    if cd.as_os_str().is_empty() {
        return Some(cwd.to_path_buf());
    }
    match cwd.join(cd).canonicalize() {
        Ok(directory) if directory.is_dir() => directory.starts_with(root).then_some(directory),
        _ if cd.is_relative()
            && cd
                .components()
                .all(|part| matches!(part, std::path::Component::Normal(_))) =>
        {
            Some(cwd.to_path_buf())
        }
        _ => None,
    }
}

/// Strip leading assignments and execution wrappers (including `env` flags and
/// full paths) so `exclude_commands` still matches wrapped stages.
fn unwrap_for_exclusion(words: &[String]) -> &[String] {
    let mut rest = words;
    loop {
        let Some(first) = rest.first() else {
            return rest;
        };
        if assignment(first) {
            rest = &rest[1..];
            continue;
        }
        rest = match basename(first.as_str()) {
            "env" => {
                let mut i = 1;
                while let Some(arg) = rest.get(i) {
                    if arg == "--" {
                        i += 1;
                        break;
                    } else if matches!(arg.as_str(), "-u" | "--unset" | "-C" | "--chdir" | "-P") {
                        i += 2;
                    } else if arg.starts_with('-') {
                        i += 1;
                    } else {
                        break;
                    }
                }
                rest.get(i..).unwrap_or(&[])
            }
            "time" | "nohup" | "command" | "nice" | "timeout" => {
                strip_common_shell_wrapper(basename(first.as_str()), rest).unwrap_or(&[])
            }
            _ => return rest,
        };
    }
}

fn strip_leading_flags(rest: &[String], start: usize) -> &[String] {
    let mut i = start;
    while let Some(arg) = rest.get(i) {
        if arg == "--" {
            i += 1;
            break;
        } else if arg.starts_with('-') {
            i += 1;
        } else {
            break;
        }
    }
    rest.get(i..).unwrap_or(&[])
}

fn strip_common_shell_wrapper<'a>(prog: &str, rest: &'a [String]) -> Option<&'a [String]> {
    match prog {
        "time" | "nohup" => Some(&rest[1..]),
        "command" => Some(strip_leading_flags(rest, 1)),
        "nice" => Some(match rest.get(1).map(String::as_str) {
            Some("-n") => rest.get(3..).unwrap_or(&[]),
            Some(w) if w.starts_with('-') => rest.get(2..).unwrap_or(&[]),
            _ => &rest[1..],
        }),
        "timeout" => {
            let mut i = 1;
            while let Some(option) = rest.get(i).filter(|w| w.starts_with('-')) {
                if option == "--" {
                    i += 1;
                    break;
                }
                i += if matches!(option.as_str(), "-s" | "--signal" | "-k" | "--kill-after") {
                    2
                } else {
                    1
                };
            }
            Some(rest.get(i + 1..).unwrap_or(&[]))
        }
        _ => None,
    }
}

/// The supported command whose lines make up a shell command line's output.
/// Whether `exclude_commands` names the line, a command in it, or a command in a
/// pipe, after its assignments and wrappers such as `env` or `timeout`.
fn excluded(exclusions: &crate::rewrite::Exclusions, command: &str) -> bool {
    if exclusions.is_empty() {
        return false;
    }
    if exclusions.any(command).is_some() {
        return true;
    }
    let matches_stage = |words: &[String]| {
        let stripped = unwrap_for_exclusion(words);
        if stripped.is_empty() {
            return false;
        }
        let joined = shlex::try_join(stripped.iter().map(String::as_str))
            .unwrap_or_else(|_| stripped.join(" "));
        exclusions.matching(&joined).is_some()
    };
    if let Some(segments) = parse(command) {
        return segments
            .iter()
            .flatten()
            .any(|stage| matches_stage(&stage.words));
    }
    loose_stages(command)
        .iter()
        .any(|words| matches_stage(words))
}

/// What [`claude_bash`] does with a successful Bash result, judged from the command
/// line and the size of the output alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AfterRun {
    /// It replaces the result with a compaction.
    Compacts,
    /// It handles this kind of command but keeps this result whole, as it does a
    /// small read or a supported command's output within the context budget.
    KeepsWhole,
}

/// How [`claude_bash`] would treat `command` run from `cwd` in the workspace at
/// `root`, whose result was `output`, or `persisted` bytes that Claude Code saved
/// to a file, for `discover`. `None` when it leaves such a command alone at any
/// size. It applies the hook's own parsers, exclusions and size limits, with
/// paths judged from the command's text, since the files may have changed. It
/// takes `context_budget` as the threshold, so a family whose adaptive preview
/// budget is larger keeps more output whole, and it cannot tell a compaction that
/// the hook drops after the run for saving too little.
pub fn after_run(
    command: &str,
    (root, cwd): (&Path, &Path),
    exclusions: &crate::rewrite::Exclusions,
    output: &str,
    persisted: Option<u64>,
    (context_budget, outline_lines): (usize, u64),
) -> Option<AfterRun> {
    if !cwd.starts_with(root)
        || command_disables_justless(command)
        || excluded(exclusions, command)
        || has_run_marker(output)
    {
        return None;
    }
    let size = persisted.unwrap_or(output.len() as u64);
    let lines = output.matches('\n').count();
    let fits = |threshold: usize| persisted.is_none() && size <= threshold as u64;
    let verdict = |compacts: bool| {
        Some(if compacts {
            AfterRun::Compacts
        } else {
            AfterRun::KeepsWhole
        })
    };
    let mut handled = false;
    // Shown whole and at most `read_outline_lines` lines, unless minified onto
    // one or two huge lines.
    let minified = persisted.is_none() && lines <= 2 && output.len() > crate::batch::FLOOR;
    let few = persisted.is_none() && !minified && lines as u64 <= outline_lines;
    if !cfg!(windows) {
        // As the hook reads it, with the variables the line sets filled in and
        // one file standing for each glob.
        let expanded = crate::batch::as_run(command, None);
        let reads = expanded.as_deref().unwrap_or(command);
        // Only the read list reproduces a read into `cut`, so the list below
        // judges it, as the hook replaces it.
        if let Some(read) = crate::shellread::parse(reads).filter(|read| !read.cut()) {
            // Outside the workspace a `git show` blob falls back to the ordinary
            // report, and a file is shown as a read list or left alone.
            if !read.inside(root, cwd) && !read.object() {
                let reads = read.unpiped(reads);
                return read_list(reads)
                    .or_else(|| crate::batch::Batch::parse_read(reads))
                    .filter(|batch| batch.reachable(root, cwd))
                    .and_then(|_| verdict(!fits(crate::batch::FLOOR) && !few));
            }
            let small = crate::shellread::small(
                output.lines().count(),
                output.len(),
                persisted.is_none().then_some(outline_lines),
            ) && persisted.is_none();
            // A `git show` blob too small to outline gets the ordinary report.
            if !read.object() || !small {
                return verdict(!small);
            }
            handled = true;
        }
        if let Some(batch) = read_list(reads).filter(|batch| batch.reachable(root, cwd)) {
            // File reads of few lines in all stay as printed.
            let kept = few && batch.files_only();
            if !fits(crate::batch::FLOOR) && !kept {
                return verdict(true);
            }
            handled = true;
        }
    }
    let large = size > MAX_BYTES as u64 || persisted.is_none() && lines > MAX_LINES;
    if let Some(plan) = plan(command) {
        // As `entered` judges the directory, from the text alone.
        let entered = justless_graph::find::lexical(&cwd.join(&plan.cd)).starts_with(root)
            || plan.cd.is_relative()
                && plan
                    .cd
                    .components()
                    .all(|part| matches!(part, std::path::Component::Normal(_)));
        return if entered {
            verdict(!large && !fits(context_budget))
        } else {
            handled.then_some(AfterRun::KeepsWhole)
        };
    }
    if unknown_plan(command).is_some() && !large && !fits(context_budget) {
        return verdict(true);
    }
    handled.then_some(AfterRun::KeepsWhole)
}

struct Plan {
    /// Its words after assignments and wrappers such as `env` or `timeout`.
    words: Vec<String>,
    /// The original first-command words when [`loose`] collapsed `words` to a
    /// single program name, used for post-run inventory and log detection
    /// without altering the recorded run family.
    command_words: Vec<String>,
    /// The program's file name, which prefixes its own error messages.
    program: String,
    /// How lists name the run: the command label, and the filters after a pipe.
    label: String,
    /// The directories entered with `cd` before it, joined.
    cd: PathBuf,
    /// The filters its output passed through, with their words.
    filters: Vec<(Filter, String)>,
    /// The filters of each later command of the same kind in a list.
    later: Vec<Vec<(Filter, String)>>,
    /// The display profile that compacts its output.
    profile: Option<justless_shell::filters::Profile>,
    /// Whether this plan came from [`loose`] for a compound/piped line, where
    /// single-command parsers must not claim the combined output.
    mixed_loose: bool,
}

impl Plan {
    /// The full words of the underlying command, preserving subcommands and
    /// flags even when [`loose`] records the run under its program name alone.
    fn source_words(&self) -> &[String] {
        if self.command_words.is_empty() {
            &self.words
        } else {
            &self.command_words
        }
    }

    /// Whether a filter windowed or clipped the lines, as `sed -n 'A,Bp'` or
    /// `cut -c1-N` does. Such output is replaced only by a report or the floor, never
    /// by a clipped preview of the lines the agent picked.
    fn strict(&self) -> bool {
        self.filters
            .iter()
            .any(|(filter, _)| matches!(filter, Filter::Range(..) | Filter::Columns(_)))
    }

    /// The width of the narrowest `cut -c1-N`.
    fn columns(&self) -> Option<usize> {
        self.filters
            .iter()
            .filter_map(|(filter, _)| match filter {
                Filter::Columns(width) => Some(*width),
                _ => None,
            })
            .min()
    }

    /// Whether the filters may have dropped lines from the start and from the end
    /// of the output, given the `lines` shown, and whether the last command's
    /// output may end early. In a list, whose lines several commands printed, any
    /// window may have cut.
    fn cut(&self, lines: usize) -> (bool, bool, bool) {
        let Some(last) = self.later.last() else {
            let (start, end) = window(&self.filters, Some(lines));
            return (start, end, end);
        };
        let (start, end) = self
            .later
            .iter()
            .map(|chain| window(chain, None))
            .fold(window(&self.filters, None), |(a, b), (c, d)| {
                (a || c, b || d)
            });
        (start, end, window(last, None).1)
    }

    /// The filters of every command, as `head -n 40 | cat; head -5`.
    fn chains(&self) -> String {
        std::iter::once(&self.filters)
            .chain(&self.later)
            .filter(|chain| !chain.is_empty())
            .map(|chain| {
                let words: Vec<&str> = chain.iter().map(|(_, words)| words.as_str()).collect();
                words.join(" | ")
            })
            .collect::<Vec<_>>()
            .join("; ")
    }
}

/// Whether `chain` may have dropped lines from the start and from the end of its
/// input, given the `lines` it passed on when known. A window filter that passed on
/// fewer lines than its limit dropped none, when only filters that keep every line
/// follow it. Claude Code drops trailing blank lines, so a window within a few lines
/// of its limit counts as full.
fn window(chain: &[(Filter, String)], lines: Option<usize>) -> (bool, bool) {
    let (mut start, mut end) = (false, false);
    for (index, (filter, _)) in chain.iter().enumerate() {
        let counted = chain[index + 1..]
            .iter()
            .all(|(filter, _)| matches!(filter, Filter::Pass | Filter::Columns(_)));
        let reached = |limit: usize| !counted || lines.is_none_or(|lines| lines + TRIMMED >= limit);
        match *filter {
            Filter::Pass | Filter::Lines | Filter::Columns(_) => {}
            Filter::Head(limit) => end |= limit.is_none_or(reached),
            Filter::Tail(limit) => start |= limit.is_none_or(reached),
            Filter::Range(first, last_line) => {
                start |= first > 1;
                end |= last_line.is_some_and(|last_line| reached(last_line + 1 - first));
            }
        }
    }
    (start, end)
}

/// Trailing blank lines Claude Code may have dropped from a window's last lines.
const TRIMMED: usize = 3;

/// What a filter after the supported command does to its output.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Filter {
    /// Passes every line on, maybe in another order: `cat`, `sort` or `tee`.
    Pass,
    /// Selects whole lines, such as `grep` or `uniq`.
    Lines,
    /// `head`: the first lines, or with `None` the first bytes.
    Head(Option<usize>),
    /// `tail`: the last lines, or with `None` the last bytes or the lines from a
    /// numbered one.
    Tail(Option<usize>),
    /// `sed -n 'A,Bp'`: lines A through B, or through the last.
    Range(usize, Option<usize>),
    /// `cut -c1-N`: the first N characters of each line.
    Columns(usize),
}

/// The read list this hook compacts: one of reads alone, or one that mixes in
/// other pieces when no single-command report below takes the line, so
/// `echo NOTE; git diff` keeps the diff report.
pub fn read_list(command: &str) -> Option<crate::batch::Batch<'_>> {
    crate::batch::Batch::parse(command)
        .filter(|batch| batch.reads_only() || plan(command).is_none())
}

/// Find the one kind of supported command a command line runs. Its output may pass
/// through filters that keep whole lines, such as `head`, `tail` or `grep`, and in a
/// line that runs nothing else, a `sed -n 'A,Bp'` window or a `cut -c1-N`. Other
/// commands in a list may only change directory, change a setting, or print a short
/// note such as `echo` before it. Several supported commands must select the same
/// compaction, such as two searches. Anything else, including a command already
/// routed through Justless, returns `None`.
fn plan(command: &str) -> Option<Plan> {
    let segments = parse(command)?;
    let mut cd = PathBuf::new();
    #[derive(PartialEq, Eq)]
    struct PlanKind {
        profile: Option<justless_shell::filters::Profile>,
        family: String,
        extra_inv: Option<&'static str>,
        cli_view: Option<&'static str>,
        cloud_view: Option<&'static str>,
        lint: Option<&'static str>,
        poly_test: Option<&'static str>,
        deptree: bool,
        buildkit: bool,
        log_cmd: bool,
    }
    let mut found: Option<(Plan, PlanKind)> = None;
    let (mut after, mut moved) = (false, false);
    for segment in &segments {
        if segment.iter().any(|stage| {
            strip(&stage.words)
                .and_then(|words| words.first())
                .is_some_and(|program| basename(program) == "justless")
        }) {
            return None;
        }
        if let [stage] = segment.as_slice() {
            match quiet(strip(&stage.words)?) {
                Some(Quiet::Enter(directory)) => {
                    if found.is_some() {
                        moved = true;
                    } else {
                        cd.push(home(&directory)?);
                    }
                    after |= found.is_some();
                    continue;
                }
                Some(Quiet::Elsewhere) => return None,
                Some(Quiet::Note) => {
                    after |= found.is_some();
                    continue;
                }
                // A line printed after the command, such as `echo "exit=$?"` or
                // `&& echo OK || echo FAIL`, often reports how it ended, and a
                // report of the command's own lines would leave it out.
                Some(Quiet::Print) if found.is_some() => return None,
                Some(Quiet::Print) => continue,
                None => {}
            }
        }
        // Relative paths after a second `cd` start from another directory.
        if moved {
            return None;
        }
        let (first, filters) = segment.split_first()?;
        if !keeps_stdout(first) {
            return None;
        }
        let kept = filters
            .iter()
            .map(|stage| {
                let words = strip(&stage.words)?;
                let text = shlex::try_join(words.iter().map(String::as_str))
                    .unwrap_or_else(|_| words.join(" "));
                Some((filter(stage)?, text))
            })
            .collect::<Option<Vec<_>>>()?;
        let words = strip(&first.words)?;
        let refs: Vec<&str> = words.iter().map(String::as_str).collect();
        if rejected_by_display_gate(&refs) {
            return None;
        }
        let extra_inv = post_extra_inventory_kind(&refs).map(PostExtraInventory::tag);
        let cli_view = justless_views::cli_views::kind_tag(&refs);
        let cloud_view = justless_views::cloud_views::kind_tag(&refs);
        let lint = lint_target(&refs).map(LintTarget::tag);
        let poly_test =
            polyglot_test_runner(&refs).map(justless_reports::polyglot_tests::Runner::label);
        let deptree = is_deptree_command(&refs);
        let buildkit = justless_views::buildkit::is_build_command(&refs);
        let log_cmd = is_log_command(&refs);
        if !crate::agents::supported_words(&refs)
            && extra_inv.is_none()
            && cli_view.is_none()
            && cloud_view.is_none()
            && lint.is_none()
            && poly_test.is_none()
            && !deptree
            && !buildkit
            && !log_cmd
        {
            return None;
        }
        let args: Vec<OsString> = words.iter().map(OsString::from).collect();
        let kind = PlanKind {
            profile: justless_shell::filters::profile(&refs),
            family: justless_reports::summary::family(&args),
            extra_inv,
            cli_view,
            cloud_view,
            lint,
            poly_test,
            deptree,
            buildkit,
            log_cmd,
        };
        // A search whose pattern matches every line, such as `grep -rn "" file`, is
        // how an agent reads code, and a report grouped by file would show only a few
        // lines. A search with context lines qualifies only for its block report,
        // which `claude_bash` checks after the run. A listing filtered by `grep`
        // names the paths the agent asked for, which a listing report can collapse
        // into one directory count.
        let tool = justless_shell::filters::unwrap_tool(&refs);
        if justless_reports::search::matches_every_line(tool)
            || kind.profile == Some(justless_shell::filters::Profile::Listing)
                && filters.iter().any(|filter| {
                    strip(&filter.words)
                        .and_then(|words| words.first())
                        .is_some_and(|program| {
                            matches!(basename(program), "grep" | "egrep" | "fgrep" | "rg")
                        })
                })
        {
            return None;
        }
        match &mut found {
            Some((plan, first_kind)) if *first_kind != kind || plan.strict() => return None,
            Some(_)
                if kept
                    .iter()
                    .any(|(f, _)| matches!(f, Filter::Range(..) | Filter::Columns(_))) =>
            {
                return None;
            }
            Some((plan, _)) => {
                after = true;
                plan.later.push(kept);
            }
            None => {
                let mut label = justless_state::history::label(&refs);
                for filter in filters {
                    if let Some(program) = strip(&filter.words).and_then(|w| w.first()) {
                        label.push_str(" | ");
                        label.push_str(basename(program));
                    }
                }
                let profile = kind.profile;
                let plan = Plan {
                    words: words.to_vec(),
                    command_words: Vec::new(),
                    program: basename(tool.first().copied().unwrap_or("")).to_owned(),
                    label,
                    cd: cd.clone(),
                    filters: kept,
                    later: Vec::new(),
                    profile,
                    mixed_loose: false,
                };
                found = Some((plan, kind));
            }
        }
    }
    let (mut plan, _) = found?;
    if after {
        // A window of one command's lines is reported alone.
        if plan.strict() {
            return None;
        }
        plan.label.push_str("; …");
    }
    Some(plan)
}

/// A line no rule reads whose output is not file content, as [`runs`] judges it:
/// one command that no hook supports, alone on its line, or any other line, such
/// as a script fed by a here-document, a loop, a list or a pipe. Its output gets
/// the clipped preview of a run.
fn unknown_plan(command: &str) -> Option<Plan> {
    if command_disables_justless(command) {
        return None;
    }
    let (commands, alone) = runs(command)?;
    lone(command).or_else(|| loose(&commands, alone))
}

/// One command that no hook supports, alone on its line with its output reaching
/// the agent: no pipe, list or redirection of stdout, and not a program that prints
/// file content.
fn lone(command: &str) -> Option<Plan> {
    let segments = parse(command)?;
    let [segment] = segments.as_slice() else {
        return None;
    };
    let [stage] = segment.as_slice() else {
        return None;
    };
    let words = strip(&stage.words)?;
    let program = basename(words.first()?);
    let refs: Vec<&str> = words.iter().map(String::as_str).collect();
    if !keeps_stdout(stage)
        || program == "justless"
        || READERS.contains(&program)
        || quiet(words).is_some()
        || crate::agents::supported_words(&refs)
    {
        return None;
    }
    let rejected = rejected_by_display_gate(&refs);
    let drop_words = rejected && post_extra_inventory_kind(&refs).is_some();
    Some(Plan {
        words: if drop_words {
            vec!["sh".to_owned()]
        } else {
            words.to_vec()
        },
        command_words: Vec::new(),
        program: program.to_owned(),
        label: justless_state::history::label(&refs),
        cd: PathBuf::new(),
        filters: Vec::new(),
        later: Vec::new(),
        profile: None,
        mixed_loose: rejected,
    })
}

/// A plan for a line [`runs`] reads, when no command that starts a pipeline on it
/// is one a hook supports or a search or listing: such a command's lines are left
/// to the rules above,
/// which pass them through when a report or a preview would hide lines the agent
/// asked to see. The run is recorded under its first command's program alone, so
/// no report made for one command's lines is applied to a line that mixes several.
fn loose(commands: &Commands, alone: bool) -> Option<Plan> {
    let mut first = None;
    for (words, piped) in commands {
        if stage_disables_justless(words) {
            return None;
        }
        let words = strip(words).unwrap_or(words);
        let refs: Vec<&str> = words.iter().map(String::as_str).collect();
        // A command routed for its preview alone has no report that would hide
        // lines, so a line that mixes it with others keeps the clipped preview.
        let known = refs
            .first()
            .is_some_and(|word| SEARCHERS.contains(&basename(word)))
            || crate::agents::supported_words(&refs) && !justless_shell::known::listed(&refs);
        if !piped && known {
            return None;
        }
        first = first.or(Some(words));
    }
    let words = first?;
    let program = basename(words.first()?).to_owned();
    let refs: Vec<&str> = words.iter().map(String::as_str).collect();
    let mut label = justless_state::history::label(&refs);
    if !alone {
        label.push_str("; …");
    }
    // A program some report is made for, such as a linter, test runner, or
    // scanner printing a machine format, is recorded as `sh`, which selects none.
    let prog_slice = [program.as_str()];
    let reported = justless_shell::filters::Selection::for_run(&[OsString::from(&program)], &[])
        .map_or(true, |selection| selection.profile.is_some())
        || justless_reports::lint::known_tool_for_words(&prog_slice).is_some()
        || justless_reports::lint::Tool::from_name(&program).is_some()
        || justless_reports::polyglot_tests::runner_for_words(&prog_slice).is_some()
        || justless_views::cli_views::kind_tag(&prog_slice).is_some()
        || justless_views::cloud_views::kind_tag(&prog_slice).is_some()
        || justless_views::deptree::is_supported(&prog_slice)
        || post_extra_inventory_kind(&prog_slice).is_some()
        || justless_views::buildkit::is_build_command(&prog_slice);
    let recorded = if reported { "sh" } else { program.as_str() };
    Some(Plan {
        words: vec![recorded.to_owned()],
        command_words: if commands.len() == 1 {
            words.to_vec()
        } else {
            Vec::new()
        },
        program,
        label,
        cd: PathBuf::new(),
        filters: Vec::new(),
        later: Vec::new(),
        profile: None,
        mixed_loose: !alone,
    })
}

/// The words of each command on a line, and whether it follows a pipe.
type Commands = Vec<(Vec<String>, bool)>;

/// The commands on a line that print a result of their own, each with whether it
/// follows a pipe, and whether the line is one command alone, read from the text
/// so that loops, here-documents, substitutions and comments are no obstacle.
/// `None` when the line may print file content: a reader such as `cat`, `sed`,
/// `git`, `diff` or the `read` of a loop appears as a word anywhere outside single
/// quotes, other than a line filter right after a pipe, as in
/// `python3 report.py | tail -40`. Text in single quotes and the body of a
/// here-document are a program's own input and are not read, except that a shell
/// given its commands with `-c`, and `eval`, run text this cannot see, so such a
/// line is `None`. `None` too when the line runs `justless` or nothing but notes
/// such as `echo`.
enum ShellPiece {
    Word(String),
    Pipe,
    /// Any other operator, or the start of a substitution: a command follows.
    Break,
    /// A redirection, whose next word is a file or descriptor.
    Target,
}

/// Tokenize a shell command line loosely, stripping here-document bodies,
/// comments and single-quoted opaque literals so loops, subshells, `if`
/// blocks and substitutions still yield their command words.
fn shell_pieces(command: &str) -> Option<Vec<ShellPiece>> {
    if command.len() > 64 * 1024 {
        return None;
    }
    // Drop the body of each here-document (zero-alloc borrow when no `<<`).
    let text: Cow<'_, str> = if command.contains("<<") {
        let mut stripped = String::with_capacity(command.len());
        let mut body: Option<(String, bool)> = None;
        for line in command.split_inclusive('\n') {
            if let Some((end, tabs)) = &body {
                let mut last = line.trim_end_matches('\n');
                if *tabs {
                    last = last.trim_start_matches('\t');
                }
                if last == end {
                    body = None;
                }
                continue;
            }
            stripped.push_str(line);
            let marker = line.find("<<").filter(|&at| !line[at..].starts_with("<<<"));
            if let Some(at) = marker {
                let rest = &line[at + 2..];
                let tabs = rest.starts_with('-');
                let end: String = rest
                    .trim_start_matches('-')
                    .trim_start()
                    .trim_start_matches(['\'', '"', '\\'])
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect();
                if !end.is_empty() {
                    body = Some((end, tabs));
                }
            }
        }
        Cow::Owned(stripped)
    } else {
        Cow::Borrowed(command)
    };
    let mut pieces = Vec::new();
    let mut word = String::new();
    let mut double = false;
    let mut chars = text.chars().peekable();
    fn flush(pieces: &mut Vec<ShellPiece>, word: &mut String) {
        if !word.is_empty() {
            pieces.push(ShellPiece::Word(std::mem::take(word)));
        }
    }
    while let Some(c) = chars.next() {
        match c {
            '\'' if !double => {
                // Opaque text, which still makes a word. Preserve the literal value
                // only when finishing a `JUSTLESS_DISABLE=` assignment so `'0'` and
                // `''` do not falsely trigger the kill switch.
                let mut quoted = String::new();
                let keep_value = word == "JUSTLESS_DISABLE=";
                for c in chars.by_ref() {
                    if c == '\'' {
                        break;
                    }
                    if keep_value && quoted.len() < 16 {
                        quoted.push(c);
                    }
                }
                if keep_value {
                    word.push_str(&quoted);
                } else {
                    word.push('\0');
                }
            }
            '"' => double = !double,
            '\\' => {
                if let Some(next) = chars.next().filter(|next| *next != '\n') {
                    word.push(next);
                }
            }
            '$' if chars.peek() == Some(&'(') => {
                chars.next();
                flush(&mut pieces, &mut word);
                pieces.push(ShellPiece::Break);
            }
            '`' => {
                flush(&mut pieces, &mut word);
                pieces.push(ShellPiece::Break);
            }
            '\n' if !double => {
                flush(&mut pieces, &mut word);
                pieces.push(ShellPiece::Break);
            }
            c if c.is_whitespace() => flush(&mut pieces, &mut word),
            c if double => word.push(c),
            '#' if word.is_empty() => {
                while chars.peek().is_some_and(|next| *next != '\n') {
                    chars.next();
                }
            }
            ';' | '&' | '(' | ')' => {
                flush(&mut pieces, &mut word);
                pieces.push(ShellPiece::Break);
            }
            '|' => {
                flush(&mut pieces, &mut word);
                if chars.peek() == Some(&'|') {
                    chars.next();
                    pieces.push(ShellPiece::Break);
                } else {
                    if chars.peek() == Some(&'&') {
                        chars.next();
                    }
                    pieces.push(ShellPiece::Pipe);
                }
            }
            '<' | '>' => {
                // A descriptor before the operator is part of it.
                if word.bytes().all(|b| b.is_ascii_digit()) {
                    word.clear();
                }
                flush(&mut pieces, &mut word);
                while chars
                    .peek()
                    .is_some_and(|next| matches!(next, '<' | '>' | '&' | '|' | '-'))
                {
                    chars.next();
                }
                pieces.push(ShellPiece::Target);
            }
            c => word.push(c),
        }
    }
    flush(&mut pieces, &mut word);
    Some(pieces)
}

/// Extract every command stage (including leading assignments and `export`)
/// from a shell line that [`parse`] rejected (comments, subshells, `if`
/// blocks, `$(...)`, here-documents).
fn loose_stages(command: &str) -> Vec<Vec<String>> {
    let Some(pieces) = shell_pieces(command) else {
        return Vec::new();
    };
    let mut stages: Vec<Vec<String>> = Vec::new();
    let (mut starts, mut target, mut collecting) = (true, false, false);
    for piece in pieces {
        let word = match piece {
            ShellPiece::Word(word) => word,
            ShellPiece::Target => {
                target = true;
                continue;
            }
            ShellPiece::Pipe | ShellPiece::Break => {
                (starts, target, collecting) = (true, false, false);
                continue;
            }
        };
        if std::mem::take(&mut target) {
            continue;
        }
        if !starts {
            if collecting && let Some(words) = stages.last_mut() {
                words.push(word);
            }
            continue;
        }
        let name = basename(&word);
        if KEYWORDS.contains(&name) && name != "time" {
            starts = BEFORE_A_COMMAND.contains(&name);
            collecting = false;
            continue;
        }
        starts = false;
        stages.push(vec![word]);
        collecting = true;
    }
    stages
}

fn runs(command: &str) -> Option<(Commands, bool)> {
    let pieces = shell_pieces(command)?;

    let mut commands: Commands = Vec::new();
    let mut compound = false;
    // Whether the next word starts a command, follows a pipe, names a
    // redirection's target, or belongs to the last command found.
    let (mut starts, mut piped, mut target, mut collecting) = (true, false, false, false);
    // The word before this one.
    let mut shell = String::new();
    for piece in pieces {
        let word = match piece {
            ShellPiece::Word(word) => word,
            ShellPiece::Target => {
                target = true;
                continue;
            }
            ShellPiece::Pipe | ShellPiece::Break => {
                piped = matches!(piece, ShellPiece::Pipe);
                (starts, target, collecting, compound) = (true, false, false, true);
                continue;
            }
        };
        if std::mem::take(&mut target) {
            continue;
        }
        let name = basename(&word);
        let reader = READERS.contains(&name) && !matches!(name, "echo" | "printf")
            || matches!(name, "read" | "diff" | "justless" | "eval");
        if reader && !(starts && piped && LINE_FILTERS.contains(&name)) {
            return None;
        }
        // A shell told its commands in a word, as in `bash -c '…'`.
        let told = word.starts_with('-') && !word.starts_with("--") && word.ends_with('c');
        if told && SHELLS.contains(&basename(&shell)) {
            return None;
        }
        shell.clone_from(&word);
        if !starts {
            if collecting && let Some((words, _)) = commands.last_mut() {
                words.push(word);
            }
            continue;
        }
        if assignment(&word) {
            continue;
        }
        starts = false;
        if KEYWORDS.contains(&name) {
            starts = BEFORE_A_COMMAND.contains(&name);
            compound = true;
        } else if !SILENT.contains(&name) {
            commands.push((vec![word], piped));
            collecting = true;
        }
    }
    let alone = commands.len() == 1 && !compound;
    (!commands.is_empty()).then_some((commands, alone))
}

use justless_core::view_util::{
    has_blocked_flag, program_name as basename, skip_global_flags, strip_ansi_cow,
};
use justless_reports::inventory::{ExtraInventory, extra_inventory_kind, format_extra_inventory};

const HELM_GLOBAL_VALUE_FLAGS: &[&str] = &[
    "-n",
    "--namespace",
    "--kube-context",
    "--kubeconfig",
    "--kube-apiserver",
    "--kube-as-user",
    "--kube-as-group",
    "--kube-ca-file",
    "--kube-tls-server-name",
    "--kube-token",
    "--registry-config",
    "--repository-config",
    "--repository-cache",
    "--burst-limit",
    "--qps",
];

const HELM_GLOBAL_BOOL_FLAGS: &[&str] = &["--kube-insecure-skip-tls-verify"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PostExtraInventory<'a> {
    Inventory(ExtraInventory<'a>),
    HelmDiff,
}

impl PostExtraInventory<'_> {
    fn tag(self) -> &'static str {
        match self {
            Self::Inventory(kind) => kind.tag(),
            Self::HelmDiff => "helm_diff",
        }
    }
}

fn is_helm_diff_command(words: &[&str]) -> bool {
    let Some(unwrapped) = justless_shell::wrappers::hook_effective_slice(words) else {
        return false;
    };
    let tool = justless_shell::filters::unwrap_tool(unwrapped);
    let Some((&program, args)) = tool.split_first() else {
        return false;
    };
    if basename(program) != "helm" || has_blocked_flag(args, &["--debug"], false) {
        return false;
    }
    let rest = skip_global_flags(args, HELM_GLOBAL_VALUE_FLAGS, HELM_GLOBAL_BOOL_FLAGS);
    let [
        "diff",
        "upgrade" | "release" | "revision" | "rollback",
        tail @ ..,
    ] = rest
    else {
        return false;
    };
    !has_blocked_flag(
        tail,
        &[
            "-o",
            "--output",
            "--json",
            "--yaml",
            "--template",
            "-h",
            "--help",
            "--debug",
        ],
        true,
    )
}

fn post_extra_inventory_kind<'a>(words: &'a [&'a str]) -> Option<PostExtraInventory<'a>> {
    if let Some(kind) = extra_inventory_kind(words) {
        return Some(PostExtraInventory::Inventory(kind));
    }
    is_helm_diff_command(words).then_some(PostExtraInventory::HelmDiff)
}

fn format_post_extra_inventory(
    kind: PostExtraInventory<'_>,
    text: &str,
    max_bytes: usize,
) -> Option<String> {
    match kind {
        PostExtraInventory::Inventory(kind) => format_extra_inventory(kind, text, max_bytes),
        PostExtraInventory::HelmDiff => justless_reports::inventory::helm_diff(text, max_bytes),
    }
}

/// Normalize a command through shell wrappers and safe leading `dart`/`flutter`
/// display flags, returning `[base, subcommand, ...]` if it invokes `dart` or
/// `flutter`.
fn normalized_dart_flutter(words: &[&str]) -> Option<Vec<String>> {
    let owned = justless_shell::wrappers::effective(words);
    let refs: Vec<&str> = match &owned {
        Some(w) => w.iter().map(String::as_str).collect(),
        None => words.to_vec(),
    };
    let tool = justless_shell::filters::unwrap_tool(&refs);
    let (&program, mut args) = tool.split_first()?;
    let base = basename(program);
    if !matches!(base, "dart" | "flutter") {
        return None;
    }
    args = skip_global_flags(
        args,
        &["-C", "--directory"],
        &[
            "--no-color",
            "--color",
            "--suppress-analytics",
            "--disable-analytics",
            "--no-version-check",
            "-v",
            "--verbose",
        ],
    );
    let mut out = Vec::with_capacity(args.len() + 1);
    out.push(base.to_owned());
    out.extend(args.iter().map(|s| (*s).to_owned()));
    Some(out)
}

/// Display-oriented linter or security scanner eligible for grouped post-run
/// lint compaction, delegating directly to `lint::known_tool_for_words` and
/// `filters::profile == Some(Profile::Lint)` while also unwrapping safe leading
/// `dart`/`flutter` display flags before `analyze`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LintTarget {
    Tool(justless_reports::lint::Tool),
    ProfileLint,
}

impl LintTarget {
    const fn tag(self) -> &'static str {
        match self {
            Self::Tool(tool) => tool.name(),
            Self::ProfileLint => "profile-lint",
        }
    }
}

fn lint_target(words: &[&str]) -> Option<LintTarget> {
    if let Some(tool) = justless_reports::lint::known_tool_for_words(words) {
        return Some(LintTarget::Tool(tool));
    }
    if is_dart_analyze(words) {
        return Some(LintTarget::Tool(justless_reports::lint::Tool::DartAnalyze));
    }
    if justless_shell::filters::profile(words) == Some(justless_shell::filters::Profile::Lint) {
        return Some(LintTarget::ProfileLint);
    }
    None
}

/// Whether `words` runs display-oriented `dart analyze` or `flutter analyze`
/// with optional safe leading display flags (such as `flutter --no-color analyze`).
fn is_dart_analyze(words: &[&str]) -> bool {
    let Some(norm) = normalized_dart_flutter(words) else {
        return false;
    };
    let refs: Vec<&str> = norm.iter().map(String::as_str).collect();
    let [_, "analyze", tail @ ..] = refs.as_slice() else {
        return false;
    };
    !justless_core::view_util::has_non_human_lint_flag(tail, true)
}

/// Polyglot test runner recognition for `postroute`, also unwrapping safe
/// leading `dart` / `flutter` display flags before `test`.
fn polyglot_test_runner(words: &[&str]) -> Option<justless_reports::polyglot_tests::Runner> {
    if let Some(runner) = justless_reports::polyglot_tests::runner_for_words(words) {
        return Some(runner);
    }
    let norm = normalized_dart_flutter(words)?;
    let refs: Vec<&str> = norm.iter().map(String::as_str).collect();
    (refs.get(1) == Some(&"test"))
        .then(|| justless_reports::polyglot_tests::runner_for_words(&refs))
        .flatten()
}

fn is_deptree_command(words: &[&str]) -> bool {
    if let Some(norm) = normalized_dart_flutter(words) {
        let refs: Vec<&str> = norm.iter().map(String::as_str).collect();
        return justless_views::deptree::is_supported(&refs);
    }
    justless_views::deptree::is_supported(words)
}

/// Whether `words` invokes a command behind an unsafe/rejected wrapper form
/// (e.g. `volta run --env ...`, `mise exec python@3.12 -- ...`, `asdf exec /path`)
/// or with a machine-format, watch, mutating, listing, or non-executing flag
/// that the structured display gates explicitly reject (such as
/// `pytest --json-report`, `dotnet test --logger:trx`, `swift test --xunit-output`,
/// `go test -list`, `cargo tree --prefix=none`, `kubectl events -o json`/`-w`/
/// `--no-headers`, `kubectl get events -Aw`/`--json`/`--yaml`, `cargo audit fix`/
/// `fetch`/`-fCargo.lock`, `cargo deny`/`cargo-deny check -fjson`/`--format json`,
/// or `gh pr|issue|run list|ls` with `-q.x`/`-t{{.}}`/`-w`/`--json`).
fn rejected_by_display_gate(words: &[&str]) -> bool {
    let Some(unwrapped) = justless_shell::wrappers::hook_effective_slice(words) else {
        return true;
    };
    let tool = justless_shell::filters::unwrap_tool(unwrapped);
    let is_polyglot_head = matches!(
        tool,
        ["pytest" | "py.test", ..]
            | ["python" | "python3" | "py", "-m", "pytest", ..]
            | ["go" | "dotnet" | "swift", "test", ..]
    );
    if is_polyglot_head && polyglot_test_runner(unwrapped).is_none() {
        return true;
    }
    if matches!(
        tool,
        ["cargo", rest @ ..] if matches!(justless_shell::filters::cargo_args(rest), ["tree", ..])
    ) && !is_deptree_command(unwrapped)
    {
        return true;
    }
    let is_container_build_head = matches!(
        tool,
        ["docker" | "podman", "build", ..]
            | ["docker" | "podman", "image", "build", ..]
            | ["docker" | "podman", "buildx", "build" | "bake", ..]
            | ["docker" | "podman", "compose", "build", ..]
            | ["docker-compose" | "podman-compose", "build", ..]
    );
    if is_container_build_head && !justless_views::buildkit::is_build_command(unwrapped) {
        return true;
    }
    if let Some((&program, args)) = tool.split_first() {
        match basename(program) {
            "kubectl" | "oc" => {
                let kargs = skip_global_flags(
                    args,
                    justless_core::view_util::KUBECTL_VALUE_FLAGS,
                    &["--insecure-skip-tls-verify"],
                );
                if matches!(
                    kargs,
                    ["events", ..] | ["get", "ev" | "event" | "events", ..]
                ) && !justless_shell::known::is_kubectl_events_display_args(kargs)
                {
                    return true;
                }
            }
            "cargo" => match justless_shell::filters::cargo_args(args) {
                ["audit", ..] if !justless_shell::known::is_cargo_audit_display_args(args) => {
                    return true;
                }
                ["deny", ..]
                    if justless_shell::filters::profile(unwrapped)
                        != Some(justless_shell::filters::Profile::Lint) =>
                {
                    return true;
                }
                _ => {}
            },
            "cargo-deny"
                if justless_shell::filters::profile(unwrapped)
                    != Some(justless_shell::filters::Profile::Lint) =>
            {
                return true;
            }
            "gh" => {
                let gh_args = skip_global_flags(args, &["-R", "--repo", "--hostname"], &[]);
                if matches!(gh_args, ["pr" | "issue" | "run", "list" | "ls", ..])
                    && !justless_shell::known::is_gh_list_display_args(gh_args)
                {
                    return true;
                }
            }
            "helm" => {
                let hargs = skip_global_flags(
                    args,
                    HELM_GLOBAL_VALUE_FLAGS,
                    &["--kube-insecure-skip-tls-verify", "--debug"],
                );
                if matches!(
                    hargs,
                    ["diff", "upgrade" | "release" | "revision" | "rollback", ..]
                ) && !is_helm_diff_command(unwrapped)
                {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

fn format_deptree(words: &[&str], text: &str, budget: usize) -> Option<String> {
    if let Some(norm) = normalized_dart_flutter(words) {
        let refs: Vec<&str> = norm.iter().map(String::as_str).collect();
        return justless_views::deptree::format_words(&refs, text, budget);
    }
    justless_views::deptree::format_words(words, text, budget)
}

/// Recognize display-oriented `dart`/`flutter` `analyze`, `test`, and `pub deps`
/// commands for unit assertions.
#[cfg(test)]
fn dart_flutter_kind(words: &[&str]) -> Option<&'static str> {
    if is_dart_analyze(words) {
        return Some("dart-analyze");
    }
    if polyglot_test_runner(words) == Some(justless_reports::polyglot_tests::Runner::DartTest) {
        return Some("dart-test");
    }
    let norm = normalized_dart_flutter(words)?;
    let refs: Vec<&str> = norm.iter().map(String::as_str).collect();
    justless_views::deptree::is_supported(&refs).then_some("pub-deps")
}

fn format_lint(
    root: &Path,
    words: &[&str],
    target: LintTarget,
    text: &str,
    status: i32,
    budget: usize,
) -> Option<(String, Option<justless_reports::summary::Summary>)> {
    let label = if let Some(norm) = normalized_dart_flutter(words)
        && norm.get(1).map(String::as_str) == Some("analyze")
    {
        format!("{} analyze", norm[0])
    } else {
        justless_shell::filters::tool_label_words(words)
    };
    let mut lint = match target {
        LintTarget::Tool(tool) => justless_reports::lint::Lint::for_tool(root, tool),
        LintTarget::ProfileLint => {
            let hint = justless_reports::lint::Tool::from_name(&label).or_else(|| {
                label
                    .split_once(' ')
                    .and_then(|(prog, _)| justless_reports::lint::Tool::from_name(prog))
            });
            match hint {
                Some(tool) => justless_reports::lint::Lint::for_tool(root, tool),
                None => justless_reports::lint::Lint::new(root),
            }
        }
    };
    for (index, raw) in text.lines().enumerate() {
        let cleaned = strip_ansi_cow(raw);
        lint.observe(&cleaned, index + 1, justless_state::capture::Stream::Stdout);
    }
    if status == 0
        && let Some(clean) = lint.clean(&label)
    {
        return Some((clean, None));
    }
    lint.finish(&label, budget, None)
        .map(|(report, summary)| (report, Some(summary)))
}

/// Whether `words` runs a container, Kubernetes, systemd or cloud log stream
/// command eligible for `justless_views::logview::format` post-run compaction.
fn is_log_command(words: &[&str]) -> bool {
    let tool = justless_shell::filters::unwrap_tool(words);
    let Some((&program, args)) = tool.split_first() else {
        return false;
    };
    if args
        .iter()
        .any(|&a| matches!(a, "-h" | "--help" | "--version"))
    {
        return false;
    }
    let compose_logs = |rest: &[&str]| {
        let rest = skip_global_flags(
            rest,
            &[
                "-f",
                "--file",
                "-p",
                "--project-name",
                "--env-file",
                "--project-directory",
                "--profile",
                "--ansi",
            ],
            &["--compatibility"],
        );
        matches!(rest, ["logs", ..])
    };
    match basename(program) {
        "docker" | "podman" => {
            let args = skip_global_flags(
                args,
                &["-H", "--host", "--context", "-c", "--config"],
                &["-D", "--debug"],
            );
            match args {
                ["logs", ..] | ["container", "logs", ..] => true,
                ["compose", rest @ ..] => compose_logs(rest),
                _ => false,
            }
        }
        "docker-compose" | "podman-compose" => compose_logs(args),
        "kubectl" | "oc" => {
            let args = skip_global_flags(
                args,
                justless_core::view_util::KUBECTL_VALUE_FLAGS,
                &["--insecure-skip-tls-verify"],
            );
            matches!(args, ["logs", ..])
        }
        "journalctl" => {
            let mut iter = args.iter();
            while let Some(&arg) = iter.next() {
                let format = match arg {
                    "-o" | "--output" => iter.next().copied(),
                    _ => arg
                        .strip_prefix("--output=")
                        .or_else(|| arg.strip_prefix("-o").filter(|v| !v.is_empty())),
                };
                if format.is_some_and(|v| v.starts_with("json") || v == "export") {
                    return false;
                }
            }
            true
        }
        "stern" | "kubetail" => true,
        "pm2" | "heroku" | "fly" | "flyctl" | "railway" => matches!(args, ["logs", ..]),
        "aws" => {
            let args = skip_global_flags(args, &["--profile", "--region", "--endpoint-url"], &[]);
            matches!(args, ["logs", "tail", ..])
                && !args.windows(2).any(|w| {
                    matches!(w[0], "--format" | "--output") && w[1].eq_ignore_ascii_case("json")
                })
                && !args.iter().any(|a| {
                    a.eq_ignore_ascii_case("--format=json")
                        || a.eq_ignore_ascii_case("--output=json")
                })
        }
        _ => false,
    }
}

#[inline]
fn is_structured_log_line(trimmed: &str) -> bool {
    let Some(&first) = trimmed.as_bytes().first() else {
        return false;
    };
    matches!(
        first,
        b'[' | b'0'
            ..=b'9'
                | b'A'
                | b'C'
                | b'D'
                | b'E'
                | b'F'
                | b'I'
                | b'J'
                | b'M'
                | b'N'
                | b'O'
                | b'S'
                | b'T'
                | b'W'
                | b'l'
                | b's'
                | b't'
    ) && STRUCTURED_LOG_LINE.is_match(trimmed)
}

#[inline]
fn is_clf_access_log_line(trimmed: &str) -> bool {
    trimmed.contains(" [") && trimmed.contains("] \"") && CLF_ACCESS_LOG.is_match(trimmed)
}

/// Recognize `logfmt` lines even when the first field is a service/component
/// key rather than `ts=`/`level=` (e.g. `component=api level=info msg="ok"`).
fn is_logfmt_line(trimmed: &str) -> bool {
    if !trimmed.contains('=') || trimmed.starts_with('{') {
        return false;
    }
    let (mut has_meta, mut has_payload, mut kv_count) = (false, false, 0usize);
    for tok in trimmed.split_ascii_whitespace() {
        let Some((k, v)) = tok.split_once('=') else {
            continue;
        };
        if k.is_empty()
            || v.is_empty()
            || !k
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        {
            continue;
        }
        kv_count += 1;
        if matches!(
            k,
            "ts" | "time" | "timestamp" | "level" | "lvl" | "severity"
        ) {
            has_meta = true;
        } else if matches!(
            k,
            "msg" | "message" | "err" | "error" | "status" | "method" | "path"
        ) {
            has_payload = true;
        }
    }
    kv_count >= 2 && has_meta && has_payload
}

/// Whether `text` is predominantly structured multi-line log output (timestamps,
/// syslog/klog headers, container/compose prefixes, log-level prefixes,
/// `logfmt`, Rust `tracing`/Python `uvicorn`/`structlog`, CLF/Combined HTTP
/// access logs, or structured JSON log records), suitable for
/// `justless_views::logview::format`.
fn looks_like_structured_logs(text: &str) -> bool {
    let mut non_empty = 0usize;
    let mut structured = 0usize;
    let is_json_log = |trimmed: &str| {
        trimmed.starts_with('{')
            && trimmed.ends_with('}')
            && [
                "\"level\"",
                "\"severity\"",
                "\"lvl\"",
                "\"msg\"",
                "\"message\"",
                "\"timestamp\"",
                "\"ts\"",
                "\"time\"",
            ]
            .iter()
            .any(|key| trimmed.contains(key))
    };
    for raw in text.lines() {
        let cleaned = if raw.contains('\x1b') {
            justless_state::capture::ANSI.replace_all(raw, "")
        } else {
            Cow::Borrowed(raw)
        };
        let trimmed = cleaned.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("diff --git ") || trimmed.starts_with("@@ -") {
            return false;
        }
        non_empty += 1;
        let matched = is_json_log(trimmed)
            || is_structured_log_line(trimmed)
            || is_clf_access_log_line(trimmed)
            || is_logfmt_line(trimmed)
            || (trimmed.contains('|')
                && COMPOSE_LOG_LINE.captures(trimmed).is_some_and(|caps| {
                    let body = caps.get(1).map_or("", |m| m.as_str()).trim();
                    is_json_log(body)
                        || is_structured_log_line(body)
                        || is_clf_access_log_line(body)
                        || is_logfmt_line(body)
                        || body.contains("HTTP/")
                        || ["GET ", "POST ", "PUT ", "DELETE ", "PATCH "]
                            .iter()
                            .any(|m| body.contains(m))
                }));
        if matched {
            structured += 1;
        }
        if non_empty >= 200 {
            break;
        }
    }
    non_empty >= 8 && structured * 2 >= non_empty
}

/// Rebuild the agent run marker footer after replacing the preview body on a
/// complete (untruncated) archive, keeping `preview_bytes + footer_bytes` exact
/// for `record.json` and `stats`.
fn rebuild_footer(run: &justless_state::capture::Run, preview_bytes: usize) -> String {
    let secrets = run.redaction.as_ref().map_or(0, |found| found.count);
    let redacted = match secrets {
        0 => String::new(),
        1 => " · 1 secret redacted".to_owned(),
        n => format!(" · {n} secrets redacted"),
    };
    let exit = if run.status == 0 {
        String::new()
    } else {
        format!(" · exit {}", run.status)
    };
    format!(
        "[justless {} · {} of {} shown{redacted}{exit}]\n",
        run.id,
        justless_state::history::human_bytes(preview_bytes as u64),
        justless_state::history::human_bytes(run.raw_bytes),
    )
}

/// A command in a list whose output needs no compaction.
enum Quiet {
    /// A plain `cd DIR`.
    Enter(String),
    /// A command that prints nothing, such as `set -e` or `true`.
    Note,
    /// A short note, such as `echo` or `pwd`.
    Print,
    /// A change of directory this line does not name, such as a bare `cd` or `cd -`.
    Elsewhere,
}

fn quiet(words: &[String]) -> Option<Quiet> {
    let Some((program, rest)) = words.split_first() else {
        return Some(Quiet::Note);
    };
    match program.as_str() {
        "cd" => Some(match rest {
            [directory]
                if !directory.is_empty()
                    && !directory.starts_with('-')
                    && !directory.contains('$') =>
            {
                Quiet::Enter(directory.clone())
            }
            _ => Quiet::Elsewhere,
        }),
        "echo" | "printf" | "pwd" => Some(Quiet::Print),
        "true" | ":" | "set" | "export" | "unset" | "sleep" => Some(Quiet::Note),
        _ => None,
    }
}

/// A `cd` operand with a leading `~` or `~/` taken from `HOME`, as the shell
/// expands it. Another user's home, such as `~alice`, is not resolved.
fn home(directory: &str) -> Option<PathBuf> {
    let Some(rest) = directory.strip_prefix('~') else {
        return Some(PathBuf::from(directory));
    };
    if !rest.is_empty() && !rest.starts_with('/') {
        return None;
    }
    let home = PathBuf::from(std::env::var_os("HOME")?);
    Some(home.join(rest.trim_start_matches('/')))
}

fn disables_justless_assignment(word: &str) -> bool {
    word.strip_prefix("JUSTLESS_DISABLE=")
        .is_some_and(|value| !value.is_empty() && value != "0")
}

fn stage_disables_justless(words: &[String]) -> bool {
    let mut rest = words;
    loop {
        let Some(first) = rest.first() else {
            return false;
        };
        if disables_justless_assignment(first) {
            return true;
        }
        if assignment(first) {
            rest = &rest[1..];
            continue;
        }
        rest = match basename(first.as_str()) {
            "env" => {
                let mut i = 1;
                while let Some(arg) = rest.get(i) {
                    if arg == "--" {
                        i += 1;
                        break;
                    } else if matches!(arg.as_str(), "-S" | "--split-string") {
                        if let Some(spec) = rest.get(i + 1)
                            && let Some(expanded) = shlex::split(spec)
                            && stage_disables_justless(&expanded)
                        {
                            return true;
                        }
                        i += 2;
                    } else if let Some(spec) = arg.strip_prefix("--split-string=") {
                        if let Some(expanded) = shlex::split(spec)
                            && stage_disables_justless(&expanded)
                        {
                            return true;
                        }
                        i += 1;
                    } else if matches!(arg.as_str(), "-u" | "--unset" | "-C" | "--chdir" | "-P") {
                        i += 2;
                    } else if arg.starts_with('-') {
                        i += 1;
                    } else {
                        break;
                    }
                }
                rest.get(i..).unwrap_or(&[])
            }
            "export" | "declare" | "typeset" => {
                return strip_leading_flags(rest, 1)
                    .iter()
                    .any(|arg| disables_justless_assignment(arg));
            }
            prog => {
                let Some(next) = strip_common_shell_wrapper(prog, rest) else {
                    return false;
                };
                next
            }
        };
    }
}

fn command_disables_justless(command: &str) -> bool {
    if let Some(segments) = parse(command) {
        return segments
            .iter()
            .flatten()
            .any(|stage| stage_disables_justless(&stage.words));
    }
    loose_stages(command)
        .iter()
        .any(|words| stage_disables_justless(words))
        || runs(command).is_some_and(|(commands, _)| {
            commands
                .iter()
                .any(|(words, _)| stage_disables_justless(words))
        })
}

/// Skip leading assignments and wrappers that run the next word unchanged.
fn strip(words: &[String]) -> Option<&[String]> {
    let mut rest = words;
    loop {
        let Some(first) = rest.first() else {
            return Some(rest);
        };
        if disables_justless_assignment(first) {
            return None;
        }
        rest = match first.as_str() {
            word if assignment(word) => &rest[1..],
            "env" => {
                let after = &rest[1..];
                if after.first().is_some_and(|w| w.starts_with('-')) {
                    return None;
                }
                after
            }
            "time" | "nohup" => &rest[1..],
            "command" if rest.get(1).is_some_and(|w| !w.starts_with('-')) => &rest[1..],
            "nice" => match rest.get(1).map(String::as_str) {
                Some("-n") => rest.get(3..)?,
                Some(w) if w.starts_with('-') => &rest[2..],
                _ => &rest[1..],
            },
            "timeout" => {
                let mut i = 1;
                while let Some(option) = rest.get(i).filter(|w| w.starts_with('-')) {
                    i += if matches!(option.as_str(), "-s" | "--signal" | "-k" | "--kill-after") {
                        2
                    } else {
                        1
                    };
                }
                // The duration.
                rest.get(i)
                    .filter(|w| w.starts_with(|c: char| c.is_ascii_digit()))?;
                &rest[i + 1..]
            }
            _ => return Some(rest),
        };
    }
}

use justless_shell::wrappers::assignment;

/// Redirections that leave the command's output in Claude Code's capture: input,
/// any stderr redirection, and stdout sent to stderr.
fn keeps_stdout(stage: &Stage) -> bool {
    stage
        .redirects
        .iter()
        .all(|redirect| match (redirect.fd, redirect.op.as_str()) {
            (_, "<" | "<&") => true,
            (Some(2), ">" | ">>" | ">&" | ">|") => true,
            (None | Some(1), ">&") => redirect.target == "2",
            _ => false,
        })
}

/// A filter that passes lines of its input through unchanged, so the output keeps
/// the shape of the command before it: whole lines, or with `cut -c1-N` the start of
/// each line.
fn filter(stage: &Stage) -> Option<Filter> {
    if !keeps_stdout(stage) {
        return None;
    }
    let (program, args) = strip(&stage.words)?.split_first()?;
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let lines = match basename(program) {
        "head" => return count_options(&args, false).map(Filter::Head),
        "tail" => return count_options(&args, true).map(Filter::Tail),
        "sed" => return line_range(&args),
        "cut" => return columns(&args).map(Filter::Columns),
        "grep" | "egrep" | "fgrep" | "rg" => line_filter(&args),
        "sort" => {
            let unique = args
                .iter()
                .any(|arg| *arg == "--unique" || !arg.starts_with("--") && arg.contains('u'));
            return args
                .iter()
                .all(|arg| {
                    arg.starts_with('-') && !arg.starts_with("-o") && !arg.starts_with("--output")
                })
                .then_some(if unique { Filter::Lines } else { Filter::Pass });
        }
        "uniq" => args.iter().all(|arg| {
            matches!(
                *arg,
                "-d" | "-u" | "-i" | "--repeated" | "--unique" | "--ignore-case"
            )
        }),
        "cat" | "less" | "more" => {
            return args.iter().all(|arg| *arg == "-").then_some(Filter::Pass);
        }
        "tee" => {
            return args
                .iter()
                .all(|arg| !arg.starts_with('-') || matches!(*arg, "-a" | "--append"))
                .then_some(Filter::Pass);
        }
        _ => false,
    };
    lines.then_some(Filter::Lines)
}

/// `head` and `tail` options that pick lines or bytes from standard input: the
/// number of lines they keep, or `None` for bytes or, with `tail`, the lines from a
/// numbered one.
fn count_options(args: &[&str], tail: bool) -> Option<Option<usize>> {
    let number = |text: &str| -> Option<Option<usize>> {
        let (from, digits) = match text.strip_prefix('+') {
            Some(digits) if tail => (true, digits),
            _ => (false, text),
        };
        (!digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()))
            .then(|| digits.parse().ok().filter(|_| !from))
    };
    // Both print ten lines unless told otherwise.
    let mut kept = Some(10);
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let (bytes, value) = match *arg {
            "-n" | "--lines" => (false, number(args.next()?)?),
            "-c" | "--bytes" => (true, number(args.next()?)?),
            "-q" | "--quiet" | "--silent" => continue,
            _ => {
                if let Some(value) = arg
                    .strip_prefix("--lines=")
                    .or_else(|| arg.strip_prefix("-n"))
                {
                    (false, number(value)?)
                } else if let Some(value) = arg
                    .strip_prefix("--bytes=")
                    .or_else(|| arg.strip_prefix("-c"))
                {
                    (true, number(value)?)
                } else if let Some(value) = arg.strip_prefix('-').filter(|v| !v.starts_with('+')) {
                    (false, number(value)?)
                } else if tail && arg.starts_with('+') {
                    (false, number(arg)?)
                } else {
                    return None;
                }
            }
        };
        kept = value.filter(|_| !bytes);
    }
    Some(kept)
}

/// A `sed -n` that prints one range of numbered lines of standard input, as
/// `sed -n 'A,Bp'`, `sed -n 'Ap'` or `sed -n 'A,$p'` do.
fn line_range(args: &[&str]) -> Option<Filter> {
    let (mut quiet, mut script) = (false, None);
    let mut args = args.iter();
    while let Some(&arg) = args.next() {
        match arg {
            "-n" | "--quiet" | "--silent" => quiet = true,
            "-e" | "--expression" if script.is_none() => script = Some(*args.next()?),
            "-ne" if script.is_none() => (quiet, script) = (true, Some(*args.next()?)),
            _ if !arg.starts_with('-') && script.is_none() => script = Some(arg),
            _ => return None,
        }
    }
    let script = script?.trim().strip_suffix('p')?.trim_end();
    let number = |text: &str| {
        text.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| text.parse::<usize>().ok())
            .flatten()
            .filter(|&line| line > 0)
    };
    let (first, last) = match script.split_once(',') {
        Some((first, "$")) => (number(first)?, None),
        Some((first, last)) => (number(first)?, Some(number(last)?)),
        None => (number(script)?, Some(number(script)?)),
    };
    (quiet && last.is_none_or(|last| last >= first)).then_some(Filter::Range(first, last))
}

/// The width a `cut -c1-N` or `cut -c-N` keeps of each line. A narrower width could
/// clip the path or name a report reads from the start of a line.
fn columns(args: &[&str]) -> Option<usize> {
    let list = match args {
        ["-c", list] => *list,
        [option] => option
            .strip_prefix("-c")
            .or_else(|| option.strip_prefix("--characters="))?,
        _ => return None,
    };
    let width = list.strip_prefix("1-").or_else(|| list.strip_prefix('-'))?;
    width
        .bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| width.parse::<usize>().ok())
        .flatten()
        .filter(|&width| width >= 40)
}

/// A `grep` or `rg` that selects lines of standard input and prints them as they
/// are: no counts, file names, line numbers, byte offsets or partial matches.
fn line_filter(args: &[&str]) -> bool {
    const REJECTED: &[&str] = &[
        "--count",
        "--files-with-matches",
        "--files-without-match",
        "--only-matching",
        "--line-number",
        "--byte-offset",
        "--with-filename",
        "--quiet",
        "--silent",
        "--null",
        "--null-data",
        "--recursive",
        "--dereference-recursive",
        "--files",
        "--json",
        "--vimgrep",
        "--column",
        "--replace",
        "--passthru",
    ];
    const VALUED: &[&str] = &[
        "--regexp",
        "--file",
        "--max-count",
        "--context",
        "--after-context",
        "--before-context",
        "--label",
    ];
    let mut patterns = 0;
    let mut positional = 0;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if *arg == "--" {
            positional += args.len();
            break;
        }
        if arg.starts_with("--") {
            let (name, has_eq) = match arg.split_once('=') {
                Some((flag, _)) => (flag, true),
                None => (*arg, false),
            };
            if REJECTED.contains(&name) {
                return false;
            }
            if VALUED.contains(&name) && !has_eq && args.next().is_none() {
                return false;
            }
            patterns += usize::from(matches!(name, "--regexp" | "--file"));
        } else if let Some(cluster) = arg.strip_prefix('-').filter(|c| !c.is_empty()) {
            for (i, flag) in cluster.char_indices() {
                if "clLonbHqZzrRp".contains(flag) {
                    return false;
                }
                if "efmABC".contains(flag) {
                    patterns += usize::from(matches!(flag, 'e' | 'f'));
                    if i + 1 == cluster.len() && args.next().is_none() {
                        return false;
                    }
                    break;
                }
            }
        } else {
            positional += 1;
        }
    }
    // With `-e` or `-f` every operand is a file, and otherwise the first is the
    // pattern. A file operand means the filter reads it instead of the pipe.
    positional == usize::from(patterns == 0)
}

/// One command of a pipeline: its words and redirections.
#[derive(Default)]
struct Stage {
    words: Vec<String>,
    redirects: Vec<Redirect>,
}

struct Redirect {
    fd: Option<u32>,
    op: String,
    target: String,
}

enum Token {
    Word(String),
    /// `;`, `&&`, `||`, `|` or `|&`.
    Operator(&'static str),
    Redirect(Option<u32>, String),
}

/// Split a shell command line into its list of pipelines. Command and process
/// substitution, subshells, groups, background jobs, here-documents, comments and
/// control keywords return `None`, since their output cannot be attributed.
fn parse(command: &str) -> Option<Vec<Vec<Stage>>> {
    let mut list = vec![Vec::new()];
    let mut stage = Stage::default();
    let mut pending: Option<(Option<u32>, String)> = None;
    let mut joined = None;
    for token in tokens(command)? {
        match token {
            Token::Word(word) => {
                if let Some((fd, op)) = pending.take() {
                    stage.redirects.push(Redirect {
                        fd,
                        op,
                        target: word,
                    });
                } else {
                    stage.words.push(word);
                }
                joined = None;
            }
            Token::Redirect(fd, op) => {
                if pending.is_some() {
                    return None;
                }
                pending = Some((fd, op));
            }
            Token::Operator(operator) => {
                if pending.is_some() {
                    return None;
                }
                let empty = stage.words.is_empty() && stage.redirects.is_empty();
                let pipeline = list.last_mut().unwrap();
                match operator {
                    "|" | "|&" => {
                        if empty {
                            return None;
                        }
                        pipeline.push(std::mem::take(&mut stage));
                        joined = Some(operator);
                    }
                    _ => {
                        if empty {
                            // A line break or `;` may end a list, but no operator
                            // may follow another.
                            if operator != ";" || joined.is_some() || !pipeline.is_empty() {
                                return None;
                            }
                            continue;
                        }
                        pipeline.push(std::mem::take(&mut stage));
                        list.push(Vec::new());
                        joined = (operator != ";").then_some(operator);
                    }
                }
            }
        }
    }
    if pending.is_some() || joined.is_some() {
        return None;
    }
    if !stage.words.is_empty() || !stage.redirects.is_empty() {
        list.last_mut().unwrap().push(stage);
    }
    list.retain(|pipeline| !pipeline.is_empty());
    let keyword = |word: &str| {
        matches!(
            word,
            "if" | "then"
                | "else"
                | "elif"
                | "fi"
                | "for"
                | "while"
                | "until"
                | "do"
                | "done"
                | "case"
                | "esac"
                | "select"
                | "function"
                | "[["
                | "!"
                | "{"
                | "}"
                | "exec"
                | "eval"
                | "source"
                | "."
                | "pushd"
                | "popd"
        )
    };
    let valid = !list.is_empty()
        && list
            .iter()
            .flatten()
            .all(|stage| stage.words.first().is_some_and(|word| !keyword(word)));
    valid.then_some(list)
}

fn tokens(command: &str) -> Option<Vec<Token>> {
    let mut tokens = Vec::new();
    let mut word = String::new();
    let mut started = false;
    let mut quoted = false;
    let mut chars = command.chars().peekable();
    let flush = |tokens: &mut Vec<Token>, word: &mut String, started: &mut bool| {
        if *started {
            tokens.push(Token::Word(std::mem::take(word)));
            *started = false;
        }
    };
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' => {
                flush(&mut tokens, &mut word, &mut started);
                quoted = false;
            }
            '\n' => {
                flush(&mut tokens, &mut word, &mut started);
                quoted = false;
                tokens.push(Token::Operator(";"));
            }
            '\\' => match chars.next()? {
                '\n' => {}
                next => {
                    word.push(next);
                    started = true;
                    quoted = true;
                }
            },
            '\'' => {
                loop {
                    match chars.next()? {
                        '\'' => break,
                        next => word.push(next),
                    }
                }
                started = true;
                quoted = true;
            }
            '"' => {
                loop {
                    match chars.next()? {
                        '"' => break,
                        '\\' => match chars.next()? {
                            next @ ('$' | '`' | '"' | '\\') => word.push(next),
                            '\n' => {}
                            next => {
                                word.push('\\');
                                word.push(next);
                            }
                        },
                        '`' => return None,
                        '$' if chars.peek() == Some(&'(') => return None,
                        next => word.push(next),
                    }
                }
                started = true;
                quoted = true;
            }
            '`' | '(' | ')' => return None,
            '$' => {
                if chars.peek() == Some(&'(') {
                    return None;
                }
                word.push('$');
                if chars.peek() == Some(&'{') {
                    loop {
                        let next = chars.next()?;
                        word.push(next);
                        if next == '}' {
                            break;
                        }
                    }
                }
                started = true;
            }
            '#' if !started => return None,
            ';' => {
                if chars.peek() == Some(&';') {
                    return None;
                }
                flush(&mut tokens, &mut word, &mut started);
                quoted = false;
                tokens.push(Token::Operator(";"));
            }
            '&' => {
                flush(&mut tokens, &mut word, &mut started);
                quoted = false;
                match chars.peek() {
                    Some('&') => {
                        chars.next();
                        tokens.push(Token::Operator("&&"));
                    }
                    Some('>') => {
                        chars.next();
                        let op = if chars.peek() == Some(&'>') {
                            chars.next();
                            "&>>"
                        } else {
                            "&>"
                        };
                        tokens.push(Token::Redirect(None, op.into()));
                    }
                    // A background job keeps running after the result.
                    _ => return None,
                }
            }
            '|' => {
                flush(&mut tokens, &mut word, &mut started);
                quoted = false;
                match chars.peek() {
                    Some('|') => {
                        chars.next();
                        tokens.push(Token::Operator("||"));
                    }
                    Some('&') => {
                        chars.next();
                        tokens.push(Token::Operator("|&"));
                    }
                    _ => tokens.push(Token::Operator("|")),
                }
            }
            '<' | '>' => {
                let fd = (started && !quoted && word.chars().all(|d| d.is_ascii_digit()))
                    .then(|| word.parse().ok())
                    .flatten();
                if fd.is_some() {
                    word.clear();
                    started = false;
                } else {
                    flush(&mut tokens, &mut word, &mut started);
                }
                quoted = false;
                let mut op = c.to_string();
                match (c, chars.peek()) {
                    (_, Some('(')) => return None,
                    ('<', Some('<')) => return None,
                    ('>', Some(next @ ('>' | '&' | '|'))) | ('<', Some(next @ '&')) => {
                        op.push(*next);
                        chars.next();
                    }
                    _ => {}
                }
                tokens.push(Token::Redirect(fd, op));
            }
            c if c.is_control() => return None,
            c => {
                word.push(c);
                started = true;
            }
        }
    }
    flush(&mut tokens, &mut word, &mut started);
    Some(tokens)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The filters of `command`'s one pipeline, after its first command.
    fn filters(command: &str) -> Option<Vec<Filter>> {
        let segments = parse(command)?;
        segments[0][1..].iter().map(filter).collect()
    }

    /// The label of the plan for a line no other rule reads, if it gets one.
    fn loosely(command: &str) -> Option<String> {
        unknown_plan(command).map(|plan| plan.label)
    }

    #[test]
    fn a_line_no_rule_reads_is_previewed_unless_it_prints_file_content() {
        for (command, label) in [
            ("python3 report.py", "python3"),
            ("python3 report.py 2>&1 | tail -40", "python3; …"),
            ("cd tools && X=1 python3 report.py; echo done", "python3; …"),
            ("timeout 60 node build.js | sort | uniq -c", "node; …"),
            ("for i in 1 2 3; do ./bench.sh $i; done", "bench.sh; …"),
            ("if test -f a; then node report.js; fi", "node; …"),
            (
                "python3 - <<'PY'\nprint(open('cat').read())\nPY",
                "python3; …",
            ),
            ("# git log\ncurl -s https://example.test/api", "curl; …"),
            ("jq -r '.items[] | .name' data.json", "jq"),
            ("echo \"$(python3 report.py)\"", "python3; …"),
        ] {
            assert_eq!(loosely(command).as_deref(), Some(label), "{command}");
        }
        // A program a report is made for is recorded as `sh`, so a line that
        // mixes commands gets no report meant for one command's lines.
        let recorded = |command: &str| unknown_plan(command).map(|plan| plan.words.join(" "));
        assert_eq!(
            recorded("cd web && eslint -f json . | python3 tally.py").as_deref(),
            Some("sh")
        );
        assert_eq!(
            recorded("cd tools && python3 report.py; echo done").as_deref(),
            Some("python3")
        );
        for command in [
            // A reader as a word anywhere outside single quotes.
            "python3 report.py; cat report.txt",
            "for f in a b; do sed -n 1,40p $f; done",
            "python3 list.py | xargs cat",
            "while read line; do echo \"$line\"; done < log.txt",
            "echo \"$(cat notes.md)\"",
            "docker exec app cat /etc/app.conf",
            "python3 tool.py && git stash list",
            "python3 a.py > out.txt; diff out.txt want.txt",
            "python3 report.py | cut -c1-80 | cat",
            // A command a hook supports, a search or a listing starts a pipeline.
            "cargo test 2>&1 | python3 filter.py",
            "for f in src/*; do grep -n needle $f; done",
            "find . -name '*.py' | xargs wc -l",
            "(cd web && ls -la)",
            // A shell given its commands as text, which may read a file.
            "bash -c 'cat a.rs | grep x'",
            "cd web && sh -ec 'npm run report'",
            "ssh host 'uptime' && eval \"$CMD\"",
            // Justless itself, and lines of notes alone.
            "./target/debug/justless stats",
            "echo one; printf two",
            "cd src && true",
        ] {
            assert_eq!(loosely(command), None, "{command}");
        }
    }

    #[test]
    fn display_filters_say_which_lines_they_keep() {
        use Filter::*;
        for (command, kept) in [
            ("x | head", Some(vec![Head(Some(10))])),
            (
                "x | head -n 40 | tail -5",
                Some(vec![Head(Some(40)), Tail(Some(5))]),
            ),
            (
                "x | head -c 300 | tail -n +3",
                Some(vec![Head(None), Tail(None)]),
            ),
            ("x | sed -n 89,236p", Some(vec![Range(89, Some(236))])),
            ("x | sed -n '7p' | cat", Some(vec![Range(7, Some(7)), Pass])),
            ("x | sed -ne '3,$p'", Some(vec![Range(3, None)])),
            (
                "x | cut -c1-160 | sort | sort -u",
                Some(vec![Columns(160), Pass, Lines]),
            ),
            (
                "x | grep -v '^ ' | cut -c-120",
                Some(vec![Lines, Columns(120)]),
            ),
            ("x | sed -n 9,3p", None),
            ("x | sed -n 0,3p", None),
            ("x | sed 1,3p", None),
            ("x | sed -n '1,3p;5p'", None),
            ("x | sed -n /re/,/end/p", None),
            ("x | sed -n 1,3p file", None),
            ("x | cut -c5-80", None),
            ("x | cut -c1-20", None),
            ("x | cut -f1 -d:", None),
            ("x | head -n 4 file", None),
            ("x | awk 'NR<9'", None),
        ] {
            assert_eq!(filters(command), kept, "{command}");
        }
    }

    #[test]
    fn a_window_that_reached_its_limit_may_have_cut_the_output() {
        // The pipeline, the lines it passed on, and whether it may have cut the
        // output's start and end.
        for (command, lines, cut) in [
            ("x | head -n 200", 120, (false, false)),
            ("x | head -n 200", 198, (false, true)),
            ("x | head -c 900", 3, (false, true)),
            ("x | tail -40", 40, (true, false)),
            ("x | tail -n +5", 3, (true, false)),
            ("x | sed -n 1,400p | cat", 120, (false, false)),
            ("x | sed -n 9,400p", 120, (true, false)),
            ("x | sed -n 1,400p | grep -v '^ '", 120, (false, true)),
            ("x | sed -n 1,10p", 10, (false, true)),
            ("x | grep fn | sort", 5000, (false, false)),
        ] {
            let plan = Plan {
                words: Vec::new(),
                command_words: Vec::new(),
                program: String::new(),
                label: String::new(),
                cd: PathBuf::new(),
                filters: filters(command)
                    .unwrap()
                    .into_iter()
                    .map(|filter| (filter, String::new()))
                    .collect(),
                later: Vec::new(),
                profile: None,
                mixed_loose: false,
            };
            assert_eq!(
                plan.cut(lines),
                (cut.0, cut.1, cut.1),
                "{command} with {lines} lines"
            );
        }
    }

    fn test_workspace(config: &str) -> (tempfile::TempDir, Workspace) {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::write(root.join(".justless.toml"), config).unwrap();
        let ws = Workspace {
            state: root.join(".justless"),
            origin: root.clone(),
            cwd: root.clone(),
            root,
        };
        (dir, ws)
    }

    fn post_bash(ws: &Workspace, command: &str, stdout: &str) -> Option<String> {
        let input = json!({
            "hook_event_name": "PostToolUse",
            "tool_name": "Bash",
            "session_id": "unit-postroute",
            "cwd": ws.root,
            "tool_input": { "command": command },
            "tool_response": {
                "stdout": stdout,
                "stderr": "",
                "interrupted": false,
                "isImage": false,
            }
        });
        claude_bash(ws, &input)?["hookSpecificOutput"]["updatedToolOutput"]["stdout"]
            .as_str()
            .map(str::to_owned)
    }

    fn run_id_from(shown: &str) -> String {
        shown
            .rsplit("[justless ")
            .next()
            .and_then(|tail| tail.split([' ', ']']).next())
            .unwrap_or_else(|| panic!("missing run marker in:\n{shown}"))
            .to_owned()
    }

    fn assert_archive_exact_and_accounted(ws: &Workspace, shown: &str, raw: &str) {
        let id = run_id_from(shown);
        let dir = ws.state.join("runs").join(&id);
        let archived = fs::read(dir.join("stdout")).unwrap();
        assert_eq!(archived, raw.as_bytes(), "exact archive replay mismatch");
        let record: Value =
            serde_json::from_slice(&fs::read(dir.join("record.json")).unwrap()).unwrap();
        let accounted =
            record["preview_bytes"].as_u64().unwrap() + record["footer_bytes"].as_u64().unwrap();
        assert_eq!(
            accounted,
            shown.len() as u64,
            "record.json bytes ({accounted}) != shown len ({})\n{record:#}",
            shown.len()
        );
        let total_lines = raw.lines().count();
        for prefix in ["[stdout:", "in stdout:"] {
            for span in shown.split(prefix).skip(1) {
                let range = span.split(']').next().unwrap();
                let (a, b) = range.split_once('-').unwrap_or((range, range));
                let (a, b): (usize, usize) = (a.parse().unwrap(), b.parse().unwrap());
                assert!(
                    1 <= a && a <= b && b <= total_lines,
                    "pointer {prefix}{range}] out of bounds (1..={total_lines})\n{shown}"
                );
            }
        }
    }

    #[test]
    fn classifiers_recognize_devops_inventories_and_log_commands() {
        assert_eq!(
            extra_inventory_kind(&["kubectl", "-n", "prod", "get", "events"]),
            Some(ExtraInventory::Events)
        );
        assert_eq!(
            extra_inventory_kind(&["kubectl", "get", "ev", "-A"]),
            Some(ExtraInventory::Events)
        );
        assert_eq!(
            extra_inventory_kind(&["oc", "--context=prod", "get", "svc"]),
            Some(ExtraInventory::Resource("svc"))
        );
        assert_eq!(
            extra_inventory_kind(&["kubectl", "get", "ingresses.networking.k8s.io"]),
            Some(ExtraInventory::Resource("ingresses.networking.k8s.io"))
        );
        assert_eq!(
            extra_inventory_kind(&["kubectl", "get", "pvc", "-A"]),
            Some(ExtraInventory::Resource("pvc"))
        );
        assert_eq!(
            extra_inventory_kind(&["kubectl", "get", "cronjobs"]),
            Some(ExtraInventory::Resource("cronjobs"))
        );
        assert_eq!(
            extra_inventory_kind(&["helm", "-n", "apps", "ls", "-a"]),
            Some(ExtraInventory::HelmList)
        );
        assert_eq!(
            extra_inventory_kind(&["docker", "image", "list"]),
            Some(ExtraInventory::Images)
        );
        assert_eq!(
            extra_inventory_kind(&["podman", "images"]),
            Some(ExtraInventory::Images)
        );
        // Machine formats, watches, and quiet modes stay out of table inventories.
        for rejected in [
            &["kubectl", "get", "events", "-o", "json"][..],
            &["kubectl", "get", "events", "-ojson"][..],
            &["kubectl", "get", "svc", "--output=yaml"][..],
            &["kubectl", "get", "events", "-w"][..],
            &["kubectl", "get", "svc", "--no-headers"][..],
            &["helm", "ls", "-o", "json"][..],
            &["helm", "list", "-q"][..],
            &["docker", "images", "--format", "{{json .}}"][..],
            &["podman", "images", "-q"][..],
        ] {
            assert_eq!(extra_inventory_kind(rejected), None, "{rejected:?}");
        }

        // Log command recognition, including flags before subcommands.
        for log_cmd in [
            &["docker", "logs", "api"][..],
            &["docker", "compose", "-f", "compose.prod.yml", "logs", "api"][..],
            &["docker-compose", "-p", "shop", "logs", "--tail=500"][..],
            &["podman", "container", "logs", "web"][..],
            &["kubectl", "-n", "prod", "logs", "deploy/api"][..],
            &["oc", "-n", "prod", "logs", "pod/api-1"][..],
            &["journalctl", "-u", "nginx", "-n", "500"][..],
            &["aws", "logs", "tail", "/aws/lambda/fn"][..],
            &["stern", "api-"][..],
        ] {
            assert!(is_log_command(log_cmd), "{log_cmd:?}");
        }
        for not_log in [
            &["journalctl", "-o", "json"][..],
            &["journalctl", "--output=json-pretty"][..],
            &["aws", "logs", "get-log-events", "--log-group-name", "g"][..],
            &["aws", "logs", "tail", "g", "--format", "json"][..],
            &["docker", "ps"][..],
            &["kubectl", "get", "pods"][..],
        ] {
            assert!(!is_log_command(not_log), "{not_log:?}");
        }
    }

    #[test]
    fn post_run_logview_compacts_container_and_unrouted_logs_with_redaction() {
        let (_dir, ws) = test_workspace("");
        let mut compose_logs = String::new();
        for i in 0..180 {
            compose_logs.push_str(&format!(
                "api-1  | 2026-11-25T10:00:{:02}.{:03}Z INFO  GET /api/orders/{i} 200 1{}ms req=req-{i:04}\n",
                i % 60,
                i % 1000,
                i % 9
            ));
        }
        compose_logs.push_str(
            "api-1  | 2026-11-25T10:03:01.000Z ERROR database connection refused host=db-primary:5432\n",
        );
        for i in 180..260 {
            compose_logs.push_str(&format!(
                "api-1  | 2026-11-25T10:04:{:02}.{:03}Z INFO  GET /api/orders/{i} 200 1{}ms req=req-{i:04}\n",
                i % 60,
                i % 1000,
                i % 9
            ));
        }

        // 1. Docker compose with `-f` before `logs` (not matched by filters::profile).
        let shown = post_bash(
            &ws,
            "docker compose -f compose.prod.yml logs api",
            &compose_logs,
        )
        .expect("compose logs compacted via logview");
        assert!(shown.contains("database connection refused"), "{shown}");
        assert!(shown.contains("[stdout:181]"), "{shown}");
        assert!(shown.len() * 4 < compose_logs.len(), "{shown}");
        assert_archive_exact_and_accounted(&ws, &shown, &compose_logs);

        // 2. Unrouted `python3 server.py` emitting noisy timestamped multi-line logs.
        let mut app_logs = String::new();
        for i in 0..220 {
            app_logs.push_str(&format!(
                "2026-11-25T11:00:{:02}.{:03}Z INFO worker processed job_id=job-{i:04} latency={}ms\n",
                i % 60,
                i % 1000,
                5 + (i % 7)
            ));
        }
        app_logs.push_str(
            "2026-11-25T11:04:01.100Z ERROR worker failed to charge card: gateway timeout\n",
        );
        let shown = post_bash(&ws, "python3 server.py", &app_logs)
            .expect("unrouted structured logs compacted via logview");
        assert!(shown.contains("gateway timeout"), "{shown}");
        assert!(shown.contains("[stdout:221]"), "{shown}");
        assert!(!shown.contains("[output clipped"), "{shown}");
        assert!(shown.len() * 4 < app_logs.len(), "{shown}");
        assert_archive_exact_and_accounted(&ws, &shown, &app_logs);

        // 3. Redaction safety: secret in a log line is never shown, archive keeps raw bytes.
        let token = format!("{}{}{}", "gh", "p_", "A1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6Q7r8");
        let secret_logs =
            app_logs.replace("gateway timeout", &format!("gateway timeout auth={token}"));
        let shown = post_bash(&ws, "python3 server.py", &secret_logs)
            .expect("secret-bearing logs compacted");
        assert!(
            !shown.contains(&token),
            "secret leaked into preview: {shown}"
        );
        assert!(shown.contains("[redacted:"), "{shown}");
        assert!(shown.contains("secret redacted"), "{shown}");
        assert_archive_exact_and_accounted(&ws, &shown, &secret_logs);
    }

    #[test]
    fn post_run_devops_inventories_compact_events_helm_images_and_resources() {
        let (_dir, ws) = test_workspace("");

        // 1. `kubectl -n prod get events | head -n 500` (global flag before `get`).
        let mut events =
            String::from("LAST SEEN   TYPE      REASON      OBJECT             MESSAGE\n");
        for i in 0..140 {
            events.push_str(&format!(
                "{}m          Normal    Scheduled   pod/web-{i:03}        Successfully assigned prod/web-{i:03} to node-{}\n",
                i % 59 + 1,
                i % 4
            ));
        }
        events.push_str(
            "2m          Warning   BackOff     pod/checkout-7     Back-off restarting failed container api\n",
        );
        let shown = post_bash(&ws, "kubectl -n prod get events | head -n 500", &events)
            .expect("kubectl events compacted");
        assert!(shown.contains("BackOff"), "{shown}");
        assert!(shown.contains("pod/checkout-7"), "{shown}");
        assert!(shown.contains("Normal"), "{shown}");
        assert!(shown.len() * 4 < events.len(), "{shown}");
        assert_archive_exact_and_accounted(&ws, &shown, &events);

        // Redaction safety inside Warning event message.
        let token = format!("{}{}{}", "gh", "p_", "Z9y8X7w6V5u4T3s2R1q0P9o8N7m6L5k4J3i2");
        let secret_events = events.replace(
            "restarting failed container api",
            &format!("token={token} failed container api"),
        );
        let shown = post_bash(&ws, "kubectl -n prod get events", &secret_events)
            .expect("secret-bearing events compacted");
        assert!(!shown.contains(&token), "secret leaked: {shown}");
        assert!(shown.contains("[redacted:"), "{shown}");
        assert_archive_exact_and_accounted(&ws, &shown, &secret_events);

        // 2. `helm ls -A | head -n 500` (`ls` alias not in known::ROUTED).
        let mut helm =
            String::from("NAME\tNAMESPACE\tREVISION\tUPDATED\tSTATUS\tCHART\tAPP VERSION\n");
        for i in 0..120 {
            helm.push_str(&format!(
                "svc-{i:03}\tprod\t3\t2026-11-25 10:00:00 +0000 UTC\tdeployed\tservice-1.2.0\t1.2.0\n"
            ));
        }
        helm.push_str(
            "billing\tprod\t7\t2026-11-25 10:05:00 +0000 UTC\tfailed\tbilling-2.0.1\t2.0.1\n",
        );
        let shown = post_bash(&ws, "helm ls -A | head -n 500", &helm).expect("helm ls compacted");
        assert!(shown.contains("billing"), "{shown}");
        assert!(shown.contains("failed"), "{shown}");
        assert!(shown.len() * 4 < helm.len(), "{shown}");
        assert_archive_exact_and_accounted(&ws, &shown, &helm);

        // 3. `docker image list | head -n 500` (`image list` alias).
        let mut images =
            String::from("REPOSITORY              TAG       IMAGE ID       CREATED        SIZE\n");
        for i in 0..120 {
            images.push_str(&format!(
                "<none>                  <none>    {:012x}   {} days ago    48.2MB\n",
                0xabc000000000u64 + i as u64,
                i % 30 + 1
            ));
        }
        for i in 0..15 {
            images.push_str(&format!(
                "ghcr.io/acme/api        v1.0.{i}    {:012x}   2 days ago     120MB\n",
                0xdef000000000u64 + i as u64
            ));
        }
        let shown = post_bash(&ws, "docker image list | head -n 500", &images)
            .expect("docker images compacted");
        assert!(
            shown.contains("dangling") || shown.contains("<none>"),
            "{shown}"
        );
        assert!(shown.contains("ghcr.io/acme/api"), "{shown}");
        assert!(shown.len() * 4 < images.len(), "{shown}");
        assert_archive_exact_and_accounted(&ws, &shown, &images);

        // 4. `kubectl get pvc -A | head -n 500` (`inventory::resources`).
        let mut pvcs = String::from(
            "NAMESPACE   NAME        STATUS    VOLUME      CAPACITY   ACCESS MODES   STORAGECLASS   AGE\n",
        );
        for i in 0..120 {
            pvcs.push_str(&format!(
                "prod        data-{i:03}    Bound     pv-{i:04}     50Gi       RWO            gp3            12d\n"
            ));
        }
        pvcs.push_str(
            "prod        wal-000     Pending                                         gp3            4m\n",
        );
        let shown = post_bash(&ws, "kubectl get pvc -A | head -n 500", &pvcs)
            .expect("kubectl pvc compacted");
        assert!(shown.contains("wal-000"), "{shown}");
        assert!(shown.contains("Pending"), "{shown}");
        assert!(shown.len() * 4 < pvcs.len(), "{shown}");
        assert_archive_exact_and_accounted(&ws, &shown, &pvcs);
    }

    #[test]
    fn post_run_stacktrace_collapses_external_frames_and_keeps_workspace_verbatim() {
        let (_dir, ws) = test_workspace("");
        let root_str = ws.root.display().to_string();
        let mut trace = String::from("Traceback (most recent call last):\n");
        trace.push_str(&format!(
            "  File \"{root_str}/src/cli.py\", line 14, in main\n    run_server()\n"
        ));
        for i in 0..70 {
            trace.push_str(&format!(
                "  File \"/usr/lib/python3.12/site-packages/uvicorn/middleware/layer_{i:02}.py\", line {}, in dispatch_{i}\n    return await self.app(scope, receive, send)\n",
                10 + i
            ));
        }
        trace.push_str(&format!(
            "  File \"{root_str}/src/checkout.py\", line 88, in compute_total\n    raise ValueError(\"negative subtotal\")\n"
        ));
        trace.push_str("ValueError: negative subtotal\n");
        assert!(trace.len() > 8_000, "trace len = {}", trace.len());

        let shown =
            post_bash(&ws, "python3 src/cli.py", &trace).expect("traceback-heavy output compacted");
        assert!(shown.contains("src/cli.py"), "{shown}");
        assert!(shown.contains("src/checkout.py"), "{shown}");
        assert!(shown.contains("ValueError: negative subtotal"), "{shown}");
        assert!(shown.contains("in stdout:4-143]"), "{shown}");
        assert!(
            !shown.contains("[output clipped. Full log retained.]"),
            "should collapse frames without clipping: {shown}"
        );
        assert!(shown.len() * 4 < trace.len(), "{shown}");
        assert_archive_exact_and_accounted(&ws, &shown, &trace);

        // Redaction safety in stacktrace output.
        let token = format!("{}{}{}", "gh", "p_", "Q1w2E3r4T5y6U7i8O9p0A1s2D3f4G5h6J7k8");
        let secret_trace = trace.replace("negative subtotal", &format!("bad token {token}"));
        let shown = post_bash(&ws, "python3 src/cli.py", &secret_trace)
            .expect("secret-bearing trace compacted");
        assert!(!shown.contains(&token), "secret leaked: {shown}");
        assert!(shown.contains("[redacted:"), "{shown}");
        assert_archive_exact_and_accounted(&ws, &shown, &secret_trace);
    }

    #[test]
    fn post_run_deep_json_payloads_compact_inline_and_persisted() {
        let (_dir, ws) = test_workspace("");
        let items: Vec<String> = (0..180)
            .map(|i| {
                format!(
                    r#"{{"id":{i},"status":"active","owner":{{"login":"dev{}","role":"member"}},"tags":[{{"name":"backend","priority":1}}]}}"#,
                    i % 4
                )
            })
            .collect();
        let payload = format!("[{}]\n", items.join(","));
        assert!(payload.len() > 15_000);

        for command in [
            "curl -s https://api.example.com/v1/items",
            "gh api repos/acme/widget/items",
            "aws ec2 describe-instances",
            "kubectl get pods -o json | jq '.items'",
        ] {
            let shown = post_bash(&ws, command, &payload)
                .unwrap_or_else(|| panic!("{command} should compact via jsonview"));
            assert!(
                shown.starts_with("[JSON array as a table:"),
                "{command}: {shown}"
            );
            assert!(shown.contains("{..} nested"), "{command}: {shown}");
            assert!(shown.len() * 2 < payload.len(), "{command}: {shown}");
            assert_archive_exact_and_accounted(&ws, &shown, &payload);
        }

        // Persisted large JSON payload (>30 KB) from an unknown command compacts inline
        // when jsonview fits inside Claude Code's 2,000-character preview.
        let results = ws.root.join("tool-results");
        fs::create_dir_all(&results).unwrap();
        let big_items: Vec<String> = (0..40)
            .map(|i| {
                let pad = " ".repeat(700);
                format!(
                    "  {{\n{pad}\"id\": {i},\n{pad}\"status\": \"ok\",\n{pad}\"meta\": {{\"team\": \"core\", \"tier\": 1}}\n  }}"
                )
            })
            .collect();
        let big_json = format!("[\n{}\n]\n", big_items.join(",\n"));
        assert!(big_json.len() > 30_000);
        let saved = results.join("gh-api.txt");
        fs::write(&saved, &big_json).unwrap();
        let input = json!({
            "hook_event_name": "PostToolUse",
            "tool_name": "Bash",
            "session_id": "unit-persisted-json",
            "cwd": ws.root,
            "tool_input": { "command": "gh api repos/acme/widget/items" },
            "tool_response": {
                "stdout": &big_json[..2000],
                "stderr": "",
                "interrupted": false,
                "isImage": false,
                "persistedOutputPath": saved,
                "persistedOutputSize": big_json.len(),
            }
        });
        let reply = claude_bash(&ws, &input).expect("persisted JSON compacted");
        let updated = &reply["hookSpecificOutput"]["updatedToolOutput"];
        assert!(updated.get("persistedOutputPath").is_none());
        let shown = updated["stdout"].as_str().unwrap();
        assert!(shown.starts_with("[JSON array as a table:"), "{shown}");
        assert!(shown.len() <= PREVIEW_CHARS, "len={}: {shown}", shown.len());

        // Persisted unstructured unknown output still stays untouched (returns None).
        let unstructured: String = (0..600)
            .map(|i| format!("row-{i:04} payload-alpha-{i} payload-beta-{i} payload-gamma-{i}\n"))
            .collect();
        let saved_plain = results.join("plain.txt");
        fs::write(&saved_plain, &unstructured).unwrap();
        let plain_input = json!({
            "hook_event_name": "PostToolUse",
            "tool_name": "Bash",
            "session_id": "unit-persisted-plain",
            "cwd": ws.root,
            "tool_input": { "command": "python3 dump.py" },
            "tool_response": {
                "stdout": &unstructured[..2000],
                "stderr": "",
                "interrupted": false,
                "isImage": false,
                "persistedOutputPath": saved_plain,
                "persistedOutputSize": unstructured.len(),
            }
        });
        assert!(claude_bash(&ws, &plain_input).is_none());
    }

    #[test]
    fn post_run_cli_views_compact_kubectl_describe_gh_audits_and_tf_state() {
        let (_dir, ws) = test_workspace("");

        // 1. `kubectl -n prod describe pod ...` (including flag before subcommand & redaction safety)
        let last_applied = format!(
            "{{\"apiVersion\":\"v1\",\"spec\":{{\"env\":[{}]}}}}",
            (0..60)
                .map(|i| format!("{{\"name\":\"K_{i}\",\"value\":\"v-{i:04}\"}}"))
                .collect::<Vec<_>>()
                .join(",")
        );
        let mut describe = format!(
            "\
Name:             api-7f8d9c6b5-abcde
Namespace:        prod
Node:             worker-01/10.0.0.12
Annotations:      kubectl.kubernetes.io/last-applied-configuration: {last_applied}
                  prometheus.io/scrape: true
Status:           Running
Controlled By:    ReplicaSet/api-7f8d9c6b5
Containers:
  app:
    Image:          ghcr.io/acme/api:v2
    State:          Waiting
      Reason:       CrashLoopBackOff
    Last State:     Terminated
      Reason:       OOMKilled
      Exit Code:    137
    Ready:          False
    Restart Count:  5
    Environment:
"
        );
        for i in 0..45 {
            describe.push_str(&format!("      APP_VAR_{i:02}:  value-{i:04}\n"));
        }
        describe.push_str(
            "\
Conditions:
  Type              Status
  Initialized       True 
  Ready             False 
  PodScheduled      True 
Events:
  Type     Reason     Age   From               Message
  ----     ------     ----  ----               -------
  Normal   Scheduled  10m   default-scheduler  Successfully assigned prod/api-7f8d9c6b5-abcde
  Warning  BackOff    1m    kubelet            Back-off restarting failed container app
",
        );
        assert!(describe.len() > 4_096);
        let shown = post_bash(
            &ws,
            "kubectl -n prod describe pod api-7f8d9c6b5-abcde",
            &describe,
        )
        .expect("kubectl describe compacted via postroute");
        assert!(shown.contains("CrashLoopBackOff"), "{shown}");
        assert!(shown.contains("OOMKilled"), "{shown}");
        assert!(shown.contains("Warning  BackOff"), "{shown}");
        assert!(
            shown.contains("Annotations: 2 entries (includes last-applied-configuration)"),
            "{shown}"
        );
        assert!(
            !shown.contains("[output clipped. Full log retained.]"),
            "{shown}"
        );
        assert!(shown.len() * 3 < describe.len(), "{shown}");
        assert_archive_exact_and_accounted(&ws, &shown, &describe);

        // Redaction safety inside kubectl describe Warning events.
        let token = format!("{}{}{}", "gh", "p_", "A1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6Q7r8");
        let secret_describe = describe.replace(
            "Back-off restarting failed container app",
            &format!("Back-off restarting failed container app token={token}"),
        );
        let shown = post_bash(
            &ws,
            "kubectl -n prod describe pod api-7f8d9c6b5-abcde",
            &secret_describe,
        )
        .expect("secret-bearing kubectl describe compacted");
        assert!(!shown.contains(&token), "secret leaked: {shown}");
        assert!(shown.contains("[redacted:"), "{shown}");
        assert_archive_exact_and_accounted(&ws, &shown, &secret_describe);

        // 2. `gh pr checks`
        let mut checks = String::new();
        for i in 1..=60 {
            checks.push_str(&format!(
                "ci / job-check-runner-{i:02}\tpass\t{}s\thttps://github.com/acme/repo/actions/runs/77/job/{i}\n",
                10 + i
            ));
        }
        checks.push_str(
            "ci / unit-tests\tfail\t2m10s\thttps://github.com/acme/repo/actions/runs/77/job/61\n",
        );
        assert!(checks.len() > 4_096);
        let shown = post_bash(&ws, "gh pr checks 42", &checks)
            .expect("gh pr checks compacted via postroute");
        assert!(shown.contains("60 passed [stdout:1-60]"), "{shown}");
        assert!(shown.contains("ci / unit-tests  fail"), "{shown}");
        assert!(shown.len() * 8 < checks.len(), "{shown}");
        assert_archive_exact_and_accounted(&ws, &shown, &checks);

        // 3. `pnpm audit` box-art dump
        let mut audit = String::new();
        for i in 0..8 {
            audit.push_str(&format!(
                "\
┌───────────────┬──────────────────────────────────────────────────────────────┐
│ high          │ Prototype Pollution in lodash                                │
├───────────────┼──────────────────────────────────────────────────────────────┤
│ Package       │ lodash                                                       │
├───────────────┼──────────────────────────────────────────────────────────────┤
│ Patched in    │ >=4.17.21                                                    │
├───────────────┼──────────────────────────────────────────────────────────────┤
│ Dependency of │ pkg-{i:02}                                                       │
├───────────────┼──────────────────────────────────────────────────────────────┤
│ More info     │ https://github.com/advisories/GHSA-jf85-cpcp-j695            │
└───────────────┴──────────────────────────────────────────────────────────────┘
"
            ));
        }
        audit.push_str("8 vulnerabilities found\n");
        assert!(audit.len() > 8_000);
        let shown = post_bash(&ws, "pnpm audit", &audit).expect("pnpm audit compacted");
        assert!(
            shown.contains("[high] lodash (GHSA-jf85-cpcp-j695)"),
            "{shown}"
        );
        assert!(shown.contains("(×8 paths)"), "{shown}");
        assert!(shown.len() * 15 < audit.len(), "{shown}");
        assert_archive_exact_and_accounted(&ws, &shown, &audit);

        // 4. `terraform state list`
        let mut tf_state = String::new();
        for i in 0..120 {
            tf_state.push_str(&format!("module.network.aws_subnet.private[{i}]\n"));
        }
        for i in 0..40 {
            tf_state.push_str(&format!("aws_instance.worker[{i}]\n"));
        }
        assert!(tf_state.len() > 4_096);
        let shown = post_bash(&ws, "terraform state list", &tf_state)
            .expect("terraform state list compacted");
        assert!(
            shown.contains("module.network.aws_subnet ×120 [stdout:1-120]"),
            "{shown}"
        );
        assert!(
            shown.contains("aws_instance ×40 [stdout:121-160]"),
            "{shown}"
        );
        assert!(shown.len() * 15 < tf_state.len(), "{shown}");
        assert_archive_exact_and_accounted(&ws, &shown, &tf_state);
    }

    #[test]
    fn post_run_cloud_views_compact_kube_diff_helm_s3_and_cloud_tables() {
        let (_dir, ws) = test_workspace("");

        // 1. `kubectl -n prod diff -f k8s/` with metadata noise + redaction safety.
        let mut diff = String::from(
            "\
diff -u -N /tmp/LIVE-1/apps.v1.Deployment.prod.api /tmp/MERGED-1/apps.v1.Deployment.prod.api
--- /tmp/LIVE-1/apps.v1.Deployment.prod.api\t2026-01-15 10:00:00 +0000
+++ /tmp/MERGED-1/apps.v1.Deployment.prod.api\t2026-01-15 10:00:00 +0000
@@ -1,120 +1,120 @@
 apiVersion: apps/v1
 kind: Deployment
 metadata:
   managedFields:
   - apiVersion: apps/v1
     fieldsType: FieldsV1
     fieldsV1:
",
        );
        for i in 0..160 {
            diff.push_str(&format!(
                "       f:noise-managed-field-{i:03}: {{\"f:subkey\": {{}}}}\n"
            ));
        }
        diff.push_str(concat!(
            "   name: api\n",
            "   namespace: prod\n",
            "-  resourceVersion: \"100\"\n",
            "+  resourceVersion: \"101\"\n",
            " spec:\n",
            "-  replicas: 2\n",
            "+  replicas: 4\n",
            "   template:\n",
            "     spec:\n",
            "       containers:\n",
            "       - name: api\n",
            "-        image: ghcr.io/acme/api:1.4.1\n",
            "+        image: ghcr.io/acme/api:1.4.2\n",
        ));
        assert!(diff.len() > 4_096);
        let shown = post_bash(&ws, "kubectl -n prod diff -f k8s/", &diff)
            .expect("kubectl diff compacted via postroute");
        assert!(shown.contains("+  replicas: 4"), "{shown}");
        assert!(
            shown.contains("+        image: ghcr.io/acme/api:1.4.2"),
            "{shown}"
        );
        assert!(shown.contains("folded metadata:"), "{shown}");
        assert!(!shown.contains("f:noise-managed-field-050"), "{shown}");
        assert!(shown.len() * 4 < diff.len(), "{shown}");
        assert_archive_exact_and_accounted(&ws, &shown, &diff);

        // Redaction safety inside `kubectl diff` real change line.
        let token = format!("{}{}{}", "gh", "p_", "A1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6Q7r8");
        let secret_diff = diff.replace(
            "+        image: ghcr.io/acme/api:1.4.2",
            &format!("+        image: ghcr.io/acme/api:1.4.2\n+        token: {token}"),
        );
        let shown = post_bash(&ws, "kubectl -n prod diff -f k8s/", &secret_diff)
            .expect("secret-bearing kubectl diff compacted");
        assert!(!shown.contains(&token), "secret leaked: {shown}");
        assert!(shown.contains("[redacted:"), "{shown}");
        assert_archive_exact_and_accounted(&ws, &shown, &secret_diff);

        // 2. `helm template` (not pre-routed in known::ROUTED, compacted post-run).
        let mut helm = String::new();
        for i in 1..=8 {
            helm.push_str(&format!(
                "\
---
# Source: app/templates/deployment-{i}.yaml
apiVersion: apps/v1
kind: Deployment
metadata:
  name: api-{i:02}
  namespace: prod
spec:
  replicas: 3
  template:
    spec:
      containers:
        - name: app
          image: ghcr.io/acme/api-{i:02}:2.0.0
          env:
            - name: ENV_A
              value: val-a
            - name: ENV_B
              value: val-b
            - name: ENV_C
              value: val-c
---
# Source: app/templates/configmap-{i}.yaml
apiVersion: v1
kind: ConfigMap
metadata:
  name: cfg-{i:02}
  namespace: prod
data:
  K1: v1
  K2: v2
  K3: v3
  K4: v4
  K5: v5
"
            ));
        }
        assert!(helm.len() > 4_096);
        let shown = post_bash(&ws, "helm template app ./charts/app", &helm)
            .expect("helm template compacted via postroute");
        assert!(
            shown.contains("Deployment/api-01 (3 replicas, image=ghcr.io/acme/api-01:2.0.0)"),
            "{shown}"
        );
        assert!(shown.contains("ConfigMap/cfg-01 (5 keys)"), "{shown}");
        assert!(shown.len() * 4 < helm.len(), "{shown}");
        assert_archive_exact_and_accounted(&ws, &shown, &helm);

        // 3. `aws s3 ls --recursive` (not pre-routed in known::ROUTED, compacted post-run).
        let mut s3 = String::from("                           PRE archive/\n");
        for i in 1..=120 {
            s3.push_str(&format!(
                "2026-01-15 10:22:{:02}    {:>9} warehouse/events/part-{i:05}.parquet\n",
                i % 60,
                262_144 + i * 512
            ));
        }
        assert!(s3.len() > 6_000);
        let shown = post_bash(&ws, "aws s3 ls s3://acme-data/ --recursive", &s3)
            .expect("aws s3 ls compacted via postroute");
        assert!(shown.contains("PRE archive/ [stdout:1]"), "{shown}");
        assert!(shown.contains("warehouse/events/"), "{shown}");
        assert!(shown.contains(".parquet ×120"), "{shown}");
        assert!(shown.len() * 15 < s3.len(), "{shown}");
        assert_archive_exact_and_accounted(&ws, &shown, &s3);

        // 4. `gcloud compute instances list` (unhealthy pinned, healthy grouped).
        let mut gce = String::from(
            "NAME                 ZONE           MACHINE_TYPE   PREEMPTIBLE  INTERNAL_IP   EXTERNAL_IP    STATUS\n",
        );
        for i in 1..=50 {
            gce.push_str(&format!(
                "web-prod-{i:02}          us-central1-a  e2-standard-4               10.128.0.{:<3}  34.120.1.{:<3}   RUNNING\n",
                i + 1,
                i + 10
            ));
        }
        gce.push_str(
            "worker-dead-01       us-central1-b  n2-standard-8               10.128.1.10   34.120.2.10    TERMINATED\n",
        );
        assert!(gce.len() > 4_096);
        let shown = post_bash(&ws, "gcloud compute instances list", &gce)
            .expect("gcloud compute instances list compacted via postroute");
        assert!(shown.contains("worker-dead-01"), "{shown}");
        assert!(shown.contains("TERMINATED"), "{shown}");
        assert!(
            shown.contains("RUNNING (us-central1-a, e2-standard-4) ×50"),
            "{shown}"
        );
        assert!(shown.len() * 8 < gce.len(), "{shown}");
        assert_archive_exact_and_accounted(&ws, &shown, &gce);
    }

    #[test]
    fn post_run_flutter_dart_and_nonzero_exit_compaction_preserve_signals() {
        let (_dir, ws) = test_workspace("");
        let post_bash_with_exit = |command: &str, stdout: &str, exit_code: i32| -> Option<Value> {
            let input = json!({
                "hook_event_name": "PostToolUse",
                "tool_name": "Bash",
                "session_id": "unit-flutter-exit",
                "cwd": ws.root,
                "tool_input": { "command": command },
                "tool_response": {
                    "stdout": stdout,
                    "stderr": "",
                    "interrupted": false,
                    "isImage": false,
                    "exitCode": exit_code,
                }
            });
            claude_bash(&ws, &input)
        };

        // 1. `flutter test` with non-zero exitCode: preserves failure detail,
        //    exitCode in updatedToolOutput, `· exit 1` footer, and exact archive.
        let mut flutter_test = String::new();
        for i in 1..=140 {
            flutter_test.push_str(&format!(
                "00:{:02} +{i}: test/widgets/item_{i:03}_test.dart: widget_{i:03} renders cleanly\n",
                i % 60
            ));
        }
        flutter_test.push_str(
            "\
00:25 +140 -1: test/checkout_test.dart: rejects negative totals [E]
  Expected: <42>
    Actual: <-1>
  test/checkout_test.dart 28:7  main.<fn>
  package:flutter_test/src/widget_tester.dart 145:5  WidgetTester.pumpWidget
00:26 +140 -1: Some tests failed.
",
        );
        assert!(flutter_test.len() > 6_000);
        let reply = post_bash_with_exit("flutter test", &flutter_test, 1)
            .expect("failing flutter test compacted");
        let updated = &reply["hookSpecificOutput"]["updatedToolOutput"];
        assert_eq!(updated["exitCode"], 1);
        let shown = updated["stdout"].as_str().unwrap();
        assert!(shown.contains("rejects negative totals"), "{shown}");
        assert!(shown.contains("Expected: <42>"), "{shown}");
        assert!(shown.contains("· exit 1]"), "{shown}");
        assert!(shown.len() * 3 < flutter_test.len(), "{shown}");
        let id = run_id_from(shown);
        let rec: Value = serde_json::from_slice(
            &fs::read(ws.state.join("runs").join(&id).join("record.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(rec["status"], 1);
        assert_archive_exact_and_accounted(&ws, shown, &flutter_test);

        // 2. `dart analyze` & `flutter --no-color analyze` with non-zero exit
        //    and pipe: groups findings by rule and keeps `· exit 1`.
        let mut analyze = String::from("Analyzing app...\n\n");
        for i in 1..=90 {
            analyze.push_str(&format!(
                "   info • Prefer const with constant constructors • lib/ui/card_{i:02}.dart:{}:12 • prefer_const_constructors\n",
                10 + i
            ));
        }
        analyze.push_str(
            "  error • The argument type 'String' can't be assigned to 'int' • lib/billing/total.dart:44:19 • argument_type_not_assignable\n\n91 issues found. (ran in 2.4s)\n",
        );
        assert!(analyze.len() > 6_000);
        for cmd in ["dart analyze | head -n 500", "flutter --no-color analyze"] {
            let reply = post_bash_with_exit(cmd, &analyze, 1)
                .unwrap_or_else(|| panic!("{cmd} should compact"));
            let updated = &reply["hookSpecificOutput"]["updatedToolOutput"];
            assert_eq!(updated["exitCode"], 1, "{cmd}");
            let shown = updated["stdout"].as_str().unwrap();
            assert!(
                shown.contains("argument_type_not_assignable"),
                "{cmd}: {shown}"
            );
            assert!(
                shown.contains("prefer_const_constructors"),
                "{cmd}: {shown}"
            );
            assert!(
                shown.contains("lib/billing/total.dart:44"),
                "{cmd}: {shown}"
            );
            assert!(shown.contains("· exit 1]"), "{cmd}: {shown}");
            assert!(shown.len() * 3 < analyze.len(), "{cmd}: {shown}");
            assert_archive_exact_and_accounted(&ws, shown, &analyze);
        }

        // 3. `dart pub deps` & `flutter pub deps`: deduplicates repeated subtrees.
        let mut pub_deps = String::from("Dart SDK 3.7.0\nFlutter SDK 3.29.0\nshop_app 1.0.0\n");
        for i in 1..=35 {
            pub_deps.push_str(&format!(
                "|-- feature_{i:02} 1.0.0\n|   |-- shared_core 2.1.0\n|   |   |-- meta 1.16.0\n|   |   |-- collection 1.19.1\n|   |   '-- async 2.12.0\n|   '-- http 1.3.0\n"
            ));
        }
        pub_deps.push_str("'-- logger 2.5.0\n");
        assert!(pub_deps.len() > 4_096);
        for cmd in [
            "dart pub deps",
            "flutter pub deps | head -n 500",
            "flutter --no-color pub deps",
            "flutter --no-color pub deps | head -n 500",
            "dart --suppress-analytics pub deps",
        ] {
            let shown =
                post_bash(&ws, cmd, &pub_deps).unwrap_or_else(|| panic!("{cmd} should compact"));
            assert!(shown.contains("shared_core 2.1.0"), "{cmd}: {shown}");
            assert!(shown.contains("[stdout:"), "{cmd}: {shown}");
            assert!(shown.len() * 2 < pub_deps.len(), "{cmd}: {shown}");
            assert_archive_exact_and_accounted(&ws, &shown, &pub_deps);
        }
        assert_eq!(
            dart_flutter_kind(&["flutter", "--no-color", "pub", "deps"]),
            Some("pub-deps")
        );

        // 4. Machine formats stay rejected from dart/flutter planning.
        for rejected in [
            &["dart", "analyze", "--format=machine"][..],
            &["flutter", "analyze", "--write=out.txt"][..],
            &["dart", "test", "--machine"][..],
            &["flutter", "test", "--reporter=json"][..],
            &["dart", "pub", "deps", "--json"][..],
            &["flutter", "pub", "deps", "--json"][..],
            &["flutter", "--no-color", "pub", "deps", "--json"][..],
        ] {
            assert_eq!(dart_flutter_kind(rejected), None, "{rejected:?}");
        }

        // 5. Leading `JUSTLESS_DISABLE=<non-empty, non-0>` (direct or after `env`)
        //    passes through `claude_bash` untouched; `JUSTLESS_DISABLE=0` still compacts.
        for disabled_cmd in [
            "JUSTLESS_DISABLE=1 flutter pub deps",
            "FOO=1 JUSTLESS_DISABLE=true flutter pub deps",
            "env JUSTLESS_DISABLE=1 flutter pub deps",
            "env -i JUSTLESS_DISABLE=1 flutter pub deps",
            "export JUSTLESS_DISABLE=1 && flutter pub deps",
        ] {
            assert!(
                post_bash(&ws, disabled_cmd, &pub_deps).is_none(),
                "{disabled_cmd} should pass through untouched"
            );
        }
        assert!(
            post_bash(&ws, "JUSTLESS_DISABLE=0 flutter pub deps", &pub_deps).is_some(),
            "JUSTLESS_DISABLE=0 should still compact"
        );

        // 6. `lossless_only = true` suppresses lossy post-formatters (deptree,
        //    logview, helm/cli views, and strict-pipe `floor::compact`).
        fs::write(ws.root.join(".justless.toml"), "lossless_only = true\n").unwrap();
        assert!(
            post_bash(&ws, "flutter pub deps", &pub_deps).is_none(),
            "lossless_only must skip lossy deptree post-formatter"
        );
        assert!(
            post_bash(&ws, "flutter pub deps | head -n 500", &pub_deps).is_none(),
            "lossless_only must skip floor::compact on strict pipes"
        );
    }

    #[test]
    fn justless_disable_kill_switch_covers_timeout_multi_export_loose_and_compound_shells() {
        let (_dir, ws) = test_workspace("");
        let mut noisy = String::new();
        for i in 1..=200 {
            noisy.push_str(&format!(
                "2026-01-15T10:00:{:02}Z INFO worker processed batch item={i:04} ok=true\n",
                i % 60
            ));
        }
        assert!(noisy.len() > 8_000);

        // All 6 compound/wrapper JUSTLESS_DISABLE=1 forms MUST pass through untouched.
        for disabled_cmd in [
            "timeout -s TERM 10 env JUSTLESS_DISABLE=1 python3 report.py",
            "timeout -k 5s --signal KILL 30 env JUSTLESS_DISABLE=1 python3 report.py",
            "export FOO JUSTLESS_DISABLE=1 && python3 report.py",
            "export FOO BAR=2 JUSTLESS_DISABLE=1; python3 report.py",
            "# disable compaction for this run\nJUSTLESS_DISABLE=1 python3 report.py",
            "(JUSTLESS_DISABLE=1 python3 report.py)",
            "if true; then export FOO JUSTLESS_DISABLE=1; python3 report.py; fi",
            "JUSTLESS_DISABLE=1 python3 - <<'EOF'\nprint('hi')\nEOF",
            "out=$(JUSTLESS_DISABLE=1 python3 report.py); echo \"$out\"",
        ] {
            assert!(
                command_disables_justless(disabled_cmd),
                "command_disables_justless should be true for: {disabled_cmd}"
            );
            assert!(
                post_bash(&ws, disabled_cmd, &noisy).is_none(),
                "claude_bash should pass through untouched for: {disabled_cmd}"
            );
            assert!(
                unknown_plan(disabled_cmd).is_none(),
                "unknown_plan should return None for: {disabled_cmd}"
            );
        }

        // `loose` itself returns `None` directly when a stage disables Justless.
        let disabled_stage = vec![(
            vec![
                "timeout".to_owned(),
                "-s".to_owned(),
                "TERM".to_owned(),
                "10".to_owned(),
                "env".to_owned(),
                "JUSTLESS_DISABLE=1".to_owned(),
                "python3".to_owned(),
                "report.py".to_owned(),
            ],
            false,
        )];
        assert!(loose(&disabled_stage, true).is_none());

        // Non-kill-switch controls (comment text, heredoc body, single-quoted arg, `=0`)
        // MUST NOT trigger false positives.
        for enabled_cmd in [
            "# JUSTLESS_DISABLE=1\npython3 report.py",
            "python3 - <<'EOF'\nJUSTLESS_DISABLE=1\nEOF",
            "echo 'JUSTLESS_DISABLE=1'; python3 report.py",
            "JUSTLESS_DISABLE=0 python3 report.py",
            "export FOO JUSTLESS_DISABLE=0 && python3 report.py",
        ] {
            assert!(
                !command_disables_justless(enabled_cmd),
                "false positive in command_disables_justless for: {enabled_cmd}"
            );
            assert!(
                post_bash(&ws, enabled_cmd, &noisy).is_some(),
                "claude_bash should still compact: {enabled_cmd}"
            );
        }
    }

    #[test]
    fn postroute_kill_switch_and_exclude_commands_cover_paths_env_flags_declare_and_compounds() {
        let (_dir, ws) = test_workspace("exclude_commands = [\"python3\"]\n");
        let exclusions = crate::rewrite::Exclusions::of(&ws).unwrap();
        let mut noisy = String::new();
        for i in 1..=200 {
            noisy.push_str(&format!(
                "2026-01-15T10:00:{:02}Z INFO worker processed batch item={i:04} ok=true\n",
                i % 60
            ));
        }

        // Kill-switch forms with absolute wrapper paths, env -P/-S, and declare/typeset.
        for disabled_cmd in [
            "/usr/bin/env JUSTLESS_DISABLE=1 python3 report.py",
            "/usr/bin/timeout 30 JUSTLESS_DISABLE=1 python3 report.py",
            "env -P /usr/bin JUSTLESS_DISABLE=1 python3 report.py",
            "env -S \"FOO=1 JUSTLESS_DISABLE=1 python3 report.py\"",
            "declare -x JUSTLESS_DISABLE=1 && python3 report.py",
            "typeset -x JUSTLESS_DISABLE=1; python3 report.py",
        ] {
            assert!(
                command_disables_justless(disabled_cmd),
                "command_disables_justless should be true for: {disabled_cmd}"
            );
        }

        // Single-quoted empty or `0` in a subshell must NOT falsely trigger the kill-switch.
        for enabled_cmd in [
            "(JUSTLESS_DISABLE='0' python3 report.py)",
            "(JUSTLESS_DISABLE='' python3 report.py)",
        ] {
            assert!(
                !command_disables_justless(enabled_cmd),
                "false positive in command_disables_justless for: {enabled_cmd}"
            );
        }

        // `exclude_commands` must also hold in loops, subshells, if blocks, and `env -u` pipes.
        for excluded_cmd in [
            "(python3 report.py)",
            "if true; then python3 report.py; fi",
            "for i in 1; do python3 report.py; done",
            "env -u FOO python3 report.py | head -n 50",
        ] {
            assert!(
                excluded(&exclusions, excluded_cmd),
                "excluded should be true for: {excluded_cmd}"
            );
            assert!(
                post_bash(&ws, excluded_cmd, &noisy).is_none(),
                "claude_bash must not compact excluded command: {excluded_cmd}"
            );
        }
    }

    #[test]
    fn post_run_csvview_compacts_csv_and_tsv_with_redaction_and_skips_file_readers() {
        let (_dir, ws) = test_workspace("");

        // 1. Large CSV export exceeding budget -> Tier-2 bounded schema + head/tail
        //    + `[stdout:A-B]` elision, with secret redaction and exact archive replay.
        let token = format!("{}{}Ab3Cd4Ef5Gh6Ij7Kl8Mn9Op0Qr1St2Uv3Wx4", "gh", "p_");
        let mut large_csv = String::from("id,region,env,status,latency_ms,amount_usd,note\n");
        for i in 1..=260 {
            let note = if i == 2 {
                format!("token={token}")
            } else {
                format!("order-{i:04}-processed-successfully")
            };
            large_csv.push_str(&format!(
                "{i},us-east-1,prod,ok,{},{:.2},{note}\n",
                12 + (i % 80),
                10.5 + (i as f64) * 0.25
            ));
        }
        assert!(large_csv.len() > 12_000);

        let shown = post_bash(&ws, "psql --csv -c 'SELECT * FROM orders'", &large_csv)
            .expect("large CSV command output should compact via csvview");
        assert!(
            shown.starts_with("[CSV 260 rows × 7 cols · exact data in full log]\n"),
            "{shown}"
        );
        assert!(shown.contains("[stdout:"), "{shown}");
        assert!(shown.contains("region=us-east-1"), "{shown}");
        assert!(shown.contains("[justless run-"), "{shown}");
        assert!(
            !shown.contains(&token),
            "secret must be redacted in csvview output: {shown}"
        );
        assert!(shown.len() * 3 < large_csv.len(), "{shown}");
        assert_archive_exact_and_accounted(&ws, &shown, &large_csv);

        // 2. Medium CSV with constant/default columns -> Tier-1 bijective CSV view.
        let mut medium_csv = String::from(
            "\"id\",\"region\",\"environment\",\"service\",\"tier\",\"status\",\"note\"\n",
        );
        for i in 1..=70 {
            medium_csv.push_str(&format!(
                "\"{i}\",\"us-east-1\",\"production\",\"billing-api\",\"gold\",\"ok\",\"item-{i:02}\"\n"
            ));
        }
        assert!(medium_csv.len() > 4_096);
        let tier1 = post_bash(&ws, "duckdb -csv -c 'SELECT * FROM items'", &medium_csv)
            .expect("medium CSV command output should compact via Tier-1 csvview");
        assert!(tier1.starts_with("[CSV 70 rows × 7 cols"), "{tier1}");
        assert!(tier1.contains("region=us-east-1"), "{tier1}");
        assert!(tier1.len() * 2 < medium_csv.len(), "{tier1}");
        assert_archive_exact_and_accounted(&ws, &tier1, &medium_csv);

        // 3. Large TSV output -> `[TSV ...]` compaction.
        let mut large_tsv = String::from("id\tregion\tenv\tstatus\towner\tnotes\n");
        for i in 1..=260 {
            large_tsv.push_str(&format!(
                "{i}\tus-west-2\tstaging\tready\tplatform\trecord-payload-{i:04}-ok\n"
            ));
        }
        let tsv_shown = post_bash(&ws, "sqlite3 -tabs app.db 'SELECT * FROM jobs'", &large_tsv)
            .expect("large TSV command output should compact via csvview");
        assert!(
            tsv_shown.starts_with("[TSV 260 rows × 6 cols · exact data in full log]\n"),
            "{tsv_shown}"
        );
        assert!(tsv_shown.contains("[stdout:"), "{tsv_shown}");
        assert_archive_exact_and_accounted(&ws, &tsv_shown, &large_tsv);

        // 4. Persisted unknown CSV command output (saved to `tool-results/`) still
        //    compacts via csvview within Claude Code's 2,000-char preview budget.
        let tr_dir = ws.root.join("tool-results");
        fs::create_dir_all(&tr_dir).unwrap();
        let persisted = tr_dir.join("csv_dump.txt");
        fs::write(&persisted, &large_csv).unwrap();
        let preview_head: String = large_csv.chars().take(PREVIEW_CHARS).collect();
        let persisted_input = json!({
            "hook_event_name": "PostToolUse",
            "tool_name": "Bash",
            "session_id": "unit-csv-persisted",
            "cwd": ws.root,
            "tool_input": { "command": "psql --csv -c 'SELECT * FROM orders'" },
            "tool_response": {
                "stdout": preview_head,
                "stderr": "",
                "interrupted": false,
                "isImage": false,
                "persistedOutputPath": persisted,
                "persistedOutputSize": large_csv.len(),
            }
        });
        let persisted_reply = claude_bash(&ws, &persisted_input)
            .expect("persisted CSV output should compact via csvview");
        let persisted_out = persisted_reply["hookSpecificOutput"]["updatedToolOutput"]["stdout"]
            .as_str()
            .unwrap();
        assert!(
            persisted_out.starts_with("[CSV 260 rows × 7 cols"),
            "{persisted_out}"
        );
        assert!(
            persisted_out.len() <= PREVIEW_CHARS,
            "{} > {PREVIEW_CHARS}",
            persisted_out.len()
        );
        assert!(
            !persisted_out.contains(&token),
            "persisted csvview must redact secrets: {persisted_out}"
        );

        // 5. Direct file readers (`cat data.csv`) must NOT be routed through csvview.
        fs::write(ws.root.join("data.csv"), &large_csv).unwrap();
        assert_eq!(
            post_bash(&ws, "cat data.csv", &large_csv),
            None,
            "file reader `cat data.csv` must not be replaced by csvview"
        );
    }

    fn post_bash_status(
        ws: &Workspace,
        command: &str,
        stdout: &str,
        status: i32,
    ) -> Option<String> {
        let input = json!({
            "hook_event_name": "PostToolUse",
            "tool_name": "Bash",
            "session_id": "unit-postroute-parity",
            "cwd": ws.root,
            "tool_input": { "command": command },
            "tool_response": {
                "stdout": stdout,
                "stderr": "",
                "interrupted": false,
                "isImage": false,
                "exitCode": status,
            }
        });
        claude_bash(ws, &input)?["hookSpecificOutput"]["updatedToolOutput"]["stdout"]
            .as_str()
            .map(str::to_owned)
    }

    #[test]
    fn post_run_security_and_wave_linters_compact_without_leaking_secrets() {
        let (_dir, ws) = test_workspace("");

        // 1. `trivy fs .` table vulnerabilities with CRITICAL pinned ahead of HIGH/MEDIUM/LOW.
        let mut trivy_fs = String::from(
            "\
2026-12-27T09:00:00Z\tINFO\t[vuln] Vulnerability scanning is enabled
2026-12-27T09:00:01Z\tINFO\tNumber of language-specific files\tnum=2

web/package-lock.json (npm)
===========================
Total: 14 (UNKNOWN: 0, LOW: 4, MEDIUM: 4, HIGH: 5, CRITICAL: 1)

┌──────────────────┬────────────────┬──────────┬────────┬───────────────────┬───────────────┬──────────────────────────────────────────────┐
│     Library      │ Vulnerability  │ Severity │ Status │ Installed Version │ Fixed Version │                    Title                     │
├──────────────────┼────────────────┼──────────┼────────┼───────────────────┼───────────────┼──────────────────────────────────────────────┤
│ axios            │ CVE-2023-45857 │ CRITICAL │ fixed  │ 0.27.2            │ 1.6.0         │ axios: CSRF vulnerability exposing XSRF      │
│                  │                │          │        │                   │               │ https://avd.aquasec.com/nvd/cve-2023-45857   │
",
        );
        for i in 0..13 {
            let sev = match i % 3 {
                0 => "HIGH    ",
                1 => "MEDIUM  ",
                _ => "LOW     ",
            };
            trivy_fs.push_str(&format!(
                "\
├──────────────────┼────────────────┼──────────┼────────┼───────────────────┼───────────────┼──────────────────────────────────────────────┤
│ pkg-lib-{i:02}       │ CVE-2024-{:05} │ {sev} │ fixed  │ 1.0.{i:<13} │ 1.1.0         │ pkg-lib-{i:02}: vulnerability detail text    │
│                  │                │          │        │                   │               │ https://avd.aquasec.com/nvd/cve-2024-{:05}   │
",
                10000 + i,
                10000 + i
            ));
        }
        trivy_fs.push_str(
            "└──────────────────┴────────────────┴──────────┴────────┴───────────────────┴───────────────┴──────────────────────────────────────────────┘\n",
        );
        assert!(trivy_fs.len() > 4_096, "len={}", trivy_fs.len());
        let shown = post_bash_status(&ws, "trivy fs .", &trivy_fs, 1)
            .expect("trivy fs should compact via postroute");
        assert!(shown.contains("trivy fs: 14 finding(s)"), "{shown}");
        assert!(shown.contains("CVE-2023-45857"), "{shown}");
        assert!(shown.contains("[CRITICAL]"), "{shown}");
        assert!(!shown.contains("https://avd.aquasec.com"), "{shown}");
        assert!(shown.contains("· exit 1]"), "{shown}");
        assert!(shown.len() * 3 < trivy_fs.len(), "{shown}");
        assert_archive_exact_and_accounted(&ws, &shown, &trivy_fs);

        // 2. `trivy config .` with misconfigs + secrets section MUST NEVER echo raw secret snippet.
        let custom_trivy_secret = ["TRIVY_RAW_", "UNMATCHED_SECRET_", "9988776655"].concat();
        let mut trivy_cfg = String::from(
            "\
2026-12-27T09:00:00Z\tINFO\t[misconfig] Misconfiguration scanning is enabled
2026-12-27T09:00:00Z\tINFO\t[secret] Secret scanning is enabled

infra/storage.tf (terraform)
============================
Tests: 20 (SUCCESSES: 10, FAILURES: 10)
Failures: 10 (UNKNOWN: 0, LOW: 0, MEDIUM: 0, HIGH: 10, CRITICAL: 0)
",
        );
        for i in 1..=10 {
            trivy_cfg.push_str(&format!(
                "\n\
AVD-AWS-0086 (HIGH): S3 Bucket does not block public access
═══════════════════════════════════════════════════════════
Public access to S3 buckets should be blocked to prevent unauthorized reads.

See https://avd.aquasec.com/misconfig/avd-aws-0086
───────────────────────────────────────────────────────────
 infra/storage_{i:02}.tf:12-24
───────────────────────────────────────────────────────────
  12 ┌ resource \"aws_s3_bucket\" \"assets_{i:02}\" {{
  13 │   bucket = \"acme-assets-{i:02}\"
  24 └ }}
───────────────────────────────────────────────────────────
"
            ));
        }
        trivy_cfg.push_str(&format!(
            "\n\
config.env (secrets)
====================
Total: 1 (UNKNOWN: 0, LOW: 0, MEDIUM: 0, HIGH: 1, CRITICAL: 0)

HIGH: Custom Key (custom-secret-rule)
═════════════════════════════════════
Hardcoded custom credential
─────────────────────────────────────
 config.env:4
─────────────────────────────────────
   4 [ {custom_trivy_secret}
─────────────────────────────────────
"
        ));
        assert!(trivy_cfg.len() > 4_096);
        let shown = post_bash_status(&ws, "trivy config .", &trivy_cfg, 1)
            .expect("trivy config should compact");
        assert!(shown.contains("AVD-AWS-0086"), "{shown}");
        assert!(shown.contains("custom-secret-rule"), "{shown}");
        assert!(shown.contains("config.env:4 [stdout:"), "{shown}");
        assert!(
            !shown.contains(&custom_trivy_secret),
            "trivy config leaked raw secret snippet:\n{shown}"
        );
        assert_archive_exact_and_accounted(&ws, &shown, &trivy_cfg);

        // 3. `gitleaks detect -v` (direct AND tailed without banner!) MUST NEVER echo raw secrets,
        //    even for arbitrary custom secrets unknown to `justless_core::redact`.
        let custom_leak = ["CUSTOM_RAW_", "LEAK_PAYLOAD_", "ALPHA987654"].concat();
        let vendor_leak = ["ghp_", "1234567890abcdef", "1234567890abcdef1234"].concat();
        let mut gitleaks = String::from(
            "\
    ○
    │╲
    │ ○
    ○ ░
    ░    gitleaks

",
        );
        for i in 1..=16 {
            let (sec, rule) = if i % 2 == 0 {
                (&vendor_leak, "github-pat")
            } else {
                (&custom_leak, "generic-api-key")
            };
            gitleaks.push_str(&format!(
                "\
Finding:     API_SECRET_{i:02}={sec}
Secret:      {sec}
RuleID:      {rule}
Entropy:     4.512345
File:        config/service_{i:02}.env
Line:        {line}
Commit:      9f8e7d6c5b4a3210fedcba9876543210abcdef{i:02}
Author:      Alice Dev
Email:       alice@example.com
Date:        2026-12-20T10:15:{i:02}Z
Message:     commit message with extra padding for realistic output size #{i:02}
Fingerprint: a1b2c3d4{i:02}:config/service_{i:02}.env:{rule}:{line}

",
                line = 10 + i
            ));
        }
        gitleaks.push_str(
            "\
9:22AM INF 42 commits scanned.
9:22AM INF scan completed in 182ms
9:22AM WRN leaks found: 16
",
        );
        assert!(gitleaks.len() > 4_096, "len={}", gitleaks.len());
        for cmd in [
            "gitleaks detect -v",
            "gitleaks detect -v | tail -n 300",
            "gitleaks protect --staged -v",
        ] {
            let shown = post_bash_status(&ws, cmd, &gitleaks, 1)
                .unwrap_or_else(|| panic!("{cmd} should compact"));
            assert!(shown.contains("16 finding(s)"), "{cmd}: {shown}");
            assert!(shown.contains("generic-api-key"), "{cmd}: {shown}");
            assert!(shown.contains("github-pat"), "{cmd}: {shown}");
            assert!(shown.contains("· exit 1]"), "{cmd}: {shown}");
            assert!(
                !shown.contains(&custom_leak) && !shown.contains(&vendor_leak),
                "{cmd} leaked raw secret:\n{shown}"
            );
            assert!(
                !shown.contains("Finding:") && !shown.contains("Secret:"),
                "{cmd} echoed raw gitleaks secret field:\n{shown}"
            );
            assert!(shown.len() * 3 < gitleaks.len(), "{cmd}: {shown}");
            assert_archive_exact_and_accounted(&ws, &shown, &gitleaks);
        }

        // 4. `checkov` (default AND `--output cli | head -n 500`).
        let mut checkov = String::from(
            "\
terraform scan results:

Passed checks: 42, Failed checks: 14, Skipped checks: 0
",
        );
        for i in 1..=14 {
            checkov.push_str(&format!(
                "\n\
Check: CKV_AWS_18: \"Ensure the S3 bucket has access logging enabled\"
\tFAILED for resource: aws_s3_bucket.logs_{i:02}
\tFile: /infra/s3_{i:02}.tf:1-14
\tGuide: https://docs.prismacloud.io/aws/s3-13-enable-logging

\t\t1  | resource \"aws_s3_bucket\" \"logs_{i:02}\" {{
\t\t2  |   bucket = \"acme-logs-{i:02}\"
\t\t14 | }}
"
            ));
        }
        assert!(checkov.len() > 4_096);
        for cmd in ["checkov -d .", "checkov --output cli -d . | head -n 500"] {
            assert!(plan(cmd).is_some(), "plan should accept {cmd}");
            let shown = post_bash_status(&ws, cmd, &checkov, 1)
                .unwrap_or_else(|| panic!("{cmd} should compact"));
            assert!(shown.contains("checkov: 14 finding(s)"), "{cmd}: {shown}");
            assert!(shown.contains("CKV_AWS_18 ×14"), "{cmd}: {shown}");
            assert!(shown.len() * 4 < checkov.len(), "{cmd}: {shown}");
            assert_archive_exact_and_accounted(&ws, &shown, &checkov);
        }

        // 5. `detekt` grouped rulesets.
        let mut detekt = String::from("potential-bugs - 40min debt\n");
        for i in 1..=45 {
            detekt.push_str(&format!(
                "\tUnsafeCast - [cast] at /repo/src/main/kotlin/com/acme/Parser{i:02}.kt:{}:12 - Signature=Parser{i:02}.kt$Parser{i:02}$parse\n",
                10 + i
            ));
        }
        detekt.push_str(
            "\nOverall debt: 40min\npotential-bugs - 45 findings\nAnalysis failed with 45 weighted issues.\n",
        );
        assert!(detekt.len() > 4_096);
        let shown = post_bash_status(&ws, "detekt -i src/", &detekt, 2)
            .expect("detekt should compact via postroute");
        assert!(shown.contains("detekt: 45 finding(s)"), "{shown}");
        assert!(shown.contains("potential-bugs/UnsafeCast ×45"), "{shown}");
        assert!(shown.contains("· exit 2]"), "{shown}");
        assert_archive_exact_and_accounted(&ws, &shown, &detekt);

        // 6. `oxlint` graphical diagnostics.
        let mut oxlint = String::new();
        for i in 1..=25 {
            oxlint.push_str(&format!(
                "\
  × typescript-eslint(no-explicit-any): Unexpected `any`. Specify a different type.
   ╭─[src/mod_{i:02}.ts:14:20]
 13 │ export function parse_{i:02}(
 14 │   payload: any,
    ·            ───
 15 │ ): void {{}}
    ╰────
  help: Use `unknown` instead.

"
            ));
        }
        oxlint.push_str(
            "Found 0 warnings and 25 errors.\nFinished in 12ms on 84 files with 92 rules using 8 threads.\n",
        );
        assert!(oxlint.len() > 4_096);
        let shown = post_bash_status(&ws, "oxlint src/", &oxlint, 1)
            .expect("oxlint should compact via postroute");
        assert!(shown.contains("oxlint: 25 finding(s)"), "{shown}");
        assert!(
            shown.contains("typescript-eslint(no-explicit-any) ×25"),
            "{shown}"
        );
        assert!(shown.len() * 4 < oxlint.len(), "{shown}");
        assert_archive_exact_and_accounted(&ws, &shown, &oxlint);

        // 7. `helm lint | tail -n 120` (tailed so `==> Linting` header is gone;
        //    format_lint resolves `Tool::HelmLint` and compacts cleanly!).
        let mut helm_lint = String::new();
        for i in 1..=80 {
            helm_lint.push_str(&format!(
                "[WARNING] templates/deploy-{i:02}.yaml: object name does not conform to Kubernetes naming requirements (entry {i:02})\n"
            ));
        }
        helm_lint.push_str(
            "[ERROR] templates/service.yaml: parse error at (app/templates/service.yaml:14): unclosed action\n\
             Error: 1 chart(s) linted, 1 chart(s) failed\n",
        );
        assert!(helm_lint.len() > 4_096);
        let shown = post_bash_status(&ws, "helm lint charts/app | tail -n 120", &helm_lint, 1)
            .expect("tailed helm lint should compact via Tool::HelmLint");
        assert!(shown.contains("helm lint: 81 finding(s)"), "{shown}");
        assert!(shown.contains("templates/service.yaml"), "{shown}");
        assert_archive_exact_and_accounted(&ws, &shown, &helm_lint);

        // 8. Verify `lint_target` covers Wave-6 & security linters uniformly.
        for (cmd, expected_tag) in [
            (&["trivy", "fs", "."][..], "trivy"),
            (&["trivy", "config", "."][..], "trivy"),
            (&["trivy", "repo", "https://example.com/r"][..], "trivy"),
            (&["gitleaks", "detect", "-v"][..], "gitleaks"),
            (&["gitleaks", "protect", "--staged"][..], "gitleaks"),
            (&["checkov", "--output", "cli", "-d", "."][..], "checkov"),
            (&["detekt", "-i", "src/"][..], "detekt"),
            (&["oxlint", "src/"][..], "profile-lint"),
            (&["tflint", "-f", "compact"][..], "profile-lint"),
            (&["bandit", "-r", "src/"][..], "profile-lint"),
            (&["semgrep", "scan", "--config", "auto"][..], "profile-lint"),
            (&["helm", "lint", "charts/app"][..], "profile-lint"),
            (&["cargo", "deny", "check"][..], "profile-lint"),
            (&["flutter", "--no-color", "analyze"][..], "dart-analyze"),
            (&["phpstan", "analyse", "src"][..], "phpstan"),
            (&["sqlfluff", "lint", "sql/"][..], "sqlfluff"),
            (&["mix", "credo"][..], "credo"),
            (&["actionlint"][..], "actionlint"),
        ] {
            assert_eq!(
                lint_target(cmd).map(LintTarget::tag),
                Some(expected_tag),
                "{cmd:?}"
            );
        }
    }

    #[test]
    fn post_run_polyglot_test_runners_compact_bazel_rails_zig_mocha_and_all_15_planned() {
        let (_dir, ws) = test_workspace("");

        // 1. `bazel test //...` (and `bazelisk test //... | head -n 500`).
        let mut bazel = String::from(
            "\
INFO: Analyzed 120 targets (42 packages loaded, 1840 targets configured).
INFO: Found 120 test targets...
FAIL: //services/orders:checkout_test (see /private/var/tmp/_bazel/testlogs/orders/checkout_test/test.log)
INFO: From Testing //services/orders:checkout_test:
==================== Test output for //services/orders:checkout_test:
[  FAILED  ] OrderTest.AppliesVat (3 ms)
services/orders/checkout_test.cc:42: Failure
Expected: 120
Actual: 100
================================================================================
",
        );
        for i in 1..=90 {
            bazel.push_str(&format!(
                "//services/billing:tax_test_{i:02}                                          PASSED in 0.4s\n"
            ));
        }
        bazel.push_str(
            "\
//services/orders:checkout_test                                          FAILED in 1.4s
  /private/var/tmp/_bazel/testlogs/orders/checkout_test/test.log
Executed 91 out of 91 tests: 90 tests pass and 1 fails locally.
",
        );
        assert!(bazel.len() > 4_096);
        for cmd in ["bazel test //...", "bazelisk test //... | head -n 500"] {
            assert!(plan(cmd).is_some(), "plan should accept {cmd}");
            let shown = post_bash_status(&ws, cmd, &bazel, 3)
                .unwrap_or_else(|| panic!("{cmd} should compact"));
            assert!(
                shown.contains("1 reported failing test(s)"),
                "{cmd}: {shown}"
            );
            assert!(
                shown.contains("//services/orders:checkout_test"),
                "{cmd}: {shown}"
            );
            assert!(shown.contains("· exit 3]"), "{cmd}: {shown}");
            assert!(shown.len() * 4 < bazel.len(), "{cmd}: {shown}");
            assert_archive_exact_and_accounted(&ws, &shown, &bazel);
        }

        // 2. `rails test`, `rails test:models`, and `ruby -Itest test/models/order_test.rb`.
        let mut minitest = String::from(
            "\
Running 120 tests in a single process (parallelization threshold is 50)
Run options: --seed 42109

# Running:

",
        );
        for i in 1..=118 {
            minitest.push_str(&format!("OrderTest#test_ok_scenario_{i:03} = 0.01 s = .\n"));
        }
        minitest.push_str(
            "\n\
Finished in 4.123456s, 29.1011 runs/s, 82.4551 assertions/s.

  1) Failure:
OrderTest#test_applies_vat_eu [test/models/order_test.rb:14]:
Expected: 120
  Actual: 100

  2) Error:
CheckoutTest#test_empty_cart [test/services/checkout_test.rb:28]:
NoMethodError: undefined method `total' for nil
    app/services/checkout.rb:42:in `charge'

120 runs, 240 assertions, 1 failures, 1 errors, 0 skips
",
        );
        assert!(minitest.len() > 4_096);
        for cmd in [
            "rails test",
            "rails test:models",
            "ruby -Itest test/models/order_test.rb | head -n 500",
        ] {
            assert!(plan(cmd).is_some(), "plan should accept {cmd}");
            let shown = post_bash_status(&ws, cmd, &minitest, 1)
                .unwrap_or_else(|| panic!("{cmd} should compact"));
            assert!(
                shown.contains("2 reported failing test(s)"),
                "{cmd}: {shown}"
            );
            assert!(
                shown.contains("OrderTest#test_applies_vat_eu"),
                "{cmd}: {shown}"
            );
            assert!(
                shown.contains("CheckoutTest#test_empty_cart"),
                "{cmd}: {shown}"
            );
            assert!(shown.len() * 4 < minitest.len(), "{cmd}: {shown}");
            assert_archive_exact_and_accounted(&ws, &shown, &minitest);
        }

        // 3. `zig test` and `zig build test`.
        let mut zig = String::new();
        for i in 1..=120 {
            zig.push_str(&format!("{i}/121 test.ok_case_{i:03}_validation...OK\n"));
        }
        zig.push_str(
            "\
121/121 test.calculate_vat_eu...FAIL (TestExpectedEqual)
/workspace/src/tax.zig:42:5: 0x104a2b3c in calculateVat (test)
    return error.TestExpectedEqual;
120 passed; 0 skipped; 1 failed.
",
        );
        assert!(zig.len() > 4_096);
        for cmd in ["zig test src/main.zig", "zig build test"] {
            let shown = post_bash_status(&ws, cmd, &zig, 1)
                .unwrap_or_else(|| panic!("{cmd} should compact"));
            assert!(
                shown.contains("1 reported failing test(s)"),
                "{cmd}: {shown}"
            );
            assert!(shown.contains("TestExpectedEqual"), "{cmd}: {shown}");
            assert!(
                shown.contains("/workspace/src/tax.zig:42:5"),
                "{cmd}: {shown}"
            );
            assert!(shown.len() * 4 < zig.len(), "{cmd}: {shown}");
            assert_archive_exact_and_accounted(&ws, &shown, &zig);
        }

        // 4. `mocha` and `yarn mocha --reporter spec`.
        let mut mocha = String::from("\n  OrderService\n");
        for i in 1..=100 {
            mocha.push_str(&format!(
                "    ✓ computes valid order pricing scenario #{i:03} (2ms)\n"
            ));
        }
        mocha.push_str(
            "\
    1) applies VAT to EU orders

  100 passing (182ms)
  1 failing

  1) OrderService
       applies VAT to EU orders:
     AssertionError: expected 100 to equal 120
      + expected - actual
      -100
      +120
      at Context.<anonymous> (test/orders.test.js:42:14)
      at processImmediate (node:internal/timers:478:21)
",
        );
        assert!(mocha.len() > 4_096);
        for cmd in ["mocha", "yarn mocha --reporter spec"] {
            let shown = post_bash_status(&ws, cmd, &mocha, 1)
                .unwrap_or_else(|| panic!("{cmd} should compact"));
            assert!(
                shown.contains("1 reported failing test(s)"),
                "{cmd}: {shown}"
            );
            assert!(shown.contains("AssertionError"), "{cmd}: {shown}");
            assert!(
                shown.contains("test/orders.test.js:42:14"),
                "{cmd}: {shown}"
            );
            assert!(shown.len() * 4 < mocha.len(), "{cmd}: {shown}");
            assert_archive_exact_and_accounted(&ws, &shown, &mocha);
        }

        // 5. All 15 polyglot test runners are recognized by `plan()` and `polyglot_test_runner()`.
        for cmd in [
            "pytest -v",
            "python3 -m unittest discover",
            "go test ./...",
            "dotnet test",
            "mvn test",
            "./gradlew :app:test",
            "swift test",
            "ctest --output-on-failure",
            "mix test",
            "deno test",
            "flutter --no-color test",
            "bazel test //...",
            "rails test:models",
            "zig test src/main.zig",
            "mocha --reporter spec",
        ] {
            assert!(plan(cmd).is_some(), "plan should accept {cmd}");
            let words: Vec<&str> = cmd.split_whitespace().collect();
            assert!(
                polyglot_test_runner(&words).is_some(),
                "polyglot_test_runner should accept {cmd}"
            );
        }
    }

    #[test]
    fn post_run_cloud_buildkit_cli_deptree_and_logview_wave_parity() {
        let (_dir, ws) = test_workspace("");

        // 1. `terraform validate` / `tofu validate`.
        let mut tf_val = String::new();
        for i in 1..=20 {
            tf_val.push_str(&format!(
                "\
╷
│ Error: Missing required argument
│
│   with aws_s3_bucket.logs_{i:02},
│   on infra/s3_{i:02}.tf line 12, in resource \"aws_s3_bucket\" \"logs_{i:02}\":
│   12: resource \"aws_s3_bucket\" \"logs_{i:02}\" {{
│
│ The argument \"bucket\" is required, but no definition was found.
╵
"
            ));
        }
        assert!(tf_val.len() > 4_096);
        for cmd in ["terraform validate", "tofu validate"] {
            let shown = post_bash_status(&ws, cmd, &tf_val, 1)
                .unwrap_or_else(|| panic!("{cmd} should compact"));
            assert!(
                shown.contains(&format!(
                    "{cmd}: 20 diagnostic(s) (20 error(s), 0 warning(s))"
                )),
                "{cmd}: {shown}"
            );
            assert!(
                shown.contains("error Missing required argument ×20"),
                "{cmd}: {shown}"
            );
            assert!(shown.len() * 6 < tf_val.len(), "{cmd}: {shown}");
            assert_archive_exact_and_accounted(&ws, &shown, &tf_val);
        }

        // 2. `kubectl rollout history deploy/api`.
        let mut rollout = String::from("deployment.apps/api\nREVISION  CHANGE-CAUSE\n");
        for rev in 1..=280 {
            rollout.push_str(&format!("{rev:<10}<none>\n"));
        }
        rollout.push_str(
            "281       kubectl set image deployment/api api=ghcr.io/acme/api:2.1.0 --record=true\n\
             282       <none>\n\
             283       kubectl set image deployment/api api=ghcr.io/acme/api:2.1.1 --record=true\n",
        );
        assert!(rollout.len() > 4_096, "len={}", rollout.len());
        let shown = post_bash(&ws, "kubectl -n prod rollout history deploy/api", &rollout)
            .expect("kubectl rollout history should compact");
        assert!(
            shown.contains(
                "kubectl rollout history: deployment.apps/api (283 revisions, latest=#283)"
            ),
            "{shown}"
        );
        assert!(
            shown.contains("#1..#278 (278 revisions, <none>)"),
            "{shown}"
        );
        assert!(shown.contains("#283  kubectl set image"), "{shown}");
        assert!(shown.len() * 5 < rollout.len(), "{shown}");
        assert_archive_exact_and_accounted(&ws, &shown, &rollout);

        // 3. `aws ec2 describe-instances --output text`, `gcloud sql instances list`, `az aks nodepool list`.
        let mut ec2 = String::new();
        for i in 1..=50 {
            ec2.push_str(&format!(
                "RESERVATIONS\t123456789012\tr-{i:08x}\n\
                 INSTANCES\t0\tx86_64\ti-{i:016x}\tm6i.large\t10.0.1.{i}\n\
                 STATE\t16\trunning\n\
                 TAGS\tName\tapi-node-{i:02}\n"
            ));
        }
        ec2.push_str(
            "RESERVATIONS\t123456789012\tr-deadbeef\n\
             INSTANCES\t0\tx86_64\ti-00000000deadbeef\tc7g.xlarge\t10.0.2.9\n\
             STATE\t80\tstopped\n\
             TAGS\tName\tbatch-worker-01\n",
        );
        assert!(ec2.len() > 4_096);
        let shown = post_bash(&ws, "aws ec2 describe-instances --output text", &ec2)
            .expect("aws ec2 text should compact");
        assert!(shown.contains("i-00000000deadbeef"), "{shown}");
        assert!(shown.contains("running (m6i.large) ×50"), "{shown}");
        assert_archive_exact_and_accounted(&ws, &shown, &ec2);

        let mut sql = String::from(
            "NAME            DATABASE_VERSION  LOCATION       TIER              PRIMARY_ADDRESS  STATUS\n",
        );
        for i in 1..=55 {
            sql.push_str(&format!(
                "pg-prod-{i:02}      POSTGRES_16       us-central1-a  db-custom-4-16384 10.10.0.{i:<3}      RUNNABLE\n"
            ));
        }
        sql.push_str(
            "pg-staging-01   POSTGRES_16       us-central1-b  db-custom-2-8192  10.10.1.9        SUSPENDED\n",
        );
        assert!(sql.len() > 4_096);
        let shown =
            post_bash(&ws, "gcloud sql instances list", &sql).expect("gcloud sql should compact");
        assert!(shown.contains("pg-staging-01"), "{shown}");
        assert!(shown.contains("SUSPENDED"), "{shown}");
        assert_archive_exact_and_accounted(&ws, &shown, &sql);

        let mut aks = String::from(
            "Name        OsType    VmSize           Count    MaxPods    ProvisioningState    Mode\n\
             ----------  --------  ---------------  -------  ---------  -------------------  ------\n",
        );
        for i in 1..=55 {
            aks.push_str(&format!(
                "pool{i:02}      Linux     Standard_D4s_v5  3        110        Succeeded            User\n"
            ));
        }
        aks.push_str(
            "gpupool     Linux     Standard_NC6s    0        30         Failed               User\n",
        );
        assert!(aks.len() > 4_096);
        let shown = post_bash(
            &ws,
            "az aks nodepool list -g prod-rg --cluster-name prod-aks -o table",
            &aks,
        )
        .expect("az aks nodepool list should compact");
        assert!(shown.contains("gpupool"), "{shown}");
        assert!(shown.contains("Failed"), "{shown}");
        assert_archive_exact_and_accounted(&ws, &shown, &aks);

        // 4. Multi-platform BuildKit (`docker buildx build --platform linux/amd64,linux/arm64 .`).
        let mut bk = String::from(
            "\
[+] Building 24.5s (11/11) FINISHED
#1 [internal] load build definition from Dockerfile
#1 DONE 0.1s
#2 [linux/amd64 builder 1/3] FROM docker.io/library/rust:1.91-slim
#2 CACHED
#3 [linux/arm64 builder 1/3] FROM docker.io/library/rust:1.91-slim
#3 CACHED
#4 [linux/amd64 builder 2/3] COPY . .
#4 DONE 0.2s
#5 [linux/arm64 builder 2/3] COPY . .
#5 DONE 0.2s
#6 [linux/amd64 builder 3/3] RUN cargo build --release
#7 [linux/arm64 builder 3/3] RUN cargo build --release
",
        );
        for i in 0..70 {
            bk.push_str(&format!(
                "#6 {:.3}    Compiling dep-crate-{i:03} v1.0.0\n\
                 #7 {:.3}    Compiling dep-crate-{i:03} v1.0.0\n",
                0.2 + i as f64 * 0.05,
                0.3 + i as f64 * 0.06
            ));
        }
        bk.push_str("#6 DONE 18.4s\n#7 DONE 24.1s\n#8 exporting to image\n#8 DONE 1.2s\n");
        assert!(bk.len() > 4_096);
        let bk_cmd = "docker buildx build --platform linux/amd64,linux/arm64 .";
        assert!(
            plan(bk_cmd).is_some(),
            "plan should accept buildkit command"
        );
        let shown = post_bash(&ws, bk_cmd, &bk).expect("multi-platform buildkit should compact");
        assert!(shown.contains("docker buildx build"), "{shown}");
        assert!(shown.contains("RUN cargo build --release"), "{shown}");
        assert!(shown.len() * 4 < bk.len(), "{shown}");
        assert_archive_exact_and_accounted(&ws, &shown, &bk);

        // 5. `pip-audit` and `bundle-audit check` (`cli_views`).
        let mut pip_audit = String::from(
            "\
Found 42 known vulnerabilities in 42 packages
Name           Version  ID                  Fix Versions  Aliases         Description
-------------- -------- ------------------- ------------- --------------- --------------------------------------------------------------------
cryptography   41.0.3   PYSEC-2023-254      41.0.6        CVE-2023-49083  NULL-dereference when loading PKCS7 certificates
                                                                          using malformed ASN.1 input
",
        );
        for i in 1..=41 {
            pip_audit.push_str(&format!(
                "urllib3-{i:02}     1.26.{i:<2}  GHSA-aaaa-bbbb-{i:04} 1.26.19       CVE-2024-{:05}  Proxy-Authorization header leak across cross-origin redirects in urllib3\n\
                                                                                          when following HTTP redirects across different hostnames or schemes\n",
                10000 + i
            ));
        }
        assert!(pip_audit.len() > 8_000, "len={}", pip_audit.len());
        let shown = post_bash_status(&ws, "pip-audit --desc --aliases", &pip_audit, 1)
            .expect("pip-audit should compact");
        assert!(
            shown.contains("cryptography 41.0.3 (PYSEC-2023-254, CVE-2023-49083)"),
            "{shown}"
        );
        assert!(shown.contains("fix: 41.0.6"), "{shown}");
        assert!(shown.len() * 2 < pip_audit.len(), "{shown}");
        assert_archive_exact_and_accounted(&ws, &shown, &pip_audit);

        let mut bundle_audit = String::new();
        for i in 0..24 {
            bundle_audit.push_str(&format!(
                "Name: lowgem-{i:02}\nVersion: 1.0.{i}\nAdvisory: CVE-2024-{:05}\nCriticality: Low\nURL: https://example.test/adv/{i}\nTitle: Minor low-impact disclosure in lowgem-{i:02}\nSolution: upgrade to >= 1.0.99\n\n",
                10000 + i
            ));
        }
        bundle_audit.push_str(
            "\
Name: rack
Version: 2.2.6
CVE: CVE-2024-99999
GHSA: GHSA-2222-3333-4444
Criticality: Critical
URL: https://github.com/advisories/GHSA-2222-3333-4444
Title: Remote code execution in Rack multipart parser
Solution: upgrade to >= 2.2.9

Vulnerabilities found!
",
        );
        assert!(bundle_audit.len() > 4_096);
        let shown = post_bash_status(&ws, "bundle-audit check", &bundle_audit, 1)
            .expect("bundle-audit should compact");
        assert!(
            shown.contains("[critical] rack 2.2.6 (CVE-2024-99999, GHSA-2222-3333-4444)"),
            "{shown}"
        );
        assert_archive_exact_and_accounted(&ws, &shown, &bundle_audit);

        // 6. Wave 29-3 `logview` formats on unrouted commands: CLF HTTP access logs,
        //    non-leading `logfmt`, Rust `tracing`, and Python `uvicorn`.
        let mut tracing_logs = String::new();
        for i in 1..=140 {
            tracing_logs.push_str(&format!(
                "2026-12-27T10:00:{:02}.123456Z  INFO my_app::orders: processed order order_id={i:04} latency_ms={}\n",
                i % 60,
                4 + (i % 9)
            ));
        }
        tracing_logs.push_str(
            "2026-12-27T10:02:21.000000Z ERROR my_app::billing: stripe webhook verification failed\n",
        );
        assert!(tracing_logs.len() > 8_000);
        let shown = post_bash(&ws, "./target/debug/my-server", &tracing_logs)
            .expect("Rust tracing logs should compact via logview");
        assert!(
            shown.contains("stripe webhook verification failed"),
            "{shown}"
        );
        assert!(shown.contains("[stdout:141]"), "{shown}");
        assert!(!shown.contains("[output clipped"), "{shown}");
        assert_archive_exact_and_accounted(&ws, &shown, &tracing_logs);

        let mut uvicorn_logs = String::new();
        for i in 1..=140 {
            uvicorn_logs.push_str(&format!(
                "INFO:     127.0.0.1:{} - \"GET /api/v1/items/{i:04} HTTP/1.1\" 200 OK\n",
                50000 + i
            ));
        }
        uvicorn_logs.push_str(
            "ERROR:    127.0.0.1:59999 - \"POST /api/v1/checkout HTTP/1.1\" 500 Internal Server Error\n",
        );
        assert!(uvicorn_logs.len() > 8_000);
        let shown = post_bash(&ws, "uvicorn app.main:app", &uvicorn_logs)
            .expect("Python uvicorn logs should compact via logview");
        assert!(
            shown.contains("/api/v1/checkout") && shown.contains("500"),
            "{shown}"
        );
        assert!(shown.contains("[stdout:141]"), "{shown}");
        assert!(!shown.contains("[output clipped"), "{shown}");
        assert_archive_exact_and_accounted(&ws, &shown, &uvicorn_logs);
        let mut clf_logs = String::new();
        for i in 1..=120 {
            clf_logs.push_str(&format!(
                "10.0.0.{} - - [25/Nov/2026:10:00:{:02} +0000] \"GET /api/v1/orders/{i:04} HTTP/1.1\" 200 1234 \"-\" \"curl/8.4.0\"\n",
                (i % 200) + 1,
                i % 60
            ));
        }
        clf_logs.push_str(
            "10.0.0.99 - - [25/Nov/2026:10:02:01 +0000] \"POST /api/v1/charge HTTP/1.1\" 502 84 \"-\" \"curl/8.4.0\"\n",
        );
        assert!(clf_logs.len() > 8_000);
        let shown = post_bash(&ws, "python3 replay_access.py", &clf_logs)
            .expect("CLF HTTP access logs should compact via logview");
        assert!(
            shown.contains("/api/v1/charge") && shown.contains("502"),
            "{shown}"
        );
        assert!(shown.contains("[stdout:121]"), "{shown}");
        assert!(!shown.contains("[output clipped"), "{shown}");
        assert_archive_exact_and_accounted(&ws, &shown, &clf_logs);

        let mut logfmt = String::new();
        for i in 1..=140 {
            logfmt.push_str(&format!(
                "component=api level=info msg=\"handled request\" path=/v1/items/{i:04} status=200 latency={}ms\n",
                5 + (i % 15)
            ));
        }
        logfmt.push_str(
            "component=api level=error msg=\"upstream timeout\" path=/v1/charge status=504 latency=3001ms\n",
        );
        assert!(logfmt.len() > 8_000);
        let shown = post_bash(&ws, "python3 worker.py", &logfmt)
            .expect("non-leading logfmt logs should compact via logview");
        assert!(shown.contains("upstream timeout"), "{shown}");
        assert!(shown.contains("[stdout:141]"), "{shown}");
        assert!(!shown.contains("[output clipped"), "{shown}");
        assert_archive_exact_and_accounted(&ws, &shown, &logfmt);

        // 7. Extended `deptree` commands accepted in `plan()`.
        for cmd in [
            "cargo tree",
            "poetry show --tree",
            "composer show --tree",
            "mix deps.tree --format pretty",
            "swift package show-dependencies",
            "dotnet list App.csproj package",
            "mvn -pl core dependency:tree",
            "./gradlew :app:dependencies",
        ] {
            assert!(plan(cmd).is_some(), "plan should accept deptree `{cmd}`");
        }
    }

    #[test]
    fn post_run_negative_machine_format_gating_and_lossless_only() {
        let (_dir, ws) = test_workspace("");

        // 1. Machine-format, watch, and single-revision flags stay strictly out of `plan()`
        //    and out of lint/test/cloud/cli/deptree/buildkit classifiers.
        for rejected in [
            "trivy fs -f json .",
            "trivy fs --format=sarif .",
            "trivy config -o report.txt .",
            "gitleaks detect -f json",
            "gitleaks detect --report-format=sarif",
            "checkov -o json",
            "checkov -o sarif -d .",
            "detekt -r xml:out.xml",
            "oxlint -f json src/",
            "go test -json ./...",
            "pytest --json-report",
            "mocha -R json",
            "bazel test --test_output=streamed //...",
            "rails test --json",
            "zig test --watch src/main.zig",
            "terraform validate -json",
            "tofu validate -json",
            "kubectl rollout history deploy/api -o json",
            "kubectl rollout history deploy/api --revision=4",
            "pip-audit -f json",
            "bundle-audit check -F json",
            "docker build --progress=rawjson .",
            "docker build -q .",
            "poetry show",
            "composer show",
        ] {
            assert!(
                plan(rejected).is_none(),
                "plan() must reject machine/watch/non-display command: {rejected}"
            );
            let words: Vec<&str> = rejected.split_whitespace().collect();
            assert!(
                lint_target(&words).is_none(),
                "lint_target must reject: {rejected}"
            );
            assert!(
                polyglot_test_runner(&words).is_none(),
                "polyglot_test_runner must reject: {rejected}"
            );
            assert!(
                justless_views::cloud_views::kind_tag(&words).is_none(),
                "cloud_views must reject: {rejected}"
            );
            assert!(
                justless_views::cli_views::kind_tag(&words).is_none(),
                "cli_views must reject: {rejected}"
            );
            assert!(
                !justless_views::buildkit::is_build_command(&words),
                "buildkit must reject: {rejected}"
            );
            assert!(
                !is_deptree_command(&words),
                "deptree must reject: {rejected}"
            );
        }

        // 2. Piped machine-format commands recorded via `loose()` collapse to `"sh"`,
        //    never bare `[program]` (preventing dropped flags from triggering reports).
        for piped_machine in [
            "cd infra && checkov -o json | head -n 500",
            "cd web && mocha -R json | python3 tally.py",
            "cd py && pip-audit -f json | python3 tally.py",
            "cd app && detekt -r xml:out.xml | python3 tally.py",
        ] {
            assert_eq!(
                unknown_plan(piped_machine)
                    .map(|p| p.words.join(" "))
                    .as_deref(),
                Some("sh"),
                "loose() must record {piped_machine} as `sh`"
            );
        }

        // 3. End-to-end negative gating: `trivy fs -f json`, `go test -json`,
        //    `terraform validate -json`, and `checkov -o json | head -n 500` NEVER
        //    produce a lint, test, or cloud-view report.
        let mut go_ndjson = String::new();
        for i in 1..=90 {
            go_ndjson.push_str(&format!(
                "{{\"Time\":\"2026-12-27T10:00:{:02}Z\",\"Action\":\"pass\",\"Package\":\"acme/billing\",\"Test\":\"TestCase{i:03}\",\"Elapsed\":0.01}}\n",
                i % 60
            ));
        }
        assert!(go_ndjson.len() > 4_096);
        if let Some(shown) = post_bash(&ws, "go test -json ./...", &go_ndjson) {
            let id = run_id_from(&shown);
            let rec: Value = serde_json::from_slice(
                &fs::read(ws.state.join("runs").join(&id).join("record.json")).unwrap(),
            )
            .unwrap();
            assert!(
                rec["replaced"].is_null(),
                "go test -json must keep the ordinary preview (not replaced):\n{shown}"
            );
            assert!(
                !shown.contains("go test:") && !shown.contains("reported failing test"),
                "go test -json must not use polyglot_tests:\n{shown}"
            );
            assert!(
                shown.contains("[output clipped. Full log retained.]"),
                "go test -json should only get the ordinary clipped preview:\n{shown}"
            );
        }

        let mut checkov_text = String::from(
            "terraform scan results:\n\nPassed checks: 1, Failed checks: 28, Skipped checks: 0\n",
        );
        for i in 1..=28 {
            checkov_text.push_str(&format!(
                "\nCheck: CKV_AWS_18: \"Ensure the S3 bucket has access logging enabled\"\n\tFAILED for resource: aws_s3_bucket.b{i:02}\n\tFile: /infra/s3_{i:02}.tf:1-14\n\tGuide: https://docs.prismacloud.io/aws/s3-13-enable-logging\n\n\t\t1 | resource \"aws_s3_bucket\" \"b{i:02}\" {{}}\n"
            ));
        }
        assert!(checkov_text.len() > 4_096, "len={}", checkov_text.len());
        if let Some(shown) = post_bash(&ws, "checkov -o json | head -n 500", &checkov_text) {
            assert!(
                !shown.contains("checkov: 28 finding(s)"),
                "checkov -o json | head must never emit a checkov lint report:\n{shown}"
            );
        }

        let tf_json = format!(
            "{{\"valid\":false,\"error_count\":20,\"warning_count\":0,\"diagnostics\":[{}]}}\n",
            (1..=30)
                .map(|i| format!(
                    "{{\"severity\":\"error\",\"summary\":\"Missing argument {i}\",\"detail\":\"bucket required on resource {i}\",\"range\":{{\"filename\":\"infra/s3_{i:02}.tf\",\"start\":{{\"line\":12}}}}}}"
                ))
                .collect::<Vec<_>>()
                .join(",")
        );
        assert!(tf_json.len() > 4_096, "len={}", tf_json.len());
        if let Some(shown) = post_bash(&ws, "terraform validate -json", &tf_json) {
            assert!(
                !shown.contains("terraform validate:"),
                "terraform validate -json must not use cloud_views:\n{shown}"
            );
        }

        let trivy_json = format!(
            "{{\"SchemaVersion\":2,\"Results\":[{{\"Target\":\"package-lock.json\",\"Vulnerabilities\":[{}]}}]}}\n",
            (1..=35)
                .map(|i| format!(
                    "{{\"VulnerabilityID\":\"CVE-2024-{:05}\",\"PkgName\":\"pkg-{i:02}\",\"InstalledVersion\":\"1.0.0\",\"FixedVersion\":\"1.0.1\",\"Severity\":\"HIGH\"}}",
                    10000 + i
                ))
                .collect::<Vec<_>>()
                .join(",")
        );
        assert!(trivy_json.len() > 4_096, "len={}", trivy_json.len());
        if let Some(shown) = post_bash(&ws, "trivy fs -f json .", &trivy_json) {
            assert!(
                !shown.contains("trivy fs:"),
                "trivy fs -f json must not emit a lint report:\n{shown}"
            );
        }

        // 4. `lossless_only = true` suppresses all lossy compactors (linters, tests,
        //    cloud views, CLI views, logs) while keeping bijective JSON & NDJSON compaction.
        fs::write(ws.root.join(".justless.toml"), "lossless_only = true\n").unwrap();
        assert_eq!(
            post_bash(&ws, "checkov -d .", &checkov_text),
            None,
            "lossless_only must skip lossy checkov lint compaction"
        );
        let mut zig_lossy = String::new();
        for i in 1..=120 {
            zig_lossy.push_str(&format!("{i}/120 test.ok_case_{i:03}_validation...OK\n"));
        }
        zig_lossy.push_str("All 120 tests passed.\n");
        assert!(zig_lossy.len() > 4_096);
        assert_eq!(
            post_bash(&ws, "zig test src/main.zig", &zig_lossy),
            None,
            "lossless_only must skip lossy polyglot test compaction"
        );
        let mut tf_human = String::new();
        for i in 1..=35 {
            tf_human.push_str(&format!(
                "╷\n│ Error: Missing required argument\n│   with aws_s3_bucket.b{i:02},\n│   on infra/s3_{i:02}.tf line 12:\n│ The argument \"bucket\" is required.\n╵\n"
            ));
        }
        assert!(tf_human.len() > 4_096, "len={}", tf_human.len());
        assert_eq!(
            post_bash(&ws, "terraform validate", &tf_human),
            None,
            "lossless_only must skip lossy terraform validate compaction"
        );
        // Bijective JSON & NDJSON still compact losslessly under `lossless_only = true`
        // (and are never clipped!).
        let ndjson_lossless = post_bash(&ws, "go test -json ./...", &go_ndjson)
            .expect("lossless_only allows bijective NDJSON table compaction");
        assert!(
            ndjson_lossless.starts_with("[JSON lines as a table:")
                && !ndjson_lossless.contains("[output clipped"),
            "{ndjson_lossless}"
        );
        let bijective_json = format!(
            "[{}]\n",
            (0..120)
                .map(|i| format!(
                    "{{\"id\":{i},\"service\":\"billing\",\"env\":\"prod\",\"status\":\"ok\"}}"
                ))
                .collect::<Vec<_>>()
                .join(",")
        );
        assert!(bijective_json.len() > 4_096);
        let lossless_shown = post_bash(
            &ws,
            "curl -s https://api.example.com/items",
            &bijective_json,
        )
        .expect("lossless_only must still allow bijective JSON table compaction");
        assert!(
            lossless_shown.starts_with("[JSON array as a table:"),
            "{lossless_shown}"
        );
    }

    #[test]
    fn post_run_wave31_8_helm_compose_cloud_and_audit_parity_and_negative_gating() {
        let (_dir, ws) = test_workspace("");

        // 1. `helm history` / `helm -n prod history` / `helm hist` and `helm status`.
        let mut helm_hist = String::from(
            "REVISION\tUPDATED                 \tSTATUS    \tCHART       \tAPP VERSION\tDESCRIPTION\n",
        );
        for rev in 1..=65 {
            helm_hist.push_str(&format!(
                "{rev}\tMon Jan 15 10:{:02}:00 2026\tsuperseded\twebapp-1.0.{rev}\t1.0.{rev}      \tUpgrade complete\n",
                rev % 60
            ));
        }
        helm_hist.push_str(
            "66\tMon Jan 15 11:05:00 2026\tfailed    \twebapp-1.1.0\t1.1.0      \tUpgrade failed: pre-upgrade hook timed out\n\
             67\tMon Jan 15 11:10:00 2026\tdeployed  \twebapp-1.1.1\t1.1.1      \tUpgrade complete\n",
        );
        assert!(helm_hist.len() > 4_096);
        for cmd in [
            "helm history web",
            "helm -n prod history web",
            "helm hist web | head -n 500",
        ] {
            assert!(plan(cmd).is_some(), "plan should accept `{cmd}`");
            let shown = post_bash(&ws, cmd, &helm_hist)
                .unwrap_or_else(|| panic!("`{cmd}` should compact via cloud_views"));
            assert!(
                shown.contains("helm history: 67 revisions"),
                "{cmd}: {shown}"
            );
            assert!(shown.contains("superseded ×65"), "{cmd}: {shown}");
            assert!(shown.contains("#66  failed"), "{cmd}: {shown}");
            assert!(shown.contains("#67  deployed"), "{cmd}: {shown}");
            assert!(shown.len() * 4 < helm_hist.len(), "{cmd}: {shown}");
            assert_archive_exact_and_accounted(&ws, &shown, &helm_hist);
        }

        let mut helm_status = String::from(
            "\
NAME: web
LAST DEPLOYED: Mon Jan 15 11:10:00 2026
NAMESPACE: prod
STATUS: deployed
REVISION: 67
TEST SUITE: None
RESOURCES:
==> v1/Pod(related)
NAME                     READY  STATUS             RESTARTS  AGE
",
        );
        for i in 1..=70 {
            helm_status.push_str(&format!(
                "web-7f9b8c-{i:04}          1/1    Running            0         4d\n"
            ));
        }
        helm_status.push_str(
            "web-7f9b8c-crash         0/1    CrashLoopBackOff   5         12m\n\
             NOTES:\n\
             1. Get the application URL by running these commands:\n\
               export POD_NAME=$(kubectl get pods --namespace prod -l app=web -o name)\n\
               kubectl --namespace prod port-forward $POD_NAME 8080:80\n",
        );
        assert!(helm_status.len() > 4_096);
        for cmd in [
            "helm status web",
            "helm -n prod status web --show-resources",
        ] {
            assert!(plan(cmd).is_some(), "plan should accept `{cmd}`");
            let shown = post_bash(&ws, cmd, &helm_status)
                .unwrap_or_else(|| panic!("`{cmd}` should compact via cloud_views"));
            assert!(
                shown.contains("helm status: web (ns=prod, status=deployed, rev=67"),
                "{cmd}: {shown}"
            );
            assert!(shown.contains("CrashLoopBackOff"), "{cmd}: {shown}");
            assert!(shown.len() * 3 < helm_status.len(), "{cmd}: {shown}");
            assert_archive_exact_and_accounted(&ws, &shown, &helm_status);
        }

        // 2. `docker compose ps`, `podman compose ps`, `docker-compose ps`, `podman-compose ps`
        //    (covering both Compose v2 table and Compose v1 fallback through `cli_views`).
        let mut compose_v2 = String::from(
            "NAME                 IMAGE                       COMMAND         SERVICE   CREATED      STATUS                    PORTS\n",
        );
        for i in 1..=45 {
            compose_v2.push_str(&format!(
                "shop-worker-{i:<2}       ghcr.io/acme/worker:2.1.0   \"worker run\"    worker    2 hours ago  Up 2 hours (healthy)      8080/tcp\n"
            ));
        }
        compose_v2.push_str(
            "shop-billing-1       ghcr.io/acme/billing:2.1.0  \"billing run\"   billing   5 mins ago   Exited (137) 2 mins ago   \n",
        );
        assert!(compose_v2.len() > 4_096);
        for cmd in [
            "docker compose ps",
            "docker compose -f compose.yml ps",
            "podman compose ps",
            "docker-compose ps",
            "docker-compose -f compose.yml ps",
            "podman-compose ps",
        ] {
            assert!(plan(cmd).is_some(), "plan should accept `{cmd}`");
            let shown = post_bash(&ws, cmd, &compose_v2)
                .unwrap_or_else(|| panic!("`{cmd}` should compact"));
            assert!(shown.contains("shop-billing-1"), "{cmd}: {shown}");
            assert!(shown.contains("Exited (137)"), "{cmd}: {shown}");
            assert!(shown.len() * 3 < compose_v2.len(), "{cmd}: {shown}");
            assert_archive_exact_and_accounted(&ws, &shown, &compose_v2);
        }

        // Compose v1 output (`Name / Command / State / Ports`, no `SERVICE` col) falls through
        // `Inventory` on `docker compose ps` and compacts via `cli_views::format_compose_ps`!
        let mut compose_v1 = String::from(
            "Name                      Command              State            Ports\n\
             ---------------------------------------------------------------------------------\n",
        );
        for i in 1..=55 {
            compose_v1.push_str(&format!(
                "app_worker_{i:<2}             worker --queue main  Up (healthy)     0.0.0.0:{}->8080/tcp\n",
                9000 + i
            ));
        }
        compose_v1.push_str("app_payments_1            payments --serve     Exit 1           \n");
        assert!(compose_v1.len() > 4_096);
        let shown = post_bash(&ws, "docker compose ps", &compose_v1)
            .expect("Compose v1 output on docker compose ps should compact via cli_views");
        assert!(
            shown.contains("docker compose ps: 56 containers (1 need attention, 55 healthy)"),
            "{shown}"
        );
        assert!(shown.contains("app_payments_1"), "{shown}");
        assert!(shown.len() * 4 < compose_v1.len(), "{shown}");
        assert_archive_exact_and_accounted(&ws, &shown, &compose_v1);

        // 3. `gcloud run services list`, `gcloud container clusters list`,
        //    `az webapp list`, `az containerapp list`.
        let mut gcloud_run = String::from(
            "   SERVICE           REGION       URL                                        LAST DEPLOYED BY       LAST DEPLOYED AT\n",
        );
        for i in 1..=45 {
            gcloud_run.push_str(&format!(
                "✔  api-svc-{i:02}        us-central1  https://api-svc-{i:02}-abc.a.run.app       ci@acme.iam.gservice   2026-01-15T10:00:00Z\n"
            ));
        }
        gcloud_run.push_str(
            "X  checkout-svc      us-central1  https://checkout-svc-abc.a.run.app         ci@acme.iam.gservice   2026-01-15T10:05:00Z\n",
        );
        assert!(gcloud_run.len() > 4_096);
        for cmd in [
            "gcloud run services list",
            "gcloud --project acme-prod --region us-central1 run services list",
        ] {
            assert!(plan(cmd).is_some(), "plan should accept `{cmd}`");
            let shown = post_bash(&ws, cmd, &gcloud_run)
                .unwrap_or_else(|| panic!("`{cmd}` should compact"));
            assert!(shown.contains("checkout-svc"), "{cmd}: {shown}");
            assert!(shown.len() * 3 < gcloud_run.len(), "{cmd}: {shown}");
            assert_archive_exact_and_accounted(&ws, &shown, &gcloud_run);
        }

        let mut gke = String::from(
            "NAME                LOCATION     MASTER_VERSION   MASTER_IP       MACHINE_TYPE   NODE_VERSION     NUM_NODES  STATUS\n",
        );
        for i in 1..=45 {
            gke.push_str(&format!(
                "prod-cluster-{i:02}     us-central1  1.30.5-gke.1000  34.120.0.{i:<3}    e2-standard-4  1.30.5-gke.1000  3          RUNNING\n"
            ));
        }
        gke.push_str(
            "canary-cluster      us-central1  1.30.5-gke.1000  34.120.1.99     e2-standard-4  1.30.5-gke.1000  3          DEGRADED\n",
        );
        assert!(gke.len() > 4_096);
        let shown = post_bash(
            &ws,
            "gcloud --project acme-prod container clusters list",
            &gke,
        )
        .expect("gcloud container clusters list should compact");
        assert!(shown.contains("canary-cluster"), "{shown}");
        assert!(shown.contains("DEGRADED"), "{shown}");
        assert!(shown.len() * 4 < gke.len(), "{shown}");
        assert_archive_exact_and_accounted(&ws, &shown, &gke);

        let mut az_web = String::from(
            "Name               Location    State    DefaultHostName                        AppServicePlan\n\
             -----------------  ----------  -------  -------------------------------------  --------------\n",
        );
        for i in 1..=45 {
            az_web.push_str(&format!(
                "web-prod-{i:02}        eastus      Running  web-prod-{i:02}.azurewebsites.net      plan-prod-01\n"
            ));
        }
        az_web.push_str(
            "web-billing        eastus      Stopped  web-billing.azurewebsites.net          plan-prod-01\n",
        );
        assert!(az_web.len() > 4_096);
        for cmd in [
            "az webapp list -o table",
            "az --subscription s1 webapp list -o table",
            "az --subscription s1 containerapp list -o table",
        ] {
            assert!(plan(cmd).is_some(), "plan should accept `{cmd}`");
            let shown =
                post_bash(&ws, cmd, &az_web).unwrap_or_else(|| panic!("`{cmd}` should compact"));
            assert!(shown.contains("web-billing"), "{cmd}: {shown}");
            assert!(shown.contains("Stopped"), "{cmd}: {shown}");
            assert!(shown.len() * 3 < az_web.len(), "{cmd}: {shown}");
            assert_archive_exact_and_accounted(&ws, &shown, &az_web);
        }

        // 4. Wrapper forms of `pip-audit` & `bundle-audit` (`uv run pip-audit`,
        //    `bundle exec bundle-audit`, `bundle audit`).
        let mut pip_audit = String::from(
            "\
Found 40 known vulnerabilities in 40 packages
Name           Version  ID                  Fix Versions  Aliases         Description
-------------- -------- ------------------- ------------- --------------- --------------------------------------------------------------------
",
        );
        for i in 1..=40 {
            pip_audit.push_str(&format!(
                "pkg-{i:02}         1.0.{i:<2}   PYSEC-2024-{i:04}     1.0.99        CVE-2024-{:05}  Detailed vulnerability explanation for package pkg-{i:02} across request parsing\n\
                                                                                          spanning multiple lines of verbose remediation details\n",
                20000 + i
            ));
        }
        assert!(pip_audit.len() > 6_000);
        for cmd in [
            "uv run pip-audit",
            "uv run --frozen pip-audit -r requirements.txt",
            "poetry run pip-audit",
            "uvx pip-audit",
        ] {
            assert!(plan(cmd).is_some(), "plan should accept `{cmd}`");
            let shown = post_bash_status(&ws, cmd, &pip_audit, 1)
                .unwrap_or_else(|| panic!("`{cmd}` should compact"));
            assert!(shown.contains("pip-audit:"), "{cmd}: {shown}");
            assert!(shown.len() * 2 < pip_audit.len(), "{cmd}: {shown}");
            assert_archive_exact_and_accounted(&ws, &shown, &pip_audit);
        }

        let mut bundle_audit = String::new();
        for i in 0..45 {
            bundle_audit.push_str(&format!(
                "Name: gem-{i:02}\nVersion: 1.0.{i}\nAdvisory: CVE-2024-{:05}\nCriticality: Low\nURL: https://example.test/adv/{i}\nTitle: Minor issue in gem-{i:02} requiring attention\nSolution: upgrade to >= 1.0.99\n\n",
                30000 + i
            ));
        }
        bundle_audit.push_str(
            "Name: puma\nVersion: 6.4.0\nCVE: CVE-2024-88888\nCriticality: High\nURL: https://example.test/puma\nTitle: Request smuggling in Puma\nSolution: upgrade to >= 6.4.3\n\nVulnerabilities found!\n",
        );
        assert!(bundle_audit.len() > 8_000);
        for cmd in [
            "bundle exec bundle-audit",
            "bundle exec bundle-audit check",
            "bundle exec bundler-audit check",
            "bundle audit",
            "bundle audit check",
        ] {
            assert!(plan(cmd).is_some(), "plan should accept `{cmd}`");
            let shown = post_bash_status(&ws, cmd, &bundle_audit, 1)
                .unwrap_or_else(|| panic!("`{cmd}` should compact"));
            assert!(
                shown.contains("[high] puma 6.4.0 (CVE-2024-88888)"),
                "{cmd}: {shown}"
            );
            assert!(shown.len() * 2 < bundle_audit.len(), "{cmd}: {shown}");
            assert_archive_exact_and_accounted(&ws, &shown, &bundle_audit);
        }

        // 5. Negative gating for all Wave 31-8 machine-format/mutating/quiet flags.
        for rejected in [
            "helm history web -o json",
            "helm history web --output yaml",
            "helm history web -ojson",
            "helm history web --json",
            "helm history web --yaml",
            "helm status web --debug",
            "helm -n prod status web -o yaml",
            "docker compose ps --format json",
            "docker compose ps -q",
            "docker compose ps --quiet",
            "docker compose ps --services",
            "docker compose ps --json",
            "podman compose ps --format json",
            "docker-compose ps --format json",
            "docker-compose ps -q",
            "docker-compose ps --services",
            "podman-compose ps -aq",
            "gcloud run services list --format json",
            "gcloud container clusters list --format=yaml",
            "gcloud run services list --uri",
            "az webapp list -o json",
            "az webapp list -o yaml",
            "az webapp list -o tsv",
            "az webapp list --query name",
            "az containerapp list --output json",
            "az containerapp list -o tsv",
            "pip-audit --fix",
            "uv run pip-audit --fix",
            "pip-audit -fjson",
            "pip-audit --json",
            "bundle-audit update",
            "bundle-audit check -lu",
            "bundle-audit check -Fjson",
            "bundle-audit check --json",
            "bundle exec bundle-audit update",
            "bundle exec bundle-audit check -lu",
            "bundle exec bundle-audit check -Fjson",
            "bundle audit update",
            "bundle audit check -lu",
        ] {
            assert!(
                plan(rejected).is_none(),
                "plan() must reject Wave 31-8 negative command: `{rejected}`"
            );
            let words: Vec<&str> = rejected.split_whitespace().collect();
            assert!(
                justless_views::cloud_views::kind_tag(&words).is_none(),
                "cloud_views must reject `{rejected}`"
            );
            assert!(
                justless_views::cli_views::kind_tag(&words).is_none(),
                "cli_views must reject `{rejected}`"
            );
        }

        // 6. Compound/piped loose commands (`helm history web && echo DONE`,
        //    `pip-audit | python3 custom.py`) must NEVER mis-apply single-command views.
        let hist_with_done = format!("{helm_hist}DONE\n");
        if let Some(shown) = post_bash(&ws, "helm history web && echo DONE", &hist_with_done) {
            assert!(
                !shown.contains("helm history: 67 revisions"),
                "loose compound command must not apply helm history view and drop trailing echo:\n{shown}"
            );
        }
        if let Some(shown) = post_bash(&ws, "pip-audit | python3 custom.py", &pip_audit) {
            assert!(
                !shown.contains("pip-audit:"),
                "piped-to-script command must not mis-apply pip-audit view:\n{shown}"
            );
        }

        // 7. Byte-saving guard: small outputs under context_budget stay untouched.
        let tiny_hist = "REVISION\tUPDATED\tSTATUS\tCHART\tAPP VERSION\tDESCRIPTION\n\
                         1\tMon Jan 15 10:00:00 2026\tdeployed\tweb-1.0.0\t1.0.0\tInstall complete\n";
        assert_eq!(post_bash(&ws, "helm history web", tiny_hist), None);
    }

    #[test]
    fn post_run_wave34_kube_events_cargo_audit_deny_gh_list_and_dev_wrappers() {
        let (_dir, ws) = test_workspace("");

        // 1. `kubectl events` / `oc events` (`cli_views::ViewKind::KubeEvents`), both direct
        //    and wrapped in `mise exec --` / `asdf exec`.
        let mut kube_events = String::from(
            "NAMESPACE   LAST SEEN              TYPE      REASON             OBJECT                         MESSAGE\n",
        );
        for i in 1..=24 {
            let pod = format!("Pod/api-7f9b8c-p{i:02}x9");
            kube_events.push_str(&format!(
                "prod        12m                    Normal    Scheduled          {pod:<30} Successfully assigned prod/api-7f9b8c-p{i:02}x9 to node-{}\n",
                i % 4
            ));
            kube_events.push_str(&format!(
                "prod        12m                    Normal    Pulled             {pod:<30} Container image \"registry.example.test/api:v1.4.2\" already present on machine\n"
            ));
            kube_events.push_str(&format!(
                "prod        12m                    Normal    Created            {pod:<30} Created container: api\n"
            ));
            kube_events.push_str(&format!(
                "prod        12m                    Normal    Started            {pod:<30} Started container api\n"
            ));
        }
        kube_events.push_str(
            "prod        6m                     Warning   FailedScheduling   Pod/ml-train-0                 0/5 nodes are available: 5 Insufficient nvidia.com/gpu.\n\
             prod        40s (x15 over 12m)     Warning   BackOff            Pod/worker-4a2e-bad01          Back-off restarting failed container worker in pod worker-4a2e-bad01\n",
        );
        assert!(kube_events.len() > 8_000);
        for (cmd, expected_prefix) in [
            ("kubectl events -A", "kubectl events:"),
            ("kubectl -n prod events -A", "kubectl events:"),
            ("oc events -A", "oc events:"),
            ("mise exec -- kubectl events -A", "kubectl events:"),
            ("mise exec -q -- oc -n prod events -A", "oc events:"),
            ("asdf exec kubectl events -A", "kubectl events:"),
        ] {
            assert!(plan(cmd).is_some(), "plan should accept `{cmd}`");
            let shown = post_bash(&ws, cmd, &kube_events)
                .unwrap_or_else(|| panic!("`{cmd}` should compact via KubeEvents"));
            assert!(shown.starts_with(expected_prefix), "{cmd}: {shown}");
            assert!(
                shown.contains("FailedScheduling") && shown.contains("BackOff"),
                "{cmd}: {shown}"
            );
            assert!(shown.contains("[stdout:98]"), "{cmd}: {shown}");
            assert!(shown.len() * 4 < kube_events.len(), "{cmd}: {shown}");
            assert_archive_exact_and_accounted(&ws, &shown, &kube_events);
        }

        // `Plan::mixed_loose` safety: compound/piped loose commands must NEVER mis-apply
        // `KubeEvents` and drop trailing output.
        let events_with_done = format!("{kube_events}DONE\n");
        for loose_cmd in [
            "kubectl events -A && echo DONE",
            "mise exec -- kubectl events -A && echo DONE",
            "kubectl events -A | python3 custom.py",
        ] {
            if let Some(shown) = post_bash(&ws, loose_cmd, &events_with_done) {
                assert!(
                    !shown.contains("kubectl events: ") && !shown.contains("Normal ×96"),
                    "loose `{loose_cmd}` must not apply KubeEvents:\n{shown}"
                );
            }
        }

        // 2. `cargo audit` (direct, `+nightly`, `mise exec --`, `asdf exec`).
        let mut cargo_audit = String::from(
            "    Fetching advisory database from `https://github.com/RustSec/advisory-db.git`\n\
             \x20     Loaded 720 security advisories (from /home/dev/.cargo/advisory-db)\n\
             \x20   Updating crates.io index\n\
             \x20   Scanning Cargo.lock for vulnerabilities (340 crate dependencies)\n",
        );
        for i in 1..=26 {
            cargo_audit.push_str(&format!(
                "Crate:     crate-{i:02}\n\
                 Version:   0.4.{i}\n\
                 Title:     Memory safety issue in crate-{i:02} parser handling untrusted frames\n\
                 Date:      2026-01-{:02}\n\
                 ID:        RUSTSEC-2026-{i:04}\n\
                 URL:       https://rustsec.org/advisories/RUSTSEC-2026-{i:04}\n\
                 Severity:  7.5 (high)\n\
                 Solution:  Upgrade to >=0.4.99\n\
                 Dependency tree:\n\
                 crate-{i:02} 0.4.{i}\n\
                 └── app 0.1.0\n\n",
                (i % 28) + 1
            ));
        }
        cargo_audit.push_str("error: 26 vulnerabilities found!\n");
        assert!(cargo_audit.len() > 6_000);
        for cmd in [
            "cargo audit",
            "cargo +nightly audit --deny warnings",
            "mise exec -- cargo audit",
            "mise x -C packages/api -- cargo audit",
            "asdf exec cargo audit",
        ] {
            assert!(plan(cmd).is_some(), "plan should accept `{cmd}`");
            let shown = post_bash_status(&ws, cmd, &cargo_audit, 1)
                .unwrap_or_else(|| panic!("`{cmd}` should compact via SecurityAudit"));
            assert!(shown.contains("cargo audit:"), "{cmd}: {shown}");
            assert!(shown.contains("RUSTSEC-2026-0001"), "{cmd}: {shown}");
            assert_archive_exact_and_accounted(&ws, &shown, &cargo_audit);
        }
        if let Some(shown) = post_bash(&ws, "cargo audit | python3 custom.py", &cargo_audit) {
            assert!(
                !shown.contains("cargo audit:"),
                "piped-to-script cargo audit must not apply SecurityAudit:\n{shown}"
            );
        }

        // 3. `cargo deny check` & standalone `cargo-deny check` (direct + `mise` / `asdf`).
        let mut cargo_deny = String::new();
        for i in 1..=28 {
            cargo_deny.push_str(&format!(
                "error[unlicensed]: failed to satisfy license requirements\n\
                 \x20  ┌─ Cargo.toml:{}:1\n\
                 \x20  │\n\
                 {:<2} │ dep_{i:02} = \"1.0.{i}\"\n\
                 \x20  │ ─── license expression was not encountered for crate dep_{i:02}\n\
                 \x20  │\n\
                 \x20  = dep_{i:02} v1.0.{i}\n\
                 \x20    └── app v0.1.0\n\n",
                10 + i,
                10 + i
            ));
        }
        cargo_deny.push_str("advisories ok, bans ok, licenses FAILED, sources ok\n");
        assert!(cargo_deny.len() > 6_000);
        for cmd in [
            "cargo deny check",
            "cargo-deny check",
            "cargo-deny check --format human",
            "mise exec -q -- cargo-deny check",
            "mise x -C packages/api -- cargo deny check",
            "asdf exec cargo-deny check",
        ] {
            assert!(plan(cmd).is_some(), "plan should accept `{cmd}`");
            let shown = post_bash_status(&ws, cmd, &cargo_deny, 1)
                .unwrap_or_else(|| panic!("`{cmd}` should compact via Lint"));
            assert!(shown.contains("error unlicensed ×28"), "{cmd}: {shown}");
            assert!(
                shown.contains("advisories ok, bans ok, licenses FAILED, sources ok"),
                "{cmd}: {shown}"
            );
            assert!(shown.len() * 3 < cargo_deny.len(), "{cmd}: {shown}");
            assert_archive_exact_and_accounted(&ws, &shown, &cargo_deny);
        }

        // 4. `gh pr|issue|run list|ls` (direct, `-R`, `mise`, `asdf`, `volta`).
        let mut gh_runs = String::new();
        for i in 1..=95 {
            gh_runs.push_str(&format!(
                "completed\tsuccess\tCI build and lint checks for pull request #{i:03}\tCI\tmain\tpush\t900000{i:03}\t3m12s\t2026-01-15T10:00:00Z\n"
            ));
        }
        gh_runs.push_str(
            "completed\tfailure\tRelease integration tests failed on linux-x64\tRelease\tmain\tpush\t900009999\t6m42s\t2026-01-15T11:00:00Z\n",
        );
        assert!(gh_runs.len() > 8_000);
        for cmd in [
            "gh run list",
            "gh run ls -R acme/repo",
            "gh -R acme/repo run list -L 100",
            "mise exec -- gh run list",
            "asdf exec gh run ls",
            "volta run --node 20 -- gh run list",
        ] {
            assert!(plan(cmd).is_some(), "plan should accept `{cmd}`");
            let shown = post_bash(&ws, cmd, &gh_runs)
                .unwrap_or_else(|| panic!("`{cmd}` should compact via ForgeList"));
            assert!(shown.contains("gh run list:"), "{cmd}: {shown}");
            assert!(
                shown.contains("Release integration tests failed on linux-x64")
                    && shown.contains("[stdout:96]"),
                "{cmd}: {shown}"
            );
            assert!(shown.contains("more items [stdout:"), "{cmd}: {shown}");
            assert!(shown.len() * 2 < gh_runs.len(), "{cmd}: {shown}");
            assert_archive_exact_and_accounted(&ws, &shown, &gh_runs);
        }
        for cmd in [
            "gh pr list",
            "gh pr ls -R acme/repo",
            "gh issue list",
            "gh -R acme/repo issue ls",
            "volta run --node 20 jest",
            "mise x --cd=apps/web -- vitest run",
        ] {
            assert!(plan(cmd).is_some(), "plan should accept `{cmd}`");
        }
        let runs_with_done = format!("{gh_runs}DONE\n");
        if let Some(shown) = post_bash(&ws, "gh run list && echo DONE", &runs_with_done) {
            assert!(
                !shown.contains("gh run list:"),
                "loose compound gh run list must not apply ForgeList:\n{shown}"
            );
        }

        // 5. Negative gating: Wave 34 machine/watch/mutating/attached flags and unsafe wrapper
        //    forms stay strictly out of `plan()` and NEVER trigger specialized views.
        for rejected in [
            "kubectl events -o json",
            "kubectl events -ojson",
            "kubectl events -oyaml",
            "kubectl events --output=wide",
            "kubectl events -w",
            "kubectl events --watch",
            "kubectl events --watch-only",
            "kubectl events -Aw",
            "kubectl events --raw",
            "kubectl events --json",
            "kubectl events --yaml",
            "kubectl events --no-headers",
            "kubectl events -h",
            "kubectl events --help",
            "oc events -o json",
            "oc events -w",
            "oc events --no-headers",
            "kubectl get events -ojson",
            "kubectl get events -Aw",
            "kubectl get events --raw",
            "kubectl get events --json",
            "kubectl get events --yaml",
            "kubectl get events --no-headers",
            "oc get ev -o json",
            "cargo audit fix",
            "cargo audit fetch",
            "cargo audit bin /tmp/app",
            "cargo audit --fix",
            "cargo audit --json",
            "cargo audit -f Cargo.lock",
            "cargo audit -fCargo.lock",
            "cargo audit --file=Cargo.lock",
            "cargo audit --help",
            "cargo-deny check -f json",
            "cargo-deny check -fjson",
            "cargo-deny check --format json",
            "cargo-deny check --format=json",
            "cargo-deny check --json",
            "cargo-deny check -g graph.dot",
            "cargo-deny fetch",
            "cargo-deny init",
            "cargo deny check -fjson",
            "cargo deny check --format json",
            "cargo deny fetch",
            "gh pr list -q.x",
            "gh pr list -t{{.}}",
            "gh pr list -w",
            "gh pr list --web",
            "gh pr list --json number,title",
            "gh issue list -q.x",
            "gh run list -t{{.}}",
            "gh run list -w",
            "gh run list --json databaseId",
            "gh run list --help",
            // Unsafe wrappers refused cleanly.
            "volta run --env NODE_OPTIONS=--require=x.js jest",
            "volta run --env=PATH=/tmp gh run list",
            "mise exec python@3.12 -- pytest",
            "mise exec python@3.12 -- kubectl events -A",
            "mise x -C ../outside -- cargo audit",
            "mise exec -E prod -- cargo deny check",
            "mise exec cargo audit",
            "asdf exec /usr/bin/cargo audit",
            "asdf exec ./local-script.sh",
        ] {
            assert!(
                plan(rejected).is_none(),
                "plan() must reject Wave 34 negative command: `{rejected}`"
            );
        }

        // End-to-end verification that rejected commands NEVER emit Wave 34 views even when
        // feeding real tool output (`kubectl get events -Aw`, `kubectl events --no-headers`,
        // `cargo-deny check -fjson`, `gh run list -q.x`, `mise exec python@3.12 -- kubectl events`).
        if let Some(shown) = post_bash(&ws, "kubectl events --no-headers", &kube_events) {
            assert!(
                !shown.contains("kubectl events: "),
                "kubectl events --no-headers must not apply KubeEvents:\n{shown}"
            );
        }
        if let Some(shown) = post_bash(&ws, "kubectl get events -Aw", &kube_events) {
            assert!(
                !shown.contains("kubectl get events:"),
                "kubectl get events -Aw must not apply ExtraInventory::Events:\n{shown}"
            );
        }
        if let Some(shown) = post_bash(&ws, "kubectl get events --json", &kube_events) {
            assert!(
                !shown.contains("kubectl get events:"),
                "kubectl get events --json must not apply ExtraInventory::Events:\n{shown}"
            );
        }
        if let Some(shown) = post_bash(&ws, "cargo-deny check -fjson", &cargo_deny) {
            assert!(
                !shown.contains("error unlicensed ×28"),
                "cargo-deny check -fjson must not emit lint report:\n{shown}"
            );
        }
        if let Some(shown) = post_bash(&ws, "gh run list -q.x", &gh_runs) {
            assert!(
                !shown.contains("gh run list:"),
                "gh run list -q.x must not apply ForgeList:\n{shown}"
            );
        }
        if let Some(shown) = post_bash(
            &ws,
            "mise exec python@3.12 -- kubectl events -A",
            &kube_events,
        ) {
            assert!(
                !shown.contains("kubectl events: "),
                "unsafe mise wrapper must not apply KubeEvents:\n{shown}"
            );
        }

        // 6. `exclude_commands` in `postroute` unwraps `mise exec/x --`, `asdf exec`,
        //    `volta run`, and global flags (`kubectl -n`, `gh -R`), leaving results untouched.
        let (_ex_dir, ex_ws) = test_workspace(
            "exclude_commands = [\n  \"cargo audit\",\n  \"kubectl events\",\n  \"gh run list\",\n  \"cargo-deny check\",\n]\n",
        );
        for (cmd, out) in [
            ("mise exec -- cargo audit", cargo_audit.as_str()),
            ("mise x -C 'my app' -- cargo audit", cargo_audit.as_str()),
            ("asdf exec cargo audit", cargo_audit.as_str()),
            ("volta run --node 20 -- cargo audit", cargo_audit.as_str()),
            (
                "mise exec -- kubectl -n prod events -A",
                kube_events.as_str(),
            ),
            ("asdf exec gh -R acme/repo run list", gh_runs.as_str()),
            ("mise exec -- cargo-deny check", cargo_deny.as_str()),
        ] {
            assert_eq!(
                post_bash(&ex_ws, cmd, out),
                None,
                "postroute must honor exclude_commands for `{cmd}`"
            );
        }
    }

    #[test]
    fn p0_postroute_wires_helm_diff_with_display_gating_mixed_loose_and_byte_guards() {
        let (_dir, ws) = test_workspace("");

        // Build realistic `helm diff upgrade` output large enough to exceed context_budget.
        let mut helm_diff_raw = String::new();
        helm_diff_raw.push_str("prod, canary-worker, Deployment (apps) has been added:\n");
        for i in 1..=65 {
            helm_diff_raw.push_str(&format!(
                "+   added_setting_{i:02}: canary-configuration-value-{i:02}\n"
            ));
        }
        helm_diff_raw.push_str("prod, api-web, Deployment (apps) has changed:\n");
        for i in 1..=70 {
            helm_diff_raw.push_str(&format!(
                "    unchanged_spec_field_{i:02}: stable-runtime-value-{i:02}\n"
            ));
        }
        helm_diff_raw.push_str(concat!(
            "-   replicas: 3\n",
            "+   replicas: 5\n",
            "-   image: registry.io/api:v2.0.0\n",
            "+   image: registry.io/api:v2.1.0\n",
            "    env_secret: (sensitive value)\n",
        ));
        helm_diff_raw.push_str(concat!(
            "prod, cache-sts, StatefulSet (apps) has been replaced:\n",
            "-   storageClassName: gp2\n",
            "+   storageClassName: gp3\n",
        ));
        helm_diff_raw.push_str("prod, legacy-worker, Deployment (apps) has been removed:\n");
        for i in 1..=45 {
            helm_diff_raw.push_str(&format!(
                "-   removed_spec_field_{i:02}: deprecated-value-{i:02}\n"
            ));
        }
        helm_diff_raw.push_str("-   db_password: (sensitive value)\n");
        assert!(helm_diff_raw.len() > 8_000);

        // 1. Display-oriented `helm diff upgrade|release|revision|rollback` (direct, global flags,
        //    chart `--version`, `--detailed-exitcode`, wrapper, and pipe into `head`).
        for cmd in [
            "helm diff upgrade api ./charts/api -f values-prod.yaml --version 2.1.0",
            "helm -n prod diff upgrade api ./charts/api --detailed-exitcode",
            "helm --kube-context staging diff release api-a api-b",
            "helm diff revision api 11 12",
            "helm diff rollback api 10",
            "mise exec -- helm -n prod diff upgrade api ./charts/api",
            "helm diff upgrade api ./charts/api | head -n 500",
        ] {
            assert!(plan(cmd).is_some(), "plan() should accept `{cmd}`");
            let shown = post_bash(&ws, cmd, &helm_diff_raw)
                .unwrap_or_else(|| panic!("`{cmd}` should compact via inventory::helm_diff"));
            assert!(
                shown.contains(
                    "helm diff: 4 resource(s) (1 destroy, 1 replace, 1 update, 1 create)"
                ),
                "{cmd}:\n{shown}"
            );
            let p_destroy = shown
                .find("- prod/legacy-worker (Deployment (apps))")
                .unwrap();
            let p_replace = shown
                .find("-/+ prod/cache-sts (StatefulSet (apps))")
                .unwrap();
            let p_update = shown.find("~ prod/api-web (Deployment (apps))").unwrap();
            let p_create = shown
                .find("+ prod/canary-worker (Deployment (apps))")
                .unwrap();
            assert!(
                p_destroy < p_replace && p_replace < p_update && p_update < p_create,
                "{cmd} must keep risk-first order:\n{shown}"
            );
            assert!(shown.contains("db_password: (sensitive value)"), "{cmd}");
            assert!(shown.contains("env_secret: (sensitive value)"), "{cmd}");
            assert!(shown.len() * 3 < helm_diff_raw.len(), "{cmd}:\n{shown}");
            assert_archive_exact_and_accounted(&ws, &shown, &helm_diff_raw);
        }

        // 2. Rejected machine-output, template, debug, and help flags stay out of `plan()`
        //    and NEVER emit the `helm diff:` report.
        for rejected in [
            "helm diff upgrade api ./charts/api --json",
            "helm diff upgrade api ./charts/api --yaml",
            "helm diff upgrade api ./charts/api -o json",
            "helm diff upgrade api ./charts/api -ojson",
            "helm diff upgrade api ./charts/api -osimple",
            "helm diff upgrade api ./charts/api --output json",
            "helm diff upgrade api ./charts/api --output=template",
            "helm diff upgrade api ./charts/api --template '{{ . }}'",
            "helm diff upgrade api ./charts/api --help",
            "helm diff upgrade api ./charts/api -h",
            "helm diff upgrade api ./charts/api --debug",
            "helm --debug diff upgrade api ./charts/api",
            "helm diff version",
            "helm diff --help",
        ] {
            assert!(plan(rejected).is_none(), "plan() must reject `{rejected}`");
            if let Some(shown) = post_bash(&ws, rejected, &helm_diff_raw) {
                assert!(
                    !shown.contains("helm diff: 4 resource(s)"),
                    "`{rejected}` must not apply helm_diff view:\n{shown}"
                );
            }
        }

        // 3. `Plan::mixed_loose`: compound/piped loose commands must not apply `helm_diff`.
        let with_done = format!("{helm_diff_raw}DONE\n");
        if let Some(shown) = post_bash(
            &ws,
            "helm diff upgrade api ./charts/api && echo DONE",
            &with_done,
        ) {
            assert!(
                !shown.contains("helm diff: 4 resource(s)"),
                "mixed_loose compound command must not apply helm_diff:\n{shown}"
            );
        }
        if let Some(shown) = post_bash(
            &ws,
            "helm diff upgrade api ./charts/api | python3 x.py",
            &helm_diff_raw,
        ) {
            assert!(
                !shown.contains("helm diff: 4 resource(s)"),
                "mixed_loose piped command must not apply helm_diff:\n{shown}"
            );
        }

        // 4. Byte-saving guard, `lossless_only`, and `exclude_commands`.
        let tiny =
            "prod, api-web, Deployment (apps) has changed:\n-   replicas: 3\n+   replicas: 4\n";
        assert_eq!(
            post_bash(&ws, "helm diff upgrade api ./charts/api", tiny),
            None
        );

        let (_lo_dir, lo_ws) = test_workspace("lossless_only = true\n");
        if let Some(shown) = post_bash(&lo_ws, "helm diff upgrade api ./charts/api", &helm_diff_raw)
        {
            assert!(
                !shown.contains("helm diff: 4 resource(s)"),
                "lossless_only must not apply helm_diff:\n{shown}"
            );
        }

        let (_ex_dir, ex_ws) = test_workspace("exclude_commands = [\"helm diff\"]\n");
        assert_eq!(
            post_bash(&ex_ws, "helm diff upgrade api ./charts/api", &helm_diff_raw),
            None
        );
    }
}
