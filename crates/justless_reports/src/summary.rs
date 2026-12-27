//! Compact records point back to inclusive line ranges in the original stdout.
use std::borrow::Cow;
use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsString;
use std::fmt::Write as _;
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use justless_core::view_util::{
    StreamRangeTag, find_ascii_ci as find_ignore_ascii_case, is_zero,
    starts_with_ascii_ci as starts_with_ignore_ascii_case, stdout_tag, strip_ansi_cow,
};

/// Default budget for the middle "Compact Diff" tier when `Summary::render` does not
/// receive an explicit budget from `capture.rs`.
pub const COMPACT_DIFF_BUDGET: usize = 4096;
/// Hard cap on buffered compact diff lines across non-lockfile files so huge multi-MB
/// diffs stay strictly bounded in memory.
const COMPACT_BUFFER_CAP: usize = 32 * 1024;
/// Per-file buffer cap for lockfile hunks before dropping them (lockfiles are replaced
/// by `lockdiff::summarize` anyway, so an oversized lockfile must not push code files
/// out of the compact diff tier).
const LOCKFILE_BUFFER_CAP: usize = 8 * 1024;
/// Buffer cap for a single contiguous `-`/`+` block while verifying whether a large
/// hunk is pure whitespace/reindent noise.
const WS_BLOCK_BUFFER_CAP: usize = 512 * 1024;
/// Raw section byte threshold above which generated or vendored files fold even
/// when they have fewer than `GENERATED_FOLD_LINES` lines (e.g. long single-line dumps).
const GENERATED_FOLD_BYTES: usize = 2048;
/// Raw section byte threshold above which explicitly minified bundles fold.
const MINIFIED_FOLD_BYTES: usize = 512;
/// Single hunk line length above which an explicitly minified file folds immediately.
const MINIFIED_LINE_LEN: usize = 200;

/// Structured details for Terraform, OpenTofu and Pulumi plan summaries.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PlanDetails {
    #[serde(default, skip_serializing_if = "is_false")]
    pub pulumi: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<String>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub refreshed: usize,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub refreshed_first: usize,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub refreshed_last: usize,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub unchanged: usize,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub unchanged_first: usize,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub unchanged_last: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outputs: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<String>,
}

/// Structured details for modern `xcodebuild` (build, test, archive) summaries.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct XcodebuildDetails {
    #[serde(default, skip_serializing_if = "is_zero")]
    pub collapsed_stdout: usize,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub collapsed_stdout_first: usize,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub collapsed_stdout_last: usize,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub collapsed_stderr: usize,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub collapsed_stderr_first: usize,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub collapsed_stderr_last: usize,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub warnings: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed_commands: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub failed_commands_stream: String,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub failed_commands_first: usize,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub failed_commands_last: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub testing_failed: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub testing_failed_stream: String,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub testing_failed_first: usize,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub testing_failed_last: usize,
    #[serde(default, skip_serializing_if = "is_false")]
    pub succeeded: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub failed: bool,
}

/// Text in a summary comes from captured output. Records written before redaction can
/// hold raw secrets, so code that prints a stored summary must pass it through
/// `redact::Redactor`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Summary {
    pub kind: String,
    pub items: Vec<Item>,
    pub outcomes: Vec<String>,
    /// `cargo test` totals per test binary, when they account for every line of
    /// both streams. The report then stands in for both.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cargo: Option<crate::cargo_tests::Totals>,
    /// Structured JS/TS or Playwright test report, when recognized output
    /// accounts for both streams.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub js: Option<crate::js_tests::Report>,
    /// Structured Terraform, OpenTofu or Pulumi plan details (refreshes,
    /// unchanged counts, output changes and diagnostics).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<PlanDetails>,
    /// Structured `xcodebuild` (build/test/archive) details.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub xcodebuild: Option<XcodebuildDetails>,
    /// Total raw bytes observed for a diff/patch run (in-memory only).
    #[serde(skip)]
    pub diff_raw_bytes: usize,
    /// Whether non-lockfile compact diff lines exceeded `COMPACT_BUFFER_CAP`.
    #[serde(skip)]
    pub compact_overflowed: bool,
    /// Structured commit/file entries for tiered diff rendering (in-memory only).
    #[serde(skip)]
    pub diff_entries: Vec<DiffEntry>,
}

#[derive(Clone, Debug)]
pub enum DiffEntry {
    Commit { item_index: usize },
    File(DiffFile),
}

#[derive(Clone, Debug)]
pub struct DiffFile {
    path: String,
    first: usize,
    last: usize,
    added: usize,
    deleted: usize,
    meta_lines: Vec<String>,
    /// Compact hunks (1-line trimmed context), or `None` if dropped due to cap.
    hunks: Option<Vec<CompactHunk>>,
    items_start: usize,
    items_end: usize,
    generated_folded: bool,
    vendored_folded: bool,
    /// `(old_path, new_path)` for a 100% pure file rename with no content or mode edits.
    pure_rename: Option<(String, String)>,
    /// First stdout line number of each hunk confirmed to be whitespace/indent only.
    whitespace_hunk_firsts: Vec<usize>,
    /// A lockfile, whose hunks stop being kept past [`LOCKFILE_BUFFER_CAP`].
    lockfile: bool,
}

#[derive(Clone, Debug)]
struct CompactHunk {
    header: String,
    lines: Vec<String>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Item {
    pub name: String,
    pub detail: String,
    pub digest: String,
    pub first: usize,
    pub last: usize,
    #[serde(default, skip_serializing_if = "is_false")]
    pub stderr: bool,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub added: usize,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub deleted: usize,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub file_first: usize,
}

fn git_log_has_patch(args: &[&str]) -> bool {
    args.iter().take_while(|&&w| w != "--").any(|&w| {
        matches!(w, "-p" | "-u" | "--patch") || w.starts_with("-U") || w.starts_with("--unified=")
    })
}

fn playwright_display(args: &[&str]) -> bool {
    let mut iter = args.iter().copied();
    while let Some(arg) = iter.next() {
        let (flag, inline) = arg
            .split_once('=')
            .map_or((arg, None), |(f, v)| (f, Some(v)));
        match flag {
            "--list" | "--ui" | "--debug" | "--headed" | "-h" | "--help" | "--version"
            | "--json" => {
                return false;
            }
            "--reporter" => {
                let val = inline.or_else(|| iter.next()).unwrap_or("");
                if !matches!(val, "list" | "line" | "dot") {
                    return false;
                }
            }
            _ => {}
        }
    }
    true
}

fn rspec_display(args: &[&str]) -> bool {
    let mut iter = args.iter().copied();
    while let Some(arg) = iter.next() {
        if arg == "--" {
            break;
        }
        let (flag, inline) = arg
            .split_once('=')
            .map_or((arg, None), |(f, v)| (f, Some(v)));
        match flag {
            "-h" | "--help" | "-v" | "--version" | "--dry-run" | "--init" | "--json" => {
                return false;
            }
            "-f" | "--format" => {
                let val = inline.or_else(|| iter.next()).unwrap_or("");
                if !matches!(
                    val,
                    "p" | "progress" | "d" | "doc" | "documentation" | "f" | "failures"
                ) {
                    return false;
                }
            }
            _ if arg.starts_with("-f") && arg.len() > 2 => {
                let val = &arg[2..];
                if !matches!(
                    val,
                    "p" | "progress" | "d" | "doc" | "documentation" | "f" | "failures"
                ) {
                    return false;
                }
            }
            _ => {}
        }
    }
    true
}

fn phpunit_display(args: &[&str]) -> bool {
    for &arg in args {
        if arg == "--" {
            break;
        }
        let flag = arg.split_once('=').map_or(arg, |(f, _)| f);
        if matches!(
            flag,
            "-h" | "--help"
                | "--version"
                | "--json"
                | "--list-tests"
                | "--list-suites"
                | "--list-groups"
                | "--teamcity"
                | "--testdox-html"
                | "--testdox-xml"
                | "--log-junit"
                | "--log-teamcity"
                | "--log-events-text"
                | "--log-events-verbose-text"
        ) {
            return false;
        }
    }
    true
}

fn terraform_plan_display(args: &[&str], stop_at_dashdash: bool) -> bool {
    !args
        .iter()
        .take_while(|&&a| !stop_at_dashdash || a != "--")
        .any(|&arg| {
            let flag = arg.split_once('=').map_or(arg, |(f, _)| f);
            matches!(
                flag,
                "-json" | "--json" | "-h" | "-help" | "--help" | "-version" | "--version" | "show"
            )
        })
}

fn pulumi_display(args: &[&str]) -> bool {
    !args.iter().take_while(|&&a| a != "--").any(|&arg| {
        let flag = arg.split_once('=').map_or(arg, |(f, _)| f);
        matches!(flag, "-j" | "--json" | "-h" | "--help" | "--version")
    })
}

fn pulumi_dry_run(args: &[&str]) -> bool {
    args.iter()
        .take_while(|&&arg| arg != "--")
        .any(|&arg| arg == "--dry-run" || arg == "--dry-run=true")
}

fn xcodebuild_display(args: &[&str]) -> bool {
    !args.iter().take_while(|&&a| a != "--").any(|&arg| {
        let flag = arg.split_once('=').map_or(arg, |(f, _)| f);
        matches!(
            flag,
            "-h" | "-help"
                | "--help"
                | "-usage"
                | "-version"
                | "-showsdks"
                | "-showdestinations"
                | "-showBuildSettings"
                | "-showBuildSettingsForIndex"
                | "-showBuildTimingSummary"
                | "-showTestPlans"
                | "-dry-run"
                | "-n"
                | "-list"
                | "-json"
                | "-exportLocalizations"
                | "-importLocalizations"
                | "-checkFirstLaunchStatus"
                | "-runFirstLaunch"
                | "-downloadPlatform"
                | "-downloadAllPlatforms"
        )
    })
}

fn cargo_test_display(args: &[&str]) -> bool {
    let mut iter = args.iter().copied();
    let mut after_dashdash = false;
    while let Some(arg) = iter.next() {
        if arg == "--" {
            after_dashdash = true;
            continue;
        }
        let (flag, inline) = arg
            .split_once('=')
            .map_or((arg, None), |(f, v)| (f, Some(v)));
        if after_dashdash {
            if matches!(flag, "-h" | "--help" | "--list" | "--json") {
                return false;
            }
            if flag == "--format" {
                let val = inline.or_else(|| iter.next()).unwrap_or("");
                if !matches!(val, "pretty" | "terse") {
                    return false;
                }
            }
        } else {
            if matches!(
                flag,
                "-h" | "--help" | "-V" | "--version" | "--no-run" | "--json" | "-json"
            ) {
                return false;
            }
            if flag == "--message-format" {
                let val = inline.or_else(|| iter.next()).unwrap_or("");
                if !matches!(val, "human" | "short") {
                    return false;
                }
            }
        }
    }
    true
}

fn cargo_nextest_display(args: &[&str]) -> bool {
    let mut iter = args.iter().copied();
    while let Some(arg) = iter.next() {
        if arg == "--" {
            break;
        }
        let (flag, inline) = arg
            .split_once('=')
            .map_or((arg, None), |(f, v)| (f, Some(v)));
        if matches!(
            flag,
            "-h" | "--help" | "-V" | "--version" | "--no-run" | "--list" | "--json"
        ) {
            return false;
        }
        if flag == "--message-format" {
            let val = inline.or_else(|| iter.next()).unwrap_or("");
            if val != "human" {
                return false;
            }
        } else if flag == "--cargo-message-format" {
            let val = inline.or_else(|| iter.next()).unwrap_or("");
            if !matches!(val, "human" | "short") {
                return false;
            }
        }
    }
    true
}

fn git_patch_display(args: &[&str], reject_pretty: bool) -> bool {
    for &arg in args.iter().take_while(|&&a| a != "--") {
        let flag = arg.split_once('=').map_or(arg, |(f, _)| f);
        if matches!(
            flag,
            "--name-only"
                | "--name-status"
                | "--numstat"
                | "--shortstat"
                | "--stat"
                | "--compact-summary"
                | "--dirstat"
                | "--summary"
                | "--raw"
                | "--no-patch"
                | "-s"
                | "-q"
                | "--quiet"
                | "--check"
                | "-z"
                | "--null"
                | "--ext-diff"
                | "--textconv"
                | "--output"
                | "--json"
                | "-h"
                | "--help"
                | "--version"
        ) {
            return false;
        }
        if reject_pretty && matches!(flag, "--format" | "--pretty" | "--oneline" | "--graph") {
            return false;
        }
    }
    true
}

fn forge_diff_display(args: &[&str]) -> bool {
    for &arg in args.iter().take_while(|&&a| a != "--") {
        let flag = arg.split_once('=').map_or(arg, |(f, _)| f);
        if matches!(
            flag,
            "--name-only" | "--web" | "-w" | "--json" | "-h" | "--help" | "--version"
        ) {
            return false;
        }
    }
    true
}

fn journalctl_display(args: &[&str]) -> bool {
    let mut iter = args.iter().copied();
    while let Some(arg) = iter.next() {
        if arg == "--" {
            break;
        }
        let (flag, inline) = arg
            .split_once('=')
            .map_or((arg, None), |(f, v)| (f, Some(v)));
        if matches!(
            flag,
            "-f" | "--follow" | "-h" | "--help" | "--version" | "--list-boots" | "--fields"
        ) {
            return false;
        }
        if matches!(flag, "-o" | "--output") {
            let val = inline.or_else(|| iter.next()).unwrap_or("");
            if matches!(
                val,
                "json" | "json-pretty" | "json-sse" | "json-seq" | "cat" | "export"
            ) {
                return false;
            }
        }
    }
    true
}

fn buildkit_label(words: &[&str]) -> Option<&'static str> {
    if !justless_views::buildkit::is_build_command(words) {
        return None;
    }
    let owned = justless_shell::wrappers::effective(words);
    let refs: Vec<&str> = match &owned {
        Some(w) => w.iter().map(String::as_str).collect(),
        None => words.to_vec(),
    };
    let tool = justless_shell::filters::unwrap_tool(&refs);
    let base = tool
        .first()
        .copied()
        .map(justless_core::view_util::program_name);
    Some(match base {
        Some("podman" | "podman-compose") => "container build (podman)",
        Some("buildah") => "container build (buildah)",
        Some("nerdctl") => "container build (nerdctl)",
        _ => "container build (docker)",
    })
}

fn cloud_view_label(words: &[&str]) -> Option<&'static str> {
    match justless_views::cloud_views::kind_tag(words)? {
        "kube_diff" => Some("kubectl diff"),
        "kubectl rollout history" => Some("kubectl rollout history"),
        "helm_manifest" => Some("helm manifest"),
        "helm history" => Some("helm history"),
        "helm status" => Some("helm status"),
        "terraform validate" => Some("terraform validate"),
        "tofu validate" => Some("tofu validate"),
        "terragrunt validate" => Some("terragrunt validate"),
        "aws_s3_ls" => Some("aws s3 ls"),
        "aws_ec2_instances" => Some("aws ec2 describe-instances"),
        "gcloud_list" => Some("gcloud list"),
        "az_list" => Some("az list"),
        "aws_stack_events" => Some("aws stack events"),
        other => Some(other),
    }
}

/// Built-in structured summary/compactor label for display-oriented commands
/// handled by `summary.rs`, `polyglot_tests.rs`, `buildkit`, `cloud_views`,
/// `lint.rs`, and `logview` (`journalctl`). Shared with
/// `justless_analytics::filters_cli` so `filters show` and `filters eject`
/// reflect the live compactor pipeline.
pub fn compactor_label(words: &[&str]) -> Option<&'static str> {
    if let Some(runner) = crate::polyglot_tests::runner_for_words(words) {
        let label = match runner {
            crate::polyglot_tests::Runner::Pytest => "test summary (pytest)",
            crate::polyglot_tests::Runner::Unittest => "test summary (unittest)",
            crate::polyglot_tests::Runner::GoTest => "test summary (go)",
            crate::polyglot_tests::Runner::Dotnet => "test summary (dotnet)",
            crate::polyglot_tests::Runner::Maven => "test summary (maven)",
            crate::polyglot_tests::Runner::Gradle => "test summary (gradle)",
            crate::polyglot_tests::Runner::Swift => "test summary (swift)",
            crate::polyglot_tests::Runner::Ctest => "test summary (ctest)",
            crate::polyglot_tests::Runner::Mix => "test summary (mix)",
            crate::polyglot_tests::Runner::Deno => "test summary (deno)",
            crate::polyglot_tests::Runner::DartTest => {
                let owned = justless_shell::wrappers::effective(words);
                let refs: Vec<&str> = match &owned {
                    Some(w) => w.iter().map(String::as_str).collect(),
                    None => words.to_vec(),
                };
                let tool = justless_shell::filters::unwrap_tool(&refs);
                if tool
                    .first()
                    .copied()
                    .map(justless_core::view_util::program_name)
                    == Some("flutter")
                {
                    "test summary (flutter)"
                } else {
                    "test summary (dart)"
                }
            }
            crate::polyglot_tests::Runner::Bazel => "test summary (bazel)",
            crate::polyglot_tests::Runner::Minitest => "test summary (minitest)",
            crate::polyglot_tests::Runner::Zig => "test summary (zig)",
            crate::polyglot_tests::Runner::Mocha => "test summary (mocha)",
        };
        return Some(label);
    }

    let owned = justless_shell::wrappers::effective(words);
    let refs: Vec<&str> = match &owned {
        Some(w) => w.iter().map(String::as_str).collect(),
        None => words.to_vec(),
    };
    let tool = justless_shell::filters::unwrap_tool(&refs);
    let (&program, args) = tool.split_first()?;
    let base = justless_core::view_util::program_name(program);

    match (base, args) {
        ("cargo", args) => match justless_shell::filters::cargo_args(args) {
            ["test", tail @ ..] if cargo_test_display(tail) => {
                return Some("test summary (cargo)");
            }
            ["nextest", "run", tail @ ..] if cargo_nextest_display(tail) => {
                return Some("test summary (cargo nextest)");
            }
            _ => {}
        },
        ("rspec", tail) if rspec_display(tail) => {
            return Some("test summary (rspec)");
        }
        ("phpunit" | "paratest" | "pest", tail) if phpunit_display(tail) => {
            return Some("test summary (phpunit)");
        }
        ("php", ["artisan", "test", tail @ ..]) if phpunit_display(tail) => {
            return Some("test summary (phpunit)");
        }
        ("playwright", ["test", tail @ ..]) if playwright_display(tail) => {
            return Some("test summary (playwright)");
        }
        ("git", ["diff", tail @ ..]) if git_patch_display(tail, false) => {
            return Some("diff summary (git diff)");
        }
        ("git", ["show", tail @ ..])
            if !justless_views::floor::prints_file(words) && git_patch_display(tail, true) =>
        {
            return Some("diff summary (git show)");
        }
        ("git", ["log", tail @ ..]) if git_log_has_patch(tail) && git_patch_display(tail, true) => {
            return Some("diff summary (git log -p)");
        }
        ("gh", ["pr", "diff", tail @ ..]) if forge_diff_display(tail) => {
            return Some("diff summary (gh pr diff)");
        }
        ("glab", ["mr", "diff", tail @ ..]) if forge_diff_display(tail) => {
            return Some("diff summary (glab mr diff)");
        }
        ("terraform", ["plan", tail @ ..]) if terraform_plan_display(tail, true) => {
            return Some("plan summary (terraform)");
        }
        ("tofu", ["plan", tail @ ..]) if terraform_plan_display(tail, true) => {
            return Some("plan summary (tofu)");
        }
        ("terragrunt", ["plan", tail @ ..]) if terraform_plan_display(tail, false) => {
            return Some("plan summary (terragrunt)");
        }
        ("terragrunt", ["run-all", "plan", tail @ ..]) if terraform_plan_display(tail, false) => {
            return Some("plan summary (terragrunt)");
        }
        ("pulumi", ["preview", tail @ ..]) if pulumi_display(tail) => {
            return Some("plan summary (pulumi)");
        }
        ("pulumi", ["up", tail @ ..]) if pulumi_dry_run(tail) && pulumi_display(tail) => {
            return Some("plan summary (pulumi)");
        }
        ("xcodebuild", tail) if xcodebuild_display(tail) => {
            return Some("build/test summary (xcodebuild)");
        }
        ("journalctl", tail) if journalctl_display(tail) => {
            return Some("system logs (journalctl)");
        }
        _ => {}
    }

    if let Some(label) = buildkit_label(words) {
        return Some(label);
    }
    if let Some(label) = cloud_view_label(words) {
        return Some(label);
    }
    if crate::lint::known_tool_for_words(words).is_some()
        || justless_shell::filters::profile(words) == Some(justless_shell::filters::Profile::Lint)
    {
        return Some("lint");
    }
    None
}

pub fn family(args: &[OsString]) -> String {
    let all: Vec<_> = args.iter().map(|a| a.to_str().unwrap_or("")).collect();
    let owned = justless_shell::wrappers::effective(&all);
    let owned_refs: Vec<&str>;
    let refs: &[&str] = match &owned {
        Some(words) => {
            owned_refs = words.iter().map(String::as_str).collect();
            &owned_refs
        }
        None => &all,
    };
    let tool = justless_shell::filters::unwrap_tool(refs);
    let mut words: Vec<_> = tool.iter().take(4).copied().collect();
    if let Some(command) = words.first_mut() {
        *command = std::path::Path::new(*command)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("");
    }
    if words.first() == Some(&"cargo")
        && words
            .get(1)
            .is_some_and(|w| w.starts_with('+') && w.len() > 1)
    {
        words.remove(1);
    }
    words.truncate(3);
    // `git log` prints patches only when asked; other logs stay in `git`.
    let tail_from = |skip: usize| tool.get(skip..).unwrap_or(&[]);
    match words.as_slice() {
        ["git", "diff", ..] | ["gh", "pr", "diff", ..] | ["glab", "mr", "diff", ..] => "git diff",
        ["git", "show", ..] => "git show",
        ["git", "log", ..] if git_log_has_patch(tail_from(2)) => "git log",
        ["cargo", "test", ..] => "cargo test",
        ["cargo", "nextest", "run", ..] => "cargo nextest",
        ["go", "test", ..] => "go test",
        ["npm", "test", ..] => "npm test",
        ["playwright", "test", ..] if playwright_display(tail_from(2)) => "playwright test",
        ["pytest", ..] | ["python" | "python3", "-m", "pytest"] => "pytest",
        ["python" | "python3" | "py", "-m", "unittest"] => "unittest",
        ["dotnet", "test", ..] => "dotnet test",
        ["mvn" | "mvnd" | "mvnw", ..]
            if tool
                .iter()
                .any(|&a| matches!(a, "test" | "verify" | "surefire:test")) =>
        {
            "mvn test"
        }
        ["gradle" | "gradlew", ..]
            if tool
                .iter()
                .any(|&a| a == "test" || a == "check" || a.ends_with(":test")) =>
        {
            "gradle test"
        }
        ["swift", "test", ..] => "swift test",
        ["ctest", ..] => "ctest",
        ["mix", "test", ..] => "mix test",
        ["deno", "test", ..] => "deno test",
        ["bazel" | "bazelisk", ..] if justless_shell::known::is_bazel_test_args(&tool[1..]) => {
            "bazel test"
        }
        ["rails", ..] if justless_shell::known::is_rails_test_args(&tool[1..]) => "minitest",
        ["rake", ..] if justless_shell::known::is_rake_test_args(&tool[1..]) => "minitest",
        ["ruby", ..] if justless_shell::known::is_ruby_minitest_args(&tool[1..]) => "minitest",
        ["zig", ..] if justless_shell::known::is_zig_test_args(&tool[1..]) => "zig test",
        ["mocha", ..] if justless_shell::known::is_mocha_display_args(&tool[1..]) => "mocha",
        ["yarn", ..] if justless_shell::known::is_yarn_mocha_args(&tool[1..]) => "mocha",
        ["rspec", ..] if rspec_display(tail_from(1)) => "rspec",
        ["phpunit" | "paratest" | "pest", ..] if phpunit_display(tail_from(1)) => "phpunit",
        ["php", "artisan", "test", ..] if phpunit_display(tail_from(3)) => "phpunit",
        ["terraform" | "tofu", "plan", ..] if terraform_plan_display(tail_from(2), true) => {
            "terraform plan"
        }
        ["terragrunt", "plan", ..] if terraform_plan_display(tail_from(2), false) => {
            "terraform plan"
        }
        ["terragrunt", "run-all", "plan"] if terraform_plan_display(tail_from(3), false) => {
            "terraform plan"
        }
        ["pulumi", "preview", ..] if pulumi_display(tail_from(2)) => "pulumi preview",
        ["pulumi", "up", ..] if pulumi_dry_run(tail_from(2)) && pulumi_display(tail_from(2)) => {
            "pulumi preview"
        }
        ["xcodebuild", ..] if xcodebuild_display(tail_from(1)) => "xcodebuild",
        [cmd @ ("cargo" | "git" | "go" | "npm" | "rg"), ..] => cmd,
        _ => "other",
    }
    .into()
}

const LIMIT: usize = 2048;

pub struct Parser {
    inventory: Option<crate::inventory::Inventory>,
    cargo: Option<crate::cargo_tests::Scan>,
    js_tests: Option<crate::js_tests::Scan>,
    polyglot: Option<crate::polyglot_tests::Scan>,
    rspec: Option<RspecScan>,
    phpunit: Option<PhpunitScan>,
    plan: Option<PlanScan>,
    xcodebuild: Option<XcodebuildScan>,
    summary: Summary,
    hash: Sha256,
    file: String,
    pending: Option<Item>,
    failures: BTreeMap<String, Item>,
    current_test: String,
    /// Inside the `---- NAME stdout ----` block of `current_test`, whose lines are
    /// the failure's evidence until a panic names it, as for a doctest that does not
    /// compile.
    in_failure_block: bool,
    /// Message lines still expected after `panicked at path:line:col:`.
    panic_lines: usize,
    /// `go test` package and per-test diagnostic state.
    go_tests: bool,
    go_ok: usize,
    go_no_tests: usize,
    go_ok_first: usize,
    go_ok_last: usize,
    go_ok_samples: Vec<String>,
    go_active: Option<(String, Vec<(usize, String)>)>,
    go_after_fail: Option<(String, usize)>,
    /// `git show` and `git log -p` output: a commit header before each patch.
    commits: bool,
    place: Place,
    /// Whether that output reached a file's patch, which a plain log never does.
    patched: bool,
    discarded: bool,
    /// The output can stop in the middle of an item, as `| head` leaves it.
    ends_early: bool,
    /// The old and new lines the current hunk's header announced and that have not
    /// appeared yet.
    hunk: Option<(usize, usize)>,
    /// Whether every hunk so far held the lines its header announced, as a patch
    /// whose lines no filter removed does.
    whole_hunks: bool,
    /// Parent count for combined merge diffs (`0` for standard `@@`, `>= 2` for `@@@`).
    combined_parents: usize,
    /// Raw bytes observed across a diff/patch stream.
    diff_raw_bytes: usize,
    /// Buffered commit and file entries for tiered diff rendering.
    diff_entries: Vec<DiffEntry>,
    /// Currently open file section while scanning a diff/patch.
    current_file: Option<ActiveDiffFile>,
    /// Total buffered compact diff bytes across non-lockfile files.
    compact_bytes: usize,
    /// Whether non-lockfile compact diff lines exceeded `COMPACT_BUFFER_CAP`.
    compact_overflowed: bool,
}

struct ActiveDiffFile {
    path: String,
    first: usize,
    last: usize,
    added: usize,
    deleted: usize,
    meta_lines: Vec<String>,
    saw_mode_header: bool,
    rename_from: Option<String>,
    rename_to: Option<String>,
    saw_non_rename_meta: bool,
    saw_hunk: bool,
    hunks: Option<Vec<CompactHunk>>,
    current_hunk: Option<ActiveCompactHunk>,
    buffered_bytes: usize,
    raw_section_bytes: usize,
    items_start: usize,
    is_generated: bool,
    is_vendored: bool,
    is_minified: bool,
    is_svg: bool,
    is_lockfile: bool,
    generated_folded: bool,
    svg_overflowed: bool,
    indent_significant: bool,
    whitespace_hunk_firsts: Vec<usize>,
}

struct ActiveCompactHunk {
    header: String,
    first: usize,
    last: usize,
    combined_parents: usize,
    raw_lines: Vec<String>,
    raw_bytes: usize,
    raw_overflowed: bool,
    cut_off: bool,
    ws_eligible: bool,
    ws_block_bytes: usize,
    ws_block_rem: Vec<String>,
    ws_block_add: Vec<String>,
    ws_added: usize,
    ws_deleted: usize,
}

/// Where a line of `git show` or `git log -p` output falls.
#[derive(Clone, Copy, PartialEq)]
enum Place {
    /// Before the first commit, or after the blank line that ends one.
    Between,
    /// `Author:`, `Date:` and the other fields after `commit SHA`.
    Fields,
    /// The indented message, after the blank line that ends the fields.
    Message,
    /// A `--stat` block between the commit message and its patch.
    Stat,
    /// Blank line after a `--stat` block, before `diff --git` / `diff --cc` or the next commit.
    AfterStat,
    /// A file's extended header lines, from `diff --git` / `diff --cc` to its first hunk.
    File,
    /// `GIT binary patch` literal/delta base85 payload inside `git show --binary` / `git log -p --binary`.
    BinaryPatch,
    Hunk,
}

impl Parser {
    pub fn new(family: &str, profile: Option<justless_shell::filters::Profile>) -> Self {
        let is_js_tests = profile == Some(justless_shell::filters::Profile::JsTests)
            || (profile.is_none() && family == "playwright test");
        let commits = profile.is_none() && matches!(family, "git show" | "git log");
        let kind = match family {
            _ if is_js_tests => "tests",
            _ if profile.is_some() => "",
            "git diff" => "diff",
            _ if commits => "diff",
            "terraform plan" | "pulumi preview" => "plan",
            "xcodebuild" => "xcodebuild",
            "pytest" | "cargo test" | "cargo nextest" | "go test" | "npm test" | "rspec"
            | "phpunit" | "bazel test" | "minitest" | "zig test" | "mocha" => "tests",
            _ => "",
        };
        let polyglot_runner = if profile.is_none() {
            match family {
                "bazel test" => Some(crate::polyglot_tests::Runner::Bazel),
                "minitest" => Some(crate::polyglot_tests::Runner::Minitest),
                "zig test" => Some(crate::polyglot_tests::Runner::Zig),
                "mocha" => Some(crate::polyglot_tests::Runner::Mocha),
                _ => None,
            }
        } else {
            None
        };
        Self {
            inventory: profile
                .filter(|p| p.inventory())
                .map(crate::inventory::Inventory::new),
            cargo: match family {
                "cargo test" if profile.is_none() => Some(crate::cargo_tests::Scan::default()),
                "cargo nextest" if profile.is_none() => Some(crate::cargo_tests::Scan::nextest()),
                _ => None,
            },
            js_tests: is_js_tests.then(crate::js_tests::Scan::default),
            polyglot: polyglot_runner.map(crate::polyglot_tests::Scan::new),
            rspec: (family == "rspec" && profile.is_none()).then(RspecScan::default),
            phpunit: (family == "phpunit" && profile.is_none()).then(PhpunitScan::default),
            plan: if profile.is_none() {
                match family {
                    "terraform plan" => Some(PlanScan::terraform()),
                    "pulumi preview" => Some(PlanScan::pulumi()),
                    _ => None,
                }
            } else {
                None
            },
            xcodebuild: (family == "xcodebuild" && profile.is_none()).then(XcodebuildScan::default),
            summary: Summary {
                kind: kind.into(),
                ..Default::default()
            },
            hash: Sha256::new(),
            file: String::new(),
            pending: None,
            failures: BTreeMap::new(),
            current_test: String::new(),
            in_failure_block: false,
            panic_lines: 0,
            go_tests: family == "go test" && profile.is_none(),
            go_ok: 0,
            go_no_tests: 0,
            go_ok_first: 0,
            go_ok_last: 0,
            go_ok_samples: Vec::new(),
            go_active: None,
            go_after_fail: None,
            commits,
            place: Place::Between,
            patched: false,
            discarded: false,
            ends_early: false,
            hunk: None,
            whole_hunks: true,
            combined_parents: 0,
            diff_raw_bytes: 0,
            diff_entries: Vec::new(),
            current_file: None,
            compact_bytes: 0,
            compact_overflowed: false,
        }
    }

    /// Read output that can stop in the middle of an item: a last hunk that holds
    /// fewer lines than its header announced is marked as cut off.
    pub fn ends_early(&mut self) {
        self.ends_early = true;
    }

    /// Count `line` against the current hunk's announced lines. A header or any
    /// line outside a hunk ends it, and a hunk header starts the next one.
    fn count_hunk(&mut self, line: &str) {
        if self.combined_parents >= 2 {
            if let Some(parents) = combined_hunk_parents(line) {
                self.combined_parents = parents;
                self.hunk = None;
                return;
            }
            if let Some(counts) = hunk_counts(line) {
                self.combined_parents = 0;
                self.hunk = Some(counts);
                return;
            }
            if !line.starts_with([' ', '+', '-', '\\']) {
                self.combined_parents = 0;
            }
            return;
        }
        let remaining = match (self.hunk, line.as_bytes().first()) {
            (Some((old, new)), Some(b' ')) if old > 0 && new > 0 => Some((old - 1, new - 1)),
            (Some((old, new)), Some(b'-')) if old > 0 => Some((old - 1, new)),
            (Some((old, new)), Some(b'+')) if new > 0 => Some((old, new - 1)),
            (Some(counts), Some(b'\\')) => Some(counts),
            // A hunk line past the announced count, or a short hunk, means a filter
            // changed the patch.
            (Some(counts), first) => {
                self.whole_hunks &= counts == (0, 0) && !matches!(first, Some(b' ' | b'-' | b'+'));
                None
            }
            (None, _) => None,
        };
        if remaining.is_some() {
            self.hunk = remaining;
        } else if let Some(parents) = combined_hunk_parents(line) {
            self.combined_parents = parents;
            self.hunk = None;
        } else {
            self.hunk = hunk_counts(line);
        }
    }

    pub fn observe(&mut self, text: &str, number: usize) {
        if (self.summary.kind.is_empty() && self.inventory.is_none()) || self.discarded {
            return;
        }
        if text.len() >= 256 * 1024
            || text.contains('\0')
            || self.summary.items.len() + self.failures.len() >= LIMIT
            || self.summary.outcomes.len() >= 128
        {
            self.discarded = true;
            return;
        }
        if let Some(inventory) = &mut self.inventory {
            self.discarded = !inventory.observe(text, number);
            return;
        }
        if self.summary.kind == "diff" {
            self.diff_raw_bytes += text.len();
        }
        let line = text.trim_end_matches('\n');
        if self.commits {
            self.discarded = !self.commit(line, number);
            return;
        }
        if self.summary.kind == "diff"
            && self.file.is_empty()
            && !line.is_empty()
            && diff_header_path(line).is_none()
        {
            if is_stat_line(line) || is_stat_summary(line) || is_stat_mode_line(line) {
                return;
            }
            self.discarded = true;
            return;
        }
        if self.summary.kind == "diff" {
            self.diff(line, number);
        } else if let Some(plan) = &mut self.plan {
            plan.observe(line, number);
        } else if let Some(xcodebuild) = &mut self.xcodebuild {
            xcodebuild.observe(line, number, justless_core::text::Stream::Stdout);
        } else if let Some(js) = &mut self.js_tests {
            js.observe(line, number, justless_core::text::Stream::Stdout);
        } else if let Some(polyglot) = &mut self.polyglot {
            let clean = strip_ansi_cow(line);
            polyglot.observe(&clean, number, justless_core::text::Stream::Stdout);
        } else if let Some(rspec) = &mut self.rspec {
            rspec.observe(line, number);
        } else if let Some(phpunit) = &mut self.phpunit {
            phpunit.observe(line, number);
        } else {
            if let Some(cargo) = &mut self.cargo {
                cargo.observe(line, number, justless_core::text::Stream::Stdout);
            }
            self.test(line, number);
        }
    }

    /// Read a line of stderr, where `cargo test`, JS runners, Terraform/Pulumi
    /// plans, and `xcodebuild` print test output or diagnostics.
    pub fn observe_stderr(&mut self, text: &str, number: usize) {
        if let Some(cargo) = &mut self.cargo {
            cargo.observe(text, number, justless_core::text::Stream::Stderr);
        }
        if let Some(js) = &mut self.js_tests
            && !self.discarded
        {
            if text.len() >= 256 * 1024 || text.contains('\0') {
                self.discarded = true;
                return;
            }
            js.observe(
                text.trim_end_matches('\n'),
                number,
                justless_core::text::Stream::Stderr,
            );
        }
        if let Some(polyglot) = &mut self.polyglot
            && !self.discarded
        {
            if text.len() >= 256 * 1024 || text.contains('\0') {
                self.discarded = true;
                return;
            }
            let clean = strip_ansi_cow(text.trim_end_matches('\n'));
            polyglot.observe(&clean, number, justless_core::text::Stream::Stderr);
        }
        if let Some(plan) = &mut self.plan
            && !self.discarded
        {
            if text.len() >= 256 * 1024 || text.contains('\0') {
                self.discarded = true;
                return;
            }
            plan.observe_stderr(text.trim_end_matches('\n'), number);
        }
        if let Some(xcodebuild) = &mut self.xcodebuild
            && !self.discarded
        {
            if text.len() >= 256 * 1024 || text.contains('\0') {
                self.discarded = true;
                return;
            }
            xcodebuild.observe(
                text.trim_end_matches('\n'),
                number,
                justless_core::text::Stream::Stderr,
            );
        }
    }

    fn flush(&mut self) {
        if let Some(mut item) = self.pending.take() {
            item.digest = format!("{:x}", self.hash.finalize_reset());
            self.summary.items.push(item);
        }
    }

    fn flush_compact_hunk(
        file: &mut ActiveDiffFile,
        compact_bytes: &mut usize,
        compact_overflowed: &mut bool,
    ) {
        let Some(mut hunk) = file.current_hunk.take() else {
            return;
        };
        if file.generated_folded {
            return;
        }
        let ws_only = !hunk.cut_off
            && hunk.combined_parents == 0
            && (hunk.ws_added > 0 || hunk.ws_deleted > 0)
            && hunk.ws_eligible
            && is_ws_only_block(
                &hunk.ws_block_rem,
                &hunk.ws_block_add,
                file.indent_significant,
            );
        if ws_only {
            file.whitespace_hunk_firsts.push(hunk.first);
            if file.hunks.is_none() {
                return;
            }
            let folded_header = format!(
                "{} (whitespace/indent only, -{} +{} lines) [stdout:{}-{}]",
                hunk.header, hunk.ws_deleted, hunk.ws_added, hunk.first, hunk.last
            );
            if !Self::reserve_compact_bytes(
                file,
                folded_header.len() + 1,
                compact_bytes,
                compact_overflowed,
            ) {
                return;
            }
            if let Some(hunks) = file.hunks.as_mut() {
                hunks.push(CompactHunk {
                    header: folded_header,
                    lines: Vec::new(),
                });
            }
            return;
        }
        if hunk.raw_overflowed {
            file.hunks = None;
            if file.is_svg {
                file.svg_overflowed = true;
            } else if file.is_generated || file.is_vendored {
                file.generated_folded = true;
                if !file.is_lockfile {
                    *compact_bytes = compact_bytes.saturating_sub(file.buffered_bytes);
                }
                file.buffered_bytes = 0;
            } else if !file.is_lockfile {
                *compact_overflowed = true;
            }
            return;
        }
        if file.hunks.is_none() {
            return;
        }
        hunk.ws_block_rem.clear();
        hunk.ws_block_add.clear();
        let trimmed = trim_hunk_context(&hunk.raw_lines, hunk.combined_parents);
        let added_bytes: usize =
            hunk.header.len() + 1 + trimmed.iter().map(|l| l.len() + 1).sum::<usize>();
        if !Self::reserve_compact_bytes(file, added_bytes, compact_bytes, compact_overflowed) {
            return;
        }
        if let Some(hunks) = file.hunks.as_mut() {
            hunks.push(CompactHunk {
                header: hunk.header,
                lines: trimmed,
            });
        }
    }

    fn reserve_compact_bytes(
        file: &mut ActiveDiffFile,
        added_bytes: usize,
        compact_bytes: &mut usize,
        compact_overflowed: &mut bool,
    ) -> bool {
        if file.is_lockfile {
            if file.buffered_bytes + added_bytes > LOCKFILE_BUFFER_CAP {
                file.hunks = None;
                return false;
            }
            file.buffered_bytes += added_bytes;
            return true;
        }
        if *compact_bytes + added_bytes > COMPACT_BUFFER_CAP {
            if file.is_svg {
                file.svg_overflowed = true;
            } else if file.is_generated || file.is_vendored {
                file.generated_folded = true;
                *compact_bytes = compact_bytes.saturating_sub(file.buffered_bytes);
                file.buffered_bytes = 0;
            } else {
                *compact_overflowed = true;
            }
            file.hunks = None;
            return false;
        }
        *compact_bytes += added_bytes;
        file.buffered_bytes += added_bytes;
        true
    }

    fn finish_diff_file(&mut self) {
        self.flush();
        let Some(mut file) = self.current_file.take() else {
            return;
        };
        Self::flush_compact_hunk(
            &mut file,
            &mut self.compact_bytes,
            &mut self.compact_overflowed,
        );
        if file.is_svg && !file.generated_folded && file.svg_overflowed {
            self.compact_overflowed = true;
        }
        let pure_rename = if !file.saw_hunk
            && file.added == 0
            && file.deleted == 0
            && !file.saw_non_rename_meta
            && let (Some(old), Some(new)) = (file.rename_from, file.rename_to)
        {
            Some((old, new))
        } else {
            None
        };
        let items_end = self.summary.items.len();
        self.diff_entries.push(DiffEntry::File(DiffFile {
            path: file.path,
            first: file.first,
            last: file.last,
            added: file.added,
            deleted: file.deleted,
            meta_lines: file.meta_lines,
            hunks: if file.generated_folded {
                None
            } else {
                file.hunks
            },
            items_start: file.items_start,
            items_end,
            generated_folded: file.generated_folded,
            vendored_folded: file.generated_folded && file.is_vendored && !file.is_generated,
            pure_rename,
            whitespace_hunk_firsts: file.whitespace_hunk_firsts,
            lockfile: file.is_lockfile,
        }));
    }

    /// Read one line of `git show` or `git log -p` output. Each commit header, from
    /// `commit SHA` through its message, is an item before the commit's file and
    /// hunk items. Supports optional `--stat` blocks before the patch and merge
    /// commits (`diff --cc` / `diff --combined`). A line out of place, such as a
    /// `--raw` tree diff or a custom `--format`, returns false.
    fn commit(&mut self, line: &str, n: usize) -> bool {
        const FIELDS: [&str; 6] = [
            "Merge: ",
            "Author: ",
            "AuthorDate: ",
            "Commit: ",
            "CommitDate: ",
            "Date: ",
        ];
        const HEADERS: [&str; 16] = [
            "index ",
            "mode ",
            "--- ",
            "+++ ",
            "old mode ",
            "new mode ",
            "deleted file mode ",
            "new file mode ",
            "similarity index ",
            "dissimilarity index ",
            "rename from ",
            "rename to ",
            "copy from ",
            "copy to ",
            "Binary files ",
            "GIT binary patch",
        ];
        let place = self.place;
        if let Some(id) = commit_id(line)
            && place != Place::Fields
        {
            self.finish_diff_file();
            self.file.clear();
            let item_index = self.summary.items.len();
            self.diff_entries.push(DiffEntry::Commit { item_index });
            let name = format!("commit {}", short(id, 12));
            self.pending = Some(Item::new(&name, NO_MESSAGE, n));
            self.place = Place::Fields;
        } else if line.is_empty() {
            // A blank line ends the fields, a `--stat` block, or the patch before
            // the next commit. Inside a `GIT binary patch` it separates the forward
            // and reverse binary chunks. It belongs to no item.
            self.place = match place {
                Place::Fields | Place::Message => Place::Message,
                Place::Stat | Place::AfterStat => Place::AfterStat,
                Place::BinaryPatch => Place::BinaryPatch,
                _ => Place::Between,
            };
            return true;
        } else if diff_header_path(line).is_some() && place != Place::Between {
            self.patched = true;
            self.place = Place::File;
        } else if is_hunk_header(line) && matches!(place, Place::File | Place::Hunk) {
            self.place = Place::Hunk;
        } else if place == Place::File && line == "GIT binary patch" {
            self.place = Place::BinaryPatch;
        } else if place == Place::Message && line == "---" {
            self.flush();
            self.place = Place::Stat;
            return true;
        } else if matches!(place, Place::Message | Place::Stat)
            && (is_stat_line(line) || is_stat_summary(line) || is_stat_mode_line(line))
        {
            if place == Place::Message {
                // Keep the commit header's `[stdout:first-last]` scoped to its
                // message, excluding the `--stat` block.
                self.flush();
            }
            self.place = Place::Stat;
            return true;
        } else {
            let fits = match place {
                Place::Between | Place::AfterStat | Place::Stat => false,
                Place::Fields => FIELDS.iter().any(|field| line.starts_with(field)),
                Place::Message => line.starts_with("    "),
                Place::File => HEADERS.iter().any(|header| line.starts_with(header)),
                Place::BinaryPatch => is_git_binary_patch_body(line),
                Place::Hunk => line.starts_with([' ', '+', '-', '\\']),
            };
            if !fits {
                return false;
            }
            if place == Place::Message
                && let Some(item) = &mut self.pending
                && item.detail == NO_MESSAGE
                && !line.trim().is_empty()
            {
                item.detail = short(line.trim(), 240);
            }
        }
        self.diff(line, n);
        true
    }

    fn diff(&mut self, line: &str, n: usize) {
        self.count_hunk(line);
        if let Some(path) = diff_header_path(line) {
            self.finish_diff_file();
            self.file = path.into_owned();
            let items_start = self.summary.items.len();
            let is_minified = is_minified_path(&self.file);
            let is_generated = crate::lockdiff::is_generated_path(&self.file)
                || is_minified
                || is_extra_generated_path(&self.file);
            let is_vendored = is_vendored_path(&self.file);
            let is_svg = !is_generated && !is_vendored && crate::lockdiff::is_svg_path(&self.file);
            let is_lockfile = crate::lockdiff::is_lockfile_path(&self.file);
            let indent_significant = is_indent_significant_path(&self.file);
            let mut item = Item::new(&self.file, "file metadata", n);
            item.file_first = n;
            self.pending = Some(item);
            self.current_file = Some(ActiveDiffFile {
                path: self.file.clone(),
                first: n,
                last: n,
                added: 0,
                deleted: 0,
                meta_lines: Vec::new(),
                saw_mode_header: false,
                rename_from: None,
                rename_to: None,
                saw_non_rename_meta: false,
                saw_hunk: false,
                hunks: if !is_lockfile && self.compact_overflowed {
                    None
                } else {
                    Some(Vec::new())
                },
                current_hunk: None,
                buffered_bytes: 0,
                raw_section_bytes: line.len() + 1,
                items_start,
                is_generated,
                is_vendored,
                is_minified,
                is_svg,
                is_lockfile,
                generated_folded: false,
                svg_overflowed: false,
                indent_significant,
                whitespace_hunk_firsts: Vec::new(),
            });
        } else if is_hunk_header(line) && !self.file.is_empty() {
            if let Some(file) = self.current_file.as_mut() {
                Self::flush_compact_hunk(
                    file,
                    &mut self.compact_bytes,
                    &mut self.compact_overflowed,
                );
                file.last = n;
                file.saw_hunk = true;
                if !file.generated_folded {
                    let combined = combined_hunk_parents(line).unwrap_or(0);
                    file.current_hunk = Some(ActiveCompactHunk {
                        header: line.to_owned(),
                        first: n,
                        last: n,
                        combined_parents: combined,
                        raw_lines: Vec::new(),
                        raw_bytes: 0,
                        raw_overflowed: file.hunks.is_none(),
                        cut_off: false,
                        ws_eligible: combined == 0,
                        ws_block_bytes: 0,
                        ws_block_rem: Vec::new(),
                        ws_block_add: Vec::new(),
                        ws_added: 0,
                        ws_deleted: 0,
                    });
                }
            }
            // Ordinary index/---/+++ headers contain blob hashes for the entire file.
            // Avoid invalidating independent hunks when just one of them changes.
            if self
                .pending
                .as_ref()
                .is_some_and(|i| i.detail == "file metadata")
            {
                self.pending = None;
                self.hash = Sha256::new();
            }
            self.flush();
            let mut item = Item::new(&self.file, line, n);
            if let Some(file) = self.current_file.as_ref() {
                item.file_first = file.first;
            }
            self.pending = Some(item);
        } else {
            if let Some(item) = &mut self.pending {
                if line.starts_with("old mode ")
                    || line.starts_with("new file mode ")
                    || line.starts_with("deleted file mode ")
                    || line.starts_with("copy from ")
                {
                    item.detail = short(line, 360);
                } else if line.starts_with("new mode ") && item.detail.starts_with("old mode ") {
                    item.detail = short(&format!("{} -> {line}", item.detail), 360);
                } else if line.starts_with("rename from ") {
                    if item.detail.starts_with("old mode ") {
                        item.detail = short(&format!("{}, {line}", item.detail), 360);
                    } else {
                        item.detail = short(line, 360);
                    }
                } else if (line.starts_with("Binary files ") || line == "GIT binary patch")
                    && item.detail == "file metadata"
                {
                    item.detail = short(line, 360);
                }
            }
            if let Some(file) = self.current_file.as_mut() {
                file.last = n;
                file.raw_section_bytes = file.raw_section_bytes.saturating_add(line.len() + 1);
                let in_hunk = self
                    .pending
                    .as_ref()
                    .is_some_and(|i| is_hunk_header(&i.detail));
                if in_hunk {
                    let (add, del) = hunk_line_delta(line, self.combined_parents);
                    if add {
                        file.added += 1;
                        if let Some(item) = &mut self.pending {
                            item.added += 1;
                        }
                    } else if del {
                        file.deleted += 1;
                        if let Some(item) = &mut self.pending {
                            item.deleted += 1;
                        }
                    }
                }
                let lines_so_far = file.last.saturating_sub(file.first) + 1;
                let should_fold_generated = !file.generated_folded
                    && ((file.is_minified
                        && (lines_so_far > crate::lockdiff::GENERATED_FOLD_LINES
                            || file.raw_section_bytes > MINIFIED_FOLD_BYTES
                            || (in_hunk && line.len() > MINIFIED_LINE_LEN)))
                        || ((file.is_generated || file.is_vendored)
                            && (lines_so_far > crate::lockdiff::GENERATED_FOLD_LINES
                                || file.raw_section_bytes > GENERATED_FOLD_BYTES))
                        || (file.is_svg
                            && file.added + file.deleted
                                > crate::lockdiff::SVG_FOLD_CHANGED_LINES));
                if should_fold_generated {
                    file.generated_folded = true;
                    file.current_hunk = None;
                    if !file.is_lockfile {
                        self.compact_bytes = self.compact_bytes.saturating_sub(file.buffered_bytes);
                    }
                    file.buffered_bytes = 0;
                    file.hunks = None;
                }
                if in_hunk {
                    if !file.generated_folded
                        && let Some(active_hunk) = file.current_hunk.as_mut()
                    {
                        active_hunk.last = n;
                        if active_hunk.ws_eligible {
                            if let Some(rest) = line.strip_prefix('-') {
                                active_hunk.ws_deleted += 1;
                                if active_hunk.ws_block_bytes + rest.len() <= WS_BLOCK_BUFFER_CAP {
                                    active_hunk.ws_block_bytes += rest.len() + 1;
                                    active_hunk.ws_block_rem.push(rest.to_owned());
                                } else {
                                    active_hunk.ws_eligible = false;
                                    active_hunk.ws_block_rem.clear();
                                    active_hunk.ws_block_add.clear();
                                }
                            } else if let Some(rest) = line.strip_prefix('+') {
                                active_hunk.ws_added += 1;
                                if active_hunk.ws_block_bytes + rest.len() <= WS_BLOCK_BUFFER_CAP {
                                    active_hunk.ws_block_bytes += rest.len() + 1;
                                    active_hunk.ws_block_add.push(rest.to_owned());
                                } else {
                                    active_hunk.ws_eligible = false;
                                    active_hunk.ws_block_rem.clear();
                                    active_hunk.ws_block_add.clear();
                                }
                            } else if line.starts_with(' ') {
                                if !active_hunk.ws_block_rem.is_empty()
                                    || !active_hunk.ws_block_add.is_empty()
                                {
                                    if !is_ws_only_block(
                                        &active_hunk.ws_block_rem,
                                        &active_hunk.ws_block_add,
                                        file.indent_significant,
                                    ) {
                                        active_hunk.ws_eligible = false;
                                    }
                                    active_hunk.ws_block_rem.clear();
                                    active_hunk.ws_block_add.clear();
                                    active_hunk.ws_block_bytes = 0;
                                }
                            } else {
                                // `\` ("\ No newline at end of file") or unexpected line is semantic.
                                active_hunk.ws_eligible = false;
                                active_hunk.ws_block_rem.clear();
                                active_hunk.ws_block_add.clear();
                            }
                        }
                        if !active_hunk.raw_overflowed {
                            let cap = if file.is_lockfile {
                                LOCKFILE_BUFFER_CAP
                            } else {
                                COMPACT_BUFFER_CAP
                            };
                            if active_hunk.raw_bytes + line.len() < cap * 2 {
                                active_hunk.raw_bytes += line.len() + 1;
                                active_hunk.raw_lines.push(line.to_owned());
                            } else {
                                active_hunk.raw_overflowed = true;
                                active_hunk.raw_lines.clear();
                            }
                        }
                    }
                } else {
                    if let Some(old) = line.strip_prefix("rename from ") {
                        file.rename_from = Some(justless_core::git_paths::shown_path(old));
                    } else if let Some(new) = line.strip_prefix("rename to ") {
                        let new = justless_core::git_paths::shown_path(new);
                        // The `diff --git` line splits a name holding ` b/` at a
                        // guess, where this line names the file exactly.
                        if new != file.path {
                            file.path.clone_from(&new);
                            self.file.clone_from(&new);
                            if let Some(item) = self
                                .pending
                                .as_mut()
                                .filter(|item| item.detail == "file metadata")
                            {
                                item.name.clone_from(&new);
                            }
                        }
                        file.rename_to = Some(new);
                    } else if line.starts_with("old mode ")
                        || line.starts_with("new mode ")
                        || line.starts_with("deleted file mode ")
                        || line.starts_with("new file mode ")
                        || line.starts_with("mode ")
                        || line.starts_with("Binary files ")
                        || line.starts_with("GIT binary patch")
                        || line.starts_with("copy from ")
                        || line.starts_with("copy to ")
                    {
                        file.saw_non_rename_meta = true;
                        if let Some(new) = line.strip_prefix("copy to ") {
                            let new = justless_core::git_paths::shown_path(new);
                            if new != file.path {
                                file.path.clone_from(&new);
                                self.file.clone_from(&new);
                                if let Some(item) = self
                                    .pending
                                    .as_mut()
                                    .filter(|item| item.detail == "file metadata")
                                {
                                    item.name.clone_from(&new);
                                }
                            }
                        }
                    }
                    if is_preserved_meta_header(line, file.saw_mode_header) {
                        if line.starts_with("new file mode ")
                            || line.starts_with("deleted file mode ")
                        {
                            file.saw_mode_header = true;
                        }
                        if file.meta_lines.len() < 16 {
                            file.meta_lines.push(line.to_owned());
                        }
                    }
                }
            }
        }
        if let Some(item) = &mut self.pending {
            // A hunk is compared by its lines, not by where it starts, so hunks
            // keep their identity when an earlier change shifts them.
            if !is_hunk_header(line) {
                self.hash.update(line.as_bytes());
                self.hash.update(b"\n");
            }
            item.last = n;
        }
    }

    fn test(&mut self, raw: &str, n: usize) {
        let indented = raw.starts_with([' ', '\t']);
        let line = raw.trim();
        if self.go_tests {
            if line.starts_with("ok  \t") || line.starts_with("ok\t") {
                self.go_active = None;
                self.go_after_fail = None;
                if self.go_ok_first == 0 {
                    self.go_ok_first = n;
                }
                self.go_ok_last = n;
                if line.contains("[no tests to run]") {
                    self.go_no_tests += 1;
                } else {
                    self.go_ok += 1;
                }
                if self.go_ok_samples.len() < 4 {
                    self.go_ok_samples.push(short(line, 220));
                }
                return;
            }
            if line.starts_with("?\t") && line.contains("[no test files]") {
                self.go_active = None;
                self.go_after_fail = None;
                if self.go_ok_first == 0 {
                    self.go_ok_first = n;
                }
                self.go_ok_last = n;
                self.go_no_tests += 1;
                if self.go_ok_samples.len() < 4 {
                    self.go_ok_samples.push(short(line, 220));
                }
                return;
            }
            if line.starts_with("FAIL\t") {
                self.go_active = None;
                self.go_after_fail = None;
                self.summary.outcomes.push(short(line, 220));
                return;
            }
            if let Some(rest) = line
                .strip_prefix("=== RUN")
                .or_else(|| line.strip_prefix("=== CONT"))
                .map(str::trim_start)
                && !rest.is_empty()
            {
                self.go_after_fail = None;
                let name = rest.split_whitespace().next().unwrap_or(rest);
                self.go_active = Some((short(name, 240), Vec::new()));
                return;
            }
            if line.starts_with("=== PAUSE")
                || line.starts_with("--- PASS:")
                || line.starts_with("--- SKIP:")
                || line == "PASS"
                || line == "FAIL"
            {
                self.go_active = None;
                self.go_after_fail = None;
                return;
            }
            if indented && !line.is_empty() && !line.starts_with("--- FAIL:") {
                if let Some((name, left)) = self.go_after_fail.as_mut() {
                    if let Some(item) = self.failures.get_mut(name.as_str()) {
                        let snippet = short(line, 200);
                        item.digest = justless_core::text::source_digest(
                            format!("{}{}", item.digest, snippet).as_bytes(),
                        );
                        item.detail = if item.detail.is_empty() {
                            snippet
                        } else {
                            short(&format!("{} {}", item.detail, snippet), 440)
                        };
                        item.last = n;
                    }
                    *left -= 1;
                    if *left == 0 {
                        self.go_after_fail = None;
                    }
                    return;
                }
                if let Some((_, lines)) = self.go_active.as_mut() {
                    if lines.len() < 3 {
                        lines.push((n, short(line, 200)));
                    }
                    return;
                }
            } else if !line.starts_with("--- FAIL:") {
                self.go_after_fail = None;
            }
        }
        let failed = if let Some(name) = line
            .strip_prefix("test ")
            .and_then(|s| s.strip_suffix(" ... FAILED"))
        {
            Some((name, ""))
        } else if let Some(outcome) = crate::cargo_tests::nextest_status(line) {
            if !outcome.failed {
                // A retry that passed makes the earlier failed attempts flaky.
                self.failures.remove(&short(outcome.target, 240));
            }
            outcome.failed.then_some((outcome.target, ""))
        } else if self.cargo.is_none()
            && !self.go_tests
            && let Some(entry) = line
                .strip_prefix("FAILED ")
                .or_else(|| line.strip_prefix("ERROR "))
        {
            Some(entry.split_once(" - ").unwrap_or((entry, "")))
        } else if self.cargo.is_none()
            && !self.go_tests
            && let Some(nodeid) = pytest_verbose_failure(line)
        {
            Some((nodeid, ""))
        } else {
            line.strip_prefix("--- FAIL: ")
                .map(|entry| (entry.split_whitespace().next().unwrap_or(entry), ""))
        };
        if let Some((name, detail)) = failed {
            let item = self
                .failures
                .entry(short(name, 240))
                .or_insert_with(|| Item::new(name, "", n));
            if !detail.is_empty() {
                item.digest = justless_core::text::source_digest(detail.as_bytes());
                item.detail = short(detail, 320);
                item.last = n;
            }
        }
        if self.go_tests
            && let Some(entry) = line.strip_prefix("--- FAIL: ")
        {
            let name = short(entry.split_whitespace().next().unwrap_or(entry), 240);
            if let Some((active, lines)) = self.go_active.take()
                && active == name
                && !lines.is_empty()
                && let Some(item) = self.failures.get_mut(&name)
            {
                item.first = lines[0].0;
                item.last = n;
                let joined = lines
                    .iter()
                    .map(|(_, text)| text.as_str())
                    .collect::<Vec<_>>()
                    .join(" ");
                item.digest = justless_core::text::source_digest(joined.as_bytes());
                item.detail = short(&joined, 440);
            } else if self
                .failures
                .get(&name)
                .is_some_and(|item| item.detail.is_empty())
            {
                self.go_after_fail = Some((name, 3));
            }
        }
        if let Some(name) = line
            .strip_prefix("---- ")
            .and_then(|s| s.strip_suffix(" stdout ----"))
        {
            self.current_test = short(name, 240);
            self.in_failure_block = true;
            // Until a panic names the reason, the block is the failure's evidence.
            if let Some(item) = self.failures.get_mut(&self.current_test)
                && item.detail.is_empty()
            {
                item.first = n;
                item.last = n;
            }
        } else if let Some(name) = line
            .strip_prefix("--- STDOUT:")
            .or_else(|| line.strip_prefix("--- STDERR:"))
            .and_then(|s| s.strip_suffix(" ---"))
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            self.current_test = short(name, 240);
            self.in_failure_block = false;
        } else if self.in_failure_block {
            if line.starts_with("failures:") || line.starts_with("test result:") {
                self.in_failure_block = false;
            } else if !line.trim().is_empty()
                && let Some(item) = self.failures.get_mut(&self.current_test)
                && item.detail.is_empty()
            {
                item.last = n;
            }
        }
        // Since Rust 1.73 the panic message follows the location on its own lines,
        // and it is what tells failures at the same location apart.
        let mut message = false;
        if self.panic_lines > 0 {
            if line.is_empty()
                || line.starts_with("note:")
                || line.starts_with("stack backtrace:")
                || line.starts_with("---- ")
                || line.starts_with("--- ")
            {
                self.panic_lines = 0;
            } else if let Some(item) = self.failures.get_mut(&self.current_test) {
                item.digest = justless_core::text::source_digest(
                    format!("{}{}", item.digest, line).as_bytes(),
                );
                item.detail = short(&format!("{} {}", item.detail, short(line, 200)), 440);
                item.last = n;
                self.panic_lines -= 1;
                message = true;
            }
        }
        if let Some((_, location)) = line.split_once(" panicked at ")
            && let Some(item) = self.failures.get_mut(&self.current_test)
        {
            item.first = n;
            item.last = n;
            item.digest = justless_core::text::source_digest(location.as_bytes());
            item.detail = short(location, 200);
            self.panic_lines = if location.ends_with(':') { 3 } else { 0 };
        }
        if !message
            && (line.starts_with("assertion ")
                || line.starts_with("left:")
                || line.starts_with("right:"))
            && let Some(item) = self.failures.get_mut(&self.current_test)
            && n.saturating_sub(item.last) <= 2
        {
            item.digest =
                justless_core::text::source_digest(format!("{}{}", item.digest, line).as_bytes());
            item.detail = short(&format!("{} {}", item.detail, line), 440);
            item.last = n;
        }
        if line.starts_with("test result:")
            || line.starts_with("Tests:")
            || line.starts_with("Test Suites:")
            || line.starts_with("ok  \t")
            || (line.starts_with("Summary [")
                && (line.contains(" tests run:") || line.contains(" test run:")))
            || ((line.contains(" passed")
                || line.contains(" failed")
                || line.contains(" error")
                || line.contains(" skipped")
                || line.contains(" xfailed"))
                && line.contains(" in ")
                && line
                    .trim_start_matches(['=', ' '])
                    .starts_with(|c: char| c.is_ascii_digit()))
        {
            self.summary
                .outcomes
                .push(short(line.trim_matches(['=', ' ']), 220));
        }
    }

    pub fn finish(mut self) -> Summary {
        // Commit headers with no patch, as a plain log or `git show -s` prints,
        // keep the ordinary preview.
        if self.discarded || (self.commits && !self.patched) {
            return Summary::default();
        }
        if let Some(inventory) = self.inventory {
            return inventory.finish();
        }
        if let Some(js) = self.js_tests {
            let Some(report) = js.finish() else {
                return Summary::default();
            };
            self.summary.kind = "tests".into();
            self.summary.items = report.summary_items();
            self.summary.outcomes = report.totals.clone();
            self.summary.js = Some(report);
            return self.summary;
        }
        if let Some(polyglot) = self.polyglot {
            let Some((items, outcomes)) = polyglot.finish_summary() else {
                return Summary::default();
            };
            self.summary.items = items;
            self.summary.outcomes = outcomes;
            return self.summary;
        }
        if let Some(rspec) = self.rspec {
            let (items, outcomes) = rspec.finish();
            self.summary.items = items;
            self.summary.outcomes = outcomes;
            return self.summary;
        }
        if let Some(phpunit) = self.phpunit {
            let (items, outcomes) = phpunit.finish();
            self.summary.items = items;
            self.summary.outcomes = outcomes;
            return self.summary;
        }
        if let Some(plan) = self.plan {
            let (items, outcomes, details) = plan.finish();
            self.summary.items = items;
            self.summary.outcomes = outcomes;
            self.summary.plan = details;
            return self.summary;
        }
        if let Some(xcodebuild) = self.xcodebuild {
            let Some((items, outcomes, details)) = xcodebuild.finish() else {
                return Summary::default();
            };
            self.summary.items = items;
            self.summary.outcomes = outcomes;
            self.summary.xcodebuild = Some(details);
            return self.summary;
        }
        // A hunk that a filter such as `grep` thinned out tells nothing about where
        // the output stopped.
        if self.ends_early
            && self.whole_hunks
            && self.hunk.is_some_and(|counts| counts != (0, 0))
            && let Some(item) = &mut self.pending
        {
            item.detail.push_str(" (cut off)");
            if let Some(hunk) = self
                .current_file
                .as_mut()
                .and_then(|file| file.current_hunk.as_mut())
            {
                hunk.header.push_str(" (cut off)");
                hunk.cut_off = true;
            }
        }
        self.finish_diff_file();
        self.summary.diff_raw_bytes = self.diff_raw_bytes;
        self.summary.compact_overflowed = self.compact_overflowed;
        self.summary.diff_entries = self.diff_entries;
        self.summary.items.extend(self.failures.into_values());
        let go_passed = self.go_ok + self.go_no_tests;
        if go_passed > 4 {
            let mut note = format!("go test: {} passed package(s)", self.go_ok);
            if self.go_no_tests > 0 {
                let _ = write!(note, ", {} without tests", self.go_no_tests);
            }
            let _ = write!(note, " [stdout:{}-{}]", self.go_ok_first, self.go_ok_last);
            self.summary.outcomes.push(note);
        } else {
            self.summary.outcomes.extend(self.go_ok_samples);
        }
        self.summary.cargo = self.cargo.and_then(crate::cargo_tests::Scan::finish);
        self.summary
    }
}

// ---------------------------------------------------------------------------
// RSpec and PHPUnit / ParaTest / Pest structured test parsers
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum RspecSection {
    #[default]
    None,
    Failures,
    FailedExamples,
    LoadError,
}

#[derive(Default)]
struct RspecScan {
    section: RspecSection,
    failures: Vec<Item>,
    enriched_by_failed_examples: Vec<bool>,
    fallback_locs: Vec<Option<String>>,
    by_desc: BTreeMap<String, VecDeque<usize>>,
    current: Option<usize>,
    capture_after_error: usize,
    saw_backtrace: bool,
    in_multiline_failure_expr: bool,
    detail_lines: usize,
    outcomes: Vec<String>,
}

impl RspecScan {
    fn observe(&mut self, raw: &str, n: usize) {
        let cleaned = strip_ansi_cow(raw);
        let line = cleaned.as_ref();
        let trimmed = line.trim();

        if trimmed == "Failures:" {
            self.section = RspecSection::Failures;
            self.current = None;
            return;
        }
        if trimmed == "Failed examples:" {
            self.section = RspecSection::FailedExamples;
            self.current = None;
            return;
        }
        if trimmed == "Pending:"
            || trimmed.starts_with("Pending: (Failures listed here")
            || trimmed.starts_with("Finished in ")
            || trimmed == "No examples found."
            || trimmed.starts_with("Randomized with seed ")
            || trimmed.starts_with("Coverage report ")
            || (trimmed.starts_with("Top ") && trimmed.contains(" slowest example"))
        {
            self.section = RspecSection::None;
            self.current = None;
            return;
        }
        if trimmed.starts_with("An error occurred while loading ")
            || trimmed.starts_with("An error occurred in ")
        {
            let name = trimmed.trim_end_matches('.');
            let idx = self.failures.len();
            self.failures.push(Item::new(name, "", n));
            self.enriched_by_failed_examples.push(true);
            self.fallback_locs.push(None);
            self.section = RspecSection::LoadError;
            self.current = Some(idx);
            self.detail_lines = 0;
            return;
        }
        if is_rspec_totals(trimmed) {
            self.section = RspecSection::None;
            self.current = None;
            self.outcomes.push(short(trimmed, 220));
            return;
        }

        match self.section {
            RspecSection::None => {}
            RspecSection::Failures => {
                if let Some(desc) = parse_numbered_heading(trimmed) {
                    let idx = self.failures.len();
                    self.failures.push(Item::new(desc, "", n));
                    self.enriched_by_failed_examples.push(false);
                    self.fallback_locs.push(None);
                    self.by_desc
                        .entry(desc.to_owned())
                        .or_default()
                        .push_back(idx);
                    self.current = Some(idx);
                    self.capture_after_error = 0;
                    self.saw_backtrace = false;
                    self.in_multiline_failure_expr = false;
                    return;
                }
                if let Some(idx) = self.current {
                    let item = &mut self.failures[idx];
                    if trimmed.is_empty() {
                        if self.in_multiline_failure_expr {
                            self.in_multiline_failure_expr = false;
                            self.capture_after_error = self.capture_after_error.max(2);
                        }
                        return;
                    }
                    item.last = n;
                    if trimmed.starts_with("Failure/Error:") {
                        if item.detail.is_empty() {
                            item.detail = short(trimmed, 360);
                        } else {
                            item.detail = short(&format!("{} | {trimmed}", item.detail), 360);
                        }
                        item.digest = justless_core::text::source_digest(item.detail.as_bytes());
                        self.capture_after_error = 3;
                        self.saw_backtrace = false;
                        self.in_multiline_failure_expr = trimmed == "Failure/Error:";
                    } else if let Some(rest) = trimmed.strip_prefix("# ") {
                        self.capture_after_error = 0;
                        self.saw_backtrace = true;
                        self.in_multiline_failure_expr = false;
                        if self.fallback_locs[idx].is_none()
                            && let Some(loc) = extract_rspec_backtrace_loc(rest)
                        {
                            self.fallback_locs[idx] = Some(loc.to_owned());
                        }
                    } else if trimmed.starts_with("Diff:") {
                        self.capture_after_error = 0;
                        self.saw_backtrace = true;
                        self.in_multiline_failure_expr = false;
                    } else if !self.saw_backtrace
                        && !trimmed.starts_with("(compared using")
                        && !trimmed.starts_with("Shared Example Group:")
                    {
                        if self.capture_after_error > 0 {
                            append_item_snippet(item, trimmed);
                            self.capture_after_error -= 1;
                        } else if trimmed.starts_with("expected")
                            || trimmed.starts_with("got:")
                            || trimmed.starts_with("got ")
                            || is_ruby_exception_header(trimmed)
                        {
                            append_item_snippet(item, trimmed);
                            self.capture_after_error = 1;
                        }
                    }
                }
            }
            RspecSection::FailedExamples => {
                if let Some(rest) = trimmed.strip_prefix("rspec ")
                    && let Some((loc, desc)) = rest.split_once(" # ")
                {
                    let loc = loc.trim();
                    let desc = desc.trim();
                    if let Some(queue) = self.by_desc.get_mut(desc)
                        && let Some(idx) = queue.pop_front()
                    {
                        self.failures[idx].name = short(&format!("{loc} {desc}"), 320);
                        self.enriched_by_failed_examples[idx] = true;
                    } else {
                        self.failures
                            .push(Item::new(&format!("{loc} {desc}"), "", n));
                        self.enriched_by_failed_examples.push(true);
                        self.fallback_locs.push(None);
                    }
                }
            }
            RspecSection::LoadError => {
                if let Some(idx) = self.current {
                    let item = &mut self.failures[idx];
                    if trimmed.is_empty() {
                        return;
                    }
                    item.last = n;
                    if trimmed.starts_with("# ") {
                        self.detail_lines = 5;
                    } else if trimmed == "Failure/Error:" {
                        // Bare multiline Failure/Error header: save detail slots for the
                        // exception class and message that follow.
                    } else if self.detail_lines < 5 {
                        append_item_snippet(item, trimmed);
                        self.detail_lines += 1;
                    }
                }
            }
        }
    }

    fn finish(mut self) -> (Vec<Item>, Vec<String>) {
        for (idx, item) in self.failures.iter_mut().enumerate() {
            if !self.enriched_by_failed_examples[idx]
                && let Some(loc) = self.fallback_locs[idx].as_deref()
                && !item.name.contains(loc)
            {
                item.name = short(&format!("{loc} {}", item.name), 320);
            }
        }
        (self.failures, self.outcomes)
    }
}

fn extract_rspec_backtrace_loc(rest: &str) -> Option<&str> {
    let loc = rest.split(":in ").next().unwrap_or(rest).trim();
    if (loc.starts_with("./") || loc.contains("_spec.rb:")) && loc.contains(':') {
        Some(loc)
    } else {
        None
    }
}

fn is_ruby_exception_header(trimmed: &str) -> bool {
    let Some(head) = trimmed.strip_suffix(':') else {
        return false;
    };
    !head.is_empty()
        && head.as_bytes()[0].is_ascii_uppercase()
        && head
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b':'))
        && (head.ends_with("Error") || head.ends_with("Exception") || head.contains("::"))
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum PhpunitSection {
    #[default]
    None,
    Failure,
    Risky,
    PestFail,
}

#[derive(Default)]
struct PhpunitScan {
    section: PhpunitSection,
    current: Option<Item>,
    current_is_risky: bool,
    detail_lines: usize,
    saw_blank_after_detail: bool,
    failures: Vec<Item>,
    pest_class: String,
    pest_class_warn: bool,
    pest_fallback: Vec<Item>,
    outcomes: Vec<String>,
    pending_banner: Option<String>,
}

impl PhpunitScan {
    fn flush(&mut self) {
        if let Some(mut item) = self.current.take() {
            if self.current_is_risky && !item.detail.starts_with("[risky]") {
                item.detail = if item.detail.is_empty() {
                    "[risky]".to_owned()
                } else {
                    short(&format!("[risky] {}", item.detail), 360)
                };
                item.digest = justless_core::text::source_digest(item.detail.as_bytes());
            }
            self.failures.push(item);
        }
        self.current_is_risky = false;
        self.detail_lines = 0;
        self.saw_blank_after_detail = false;
    }

    fn observe(&mut self, raw: &str, n: usize) {
        let cleaned = strip_ansi_cow(raw);
        let line = cleaned.as_ref();
        let trimmed = line.trim();

        if is_phpunit_failure_section(trimmed) {
            self.flush();
            self.section = PhpunitSection::Failure;
            return;
        }
        if is_phpunit_risky_section(trimmed) {
            self.flush();
            self.section = PhpunitSection::Risky;
            return;
        }
        if is_phpunit_other_section(trimmed) {
            self.flush();
            self.section = PhpunitSection::None;
            return;
        }
        if trimmed == "--" || trimmed.starts_with("───") {
            self.flush();
            self.section = PhpunitSection::None;
            return;
        }
        if matches!(
            trimmed,
            "FAILURES!"
                | "ERRORS!"
                | "RISKY!"
                | "WARNINGS!"
                | "OK, but there were issues!"
                | "OK, but incomplete, skipped, or risky tests!"
        ) {
            self.flush();
            self.section = PhpunitSection::None;
            self.pending_banner = Some(trimmed.to_owned());
            return;
        }
        if trimmed.starts_with("OK (") || trimmed == "No tests executed!" {
            self.flush();
            self.section = PhpunitSection::None;
            self.outcomes.push(short(trimmed, 220));
            return;
        }
        if trimmed.starts_with("Tests:") {
            self.flush();
            self.section = PhpunitSection::None;
            let norm = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
            let line = match self.pending_banner.take() {
                Some(banner) => format!("{banner} {norm}"),
                None => norm,
            };
            self.outcomes.push(short(&line, 220));
            return;
        }
        if trimmed.starts_with("Duration:") {
            self.flush();
            self.section = PhpunitSection::None;
            return;
        }
        if let Some(rest) = trimmed.strip_prefix("FAILED  ").or_else(|| {
            trimmed
                .strip_prefix("FAILED ")
                .filter(|r| r.contains(" > ") || r.contains(" → "))
        }) {
            let name = rest.trim();
            if !name.is_empty() {
                self.flush();
                self.current = Some(Item::new(name, "", n));
                self.section = PhpunitSection::PestFail;
                return;
            }
        }
        if let Some(cls) = trimmed.strip_prefix("PASS  ").map(str::trim)
            && !cls.is_empty()
        {
            self.pest_class.clear();
            self.pest_class_warn = false;
            return;
        }
        if let Some(cls) = trimmed.strip_prefix("FAIL  ").map(str::trim)
            && !cls.is_empty()
        {
            self.pest_class = cls.to_owned();
            self.pest_class_warn = false;
            return;
        }
        if let Some(cls) = trimmed
            .strip_prefix("WARN  ")
            .or_else(|| trimmed.strip_prefix("RISKY  "))
            .map(str::trim)
            && !cls.is_empty()
        {
            self.pest_class = cls.to_owned();
            self.pest_class_warn = true;
            return;
        }

        match self.section {
            PhpunitSection::None => {
                if !self.pest_class.is_empty() {
                    if self.pest_class_warn
                        && let Some(rest) = trimmed.strip_prefix("! ").map(str::trim)
                        && !rest.is_empty()
                    {
                        let body = strip_pest_timing(rest);
                        let (test_name, reason) = body
                            .split_once(" → ")
                            .map_or((body, "risky test"), |(t, r)| (t.trim(), r.trim()));
                        let full = format!("{} > {test_name}", self.pest_class);
                        let detail = format!("[risky] {reason}");
                        let mut item = Item::new(&full, &detail, n);
                        item.digest = justless_core::text::source_digest(item.detail.as_bytes());
                        self.failures.push(item);
                    } else if !self.pest_class_warn
                        && let Some(rest) = trimmed
                            .strip_prefix("⨯ ")
                            .or_else(|| trimmed.strip_prefix("✕ "))
                            .map(str::trim)
                        && !rest.is_empty()
                    {
                        let body = strip_pest_timing(rest);
                        let (test_name, reason) = body
                            .split_once(" → ")
                            .map_or((body, ""), |(t, r)| (t.trim(), r.trim()));
                        let full = format!("{} > {test_name}", self.pest_class);
                        let mut item = Item::new(&full, reason, n);
                        if !item.detail.is_empty() {
                            item.digest =
                                justless_core::text::source_digest(item.detail.as_bytes());
                        }
                        self.pest_fallback.push(item);
                    }
                }
            }
            PhpunitSection::Failure | PhpunitSection::Risky => {
                if !line.starts_with([' ', '\t'])
                    && let Some(name) = parse_numbered_heading(trimmed)
                {
                    self.flush();
                    self.current = Some(Item::new(name, "", n));
                    self.current_is_risky = self.section == PhpunitSection::Risky;
                    return;
                }
                if let Some(item) = self.current.as_mut() {
                    if trimmed.is_empty() {
                        if self.detail_lines > 0 {
                            self.saw_blank_after_detail = true;
                        }
                        return;
                    }
                    item.last = n;
                    if !self.saw_blank_after_detail
                        && self.detail_lines < 3
                        && !(self.detail_lines > 0
                            && matches!(trimmed, "--- Expected" | "+++ Actual" | "@@ @@"))
                    {
                        append_item_snippet(item, trimmed);
                        self.detail_lines += 1;
                    }
                }
            }
            PhpunitSection::PestFail => {
                if let Some(item) = self.current.as_mut() {
                    if trimmed.is_empty() {
                        if self.detail_lines > 0 {
                            self.saw_blank_after_detail = true;
                        }
                        return;
                    }
                    item.last = n;
                    if !self.saw_blank_after_detail
                        && self.detail_lines < 3
                        && !trimmed.starts_with("at ")
                        && !trimmed.contains('▕')
                    {
                        append_item_snippet(item, trimmed);
                        self.detail_lines += 1;
                    }
                }
            }
        }
    }

    fn finish(mut self) -> (Vec<Item>, Vec<String>) {
        self.flush();
        if self.failures.is_empty() && !self.pest_fallback.is_empty() {
            self.failures = self.pest_fallback;
        }
        if let Some(banner) = self.pending_banner.take() {
            self.outcomes.push(banner);
        }
        (self.failures, self.outcomes)
    }
}

fn strip_pest_timing(text: &str) -> &str {
    let trimmed = text.trim_end();
    if let Some((head, tail)) = trimmed.rsplit_once(' ')
        && let Some(num) = tail.strip_suffix('s')
        && !num.is_empty()
        && num.bytes().all(|b| b.is_ascii_digit() || b == b'.')
    {
        return head.trim_end();
    }
    trimmed
}

fn append_item_snippet(item: &mut Item, trimmed: &str) {
    let snippet = short(trimmed, 180);
    item.detail = if item.detail.is_empty() {
        snippet
    } else {
        short(&format!("{} {snippet}", item.detail), 360)
    };
    item.digest = justless_core::text::source_digest(item.detail.as_bytes());
}

/// Parse a top-level numbered failure heading such as `1) Foo#bar` (requiring
/// pure digits before `)` so RSpec aggregate sub-items like `1.1)` stay attached
/// to their parent failure).
fn parse_numbered_heading(trimmed: &str) -> Option<&str> {
    let (num, rest) = trimmed.split_once(") ")?;
    if !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit()) {
        let desc = rest.trim();
        (!desc.is_empty()).then_some(desc)
    } else {
        None
    }
}

fn is_rspec_totals(trimmed: &str) -> bool {
    if !trimmed.as_bytes().first().is_some_and(u8::is_ascii_digit) || !trimmed.contains(" example")
    {
        return false;
    }
    static RSPEC_TOTALS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^\d+ examples?, \d+ failures?(?:, \d+ pending)?(?:, \d+ errors? occurred outside of examples)?$")
            .unwrap()
    });
    RSPEC_TOTALS.is_match(trimmed)
}

fn is_phpunit_failure_section(trimmed: &str) -> bool {
    if !trimmed.starts_with("There ") {
        return false;
    }
    static PHPUNIT_FAIL_SEC: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^There (?:was 1|were \d+) (?:error|errors|failure|failures):$").unwrap()
    });
    PHPUNIT_FAIL_SEC.is_match(trimmed)
}

fn is_phpunit_risky_section(trimmed: &str) -> bool {
    if !trimmed.starts_with("There ") {
        return false;
    }
    static PHPUNIT_RISKY_SEC: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^There (?:was 1|were \d+) risky tests?:$").unwrap());
    PHPUNIT_RISKY_SEC.is_match(trimmed)
}

fn is_phpunit_other_section(trimmed: &str) -> bool {
    trimmed.starts_with("There was ") || trimmed.starts_with("There were ")
}

/// Whether `address` is a Terraform/OpenTofu resource address (allowing spaces
/// only inside `[...]` `for_each` keys or `(...)` deposed/tainted qualifiers).
fn is_valid_tf_address(address: &str) -> bool {
    if address.is_empty() || !address.contains('.') {
        return false;
    }
    let first = address.as_bytes()[0];
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return false;
    }
    let mut bracket_depth = 0usize;
    let mut paren_depth = 0usize;
    let mut prev_was_space = false;
    for ch in address.chars() {
        match ch {
            '[' => bracket_depth += 1,
            ']' => bracket_depth = bracket_depth.saturating_sub(1),
            '(' => paren_depth += 1,
            ')' => paren_depth = paren_depth.saturating_sub(1),
            ' ' => {
                // Allow spaces inside `[...]` / `(...)` and a single space directly
                // before an opening `(` such as `aws_instance.web (deposed object abc)`.
                if bracket_depth == 0 && paren_depth == 0 {
                    prev_was_space = true;
                    continue;
                }
            }
            _ => {
                if prev_was_space {
                    return false;
                }
            }
        }
        prev_was_space = false;
    }
    !prev_was_space && bracket_depth == 0 && paren_depth == 0
}

/// Parse a Terraform/OpenTofu resource plan header such as
/// `aws_instance.web[0] will be created` or `module.net.aws_subnet.a must be replaced`.
fn terraform_action(rest: &str) -> Option<(&'static str, &str, &str)> {
    const ACTIONS: &[(&str, &str)] = &[
        (" must be replaced", "-/+"),
        (" is tainted, so it must be replaced", "-/+"),
        (" is tainted, so must be replaced", "-/+"),
        (" will be created", "+"),
        (" will be imported", "+"),
        (" will be updated in-place", "~"),
        (" will be destroyed", "-"),
        (" will be read during apply", "<="),
        (" has moved to ", "->"),
        (" will be forgotten", "x"),
        (" will no longer be managed", "x"),
    ];
    for &(phrase, glyph) in ACTIONS {
        if let Some(pos) = rest.find(phrase) {
            let address = rest[..pos].trim();
            let action = rest[pos..].trim();
            if is_valid_tf_address(address) {
                return Some((glyph, address, action));
            }
        }
    }
    None
}

/// Risk-first ordering for IaC plan changes: destroys (`-`/`--`) and
/// replacements (`-/+`/`+/-`/`+-`/`++`) are always pinned before updates (`~`)
/// and creates (`+`), preserving original plan order within each tier.
fn plan_item_priority(item: &Item) -> u8 {
    if item.name.starts_with("- ") || item.name.starts_with("-- ") {
        0
    } else if item.name.starts_with("-/+ ")
        || item.name.starts_with("+/- ")
        || item.name.starts_with("+- ")
        || item.name.starts_with("++ ")
    {
        1
    } else if item.name.starts_with("~ ") {
        2
    } else if item.name.starts_with("+ ") {
        3
    } else {
        4
    }
}

// ---------------------------------------------------------------------------
// Terraform / OpenTofu and Pulumi structured plan parser
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum PlanEngine {
    Terraform,
    Pulumi,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PulumiSection {
    Header,
    Tree,
    Diff,
    Outputs,
    Diagnostics,
    Resources,
}

struct ActiveTfResource {
    glyph: &'static str,
    address: String,
    action: String,
    first: usize,
    last: usize,
    depth: usize,
    block_stack: Vec<(usize, String)>,
    changed_attrs: Vec<String>,
    changed_extra: usize,
    forces_attrs: Vec<String>,
    forces_extra: usize,
    is_update: bool,
    is_replace: bool,
}

struct ActiveTfDiag {
    first: usize,
    last: usize,
    headline: String,
    location: Vec<String>,
    detail: Option<String>,
}

#[derive(Default)]
struct TfDiagState {
    pending_box_start: Option<usize>,
    active: Option<ActiveTfDiag>,
}

impl TfDiagState {
    fn flush(&mut self, stream: &str, out: &mut Vec<String>) {
        let Some(diag) = self.active.take() else {
            return;
        };
        if out.len() >= LIMIT {
            return;
        }
        let last = if diag.last == 0 {
            diag.first
        } else {
            diag.last
        };
        let range = StreamRangeTag(stream, diag.first, last);
        let line = if !diag.location.is_empty() {
            format!("{} ({}) {range}", diag.headline, diag.location.join(" "))
        } else if let Some(detail) = diag.detail {
            format!("{} — {detail} {range}", diag.headline)
        } else {
            format!("{} {range}", diag.headline)
        };
        out.push(line);
    }

    fn starts_diag(trimmed: &str) -> bool {
        if trimmed == "╷" || trimmed.starts_with("Warning:") || trimmed.starts_with("Error:") {
            return true;
        }
        if let Some(inner) = trimmed.strip_prefix('│').map(str::trim) {
            return inner.starts_with("Warning:") || inner.starts_with("Error:");
        }
        false
    }

    fn observe(&mut self, raw: &str, n: usize, stream: &str, out: &mut Vec<String>) -> bool {
        let trimmed = raw.trim();
        if trimmed == "╷" {
            self.flush(stream, out);
            self.pending_box_start = Some(n);
            return true;
        }
        if trimmed == "╵" {
            if let Some(diag) = self.active.as_mut() {
                diag.last = n;
            }
            self.flush(stream, out);
            self.pending_box_start = None;
            return true;
        }
        let (is_bar, inner) = match trimmed.strip_prefix('│') {
            Some(rest) => (true, rest.trim()),
            None => (false, trimmed),
        };
        if inner.starts_with("Warning:") || inner.starts_with("Error:") {
            self.flush(stream, out);
            if is_bar {
                let first = self.pending_box_start.take().unwrap_or(n);
                self.active = Some(ActiveTfDiag {
                    first,
                    last: n,
                    headline: short(inner, 240),
                    location: Vec::new(),
                    detail: None,
                });
            } else {
                self.pending_box_start = None;
                if out.len() < LIMIT {
                    out.push(format!("{} [{stream}:{n}]", short(inner, 240)));
                }
            }
            return true;
        }
        if is_bar && let Some(diag) = self.active.as_mut() {
            diag.last = n;
            if inner.starts_with("with ") || inner.starts_with("on ") {
                if diag.location.len() < 2 {
                    diag.location.push(short(inner.trim_end_matches(':'), 120));
                }
            } else if diag.detail.is_none()
                && !inner.is_empty()
                && !inner.chars().next().is_some_and(|c| c.is_ascii_digit())
            {
                diag.detail = Some(short(inner, 120));
            }
            return true;
        }
        self.pending_box_start = None;
        self.flush(stream, out);
        false
    }
}

struct ActivePulumiDiff {
    glyph: &'static str,
    res_type: String,
    res_name: Option<String>,
    action: String,
    first: usize,
    last: usize,
    depth: usize,
    changed_fields: Vec<String>,
    changed_extra: usize,
    track_fields: bool,
}

struct PlanScan {
    engine: PlanEngine,
    items: Vec<Item>,
    outcomes: Vec<String>,
    details: PlanDetails,
    hash: Sha256,
    tf_active: Option<ActiveTfResource>,
    tf_in_outputs: bool,
    tf_stdout_diag: TfDiagState,
    tf_stderr_diag: TfDiagState,
    pulumi_section: PulumiSection,
    pulumi_active: Option<ActivePulumiDiff>,
    pulumi_in_same_block: bool,
    pulumi_resources: Vec<String>,
    pulumi_diag_subject: Option<(String, usize)>,
    pulumi_stderr_diag_subject: Option<(String, usize)>,
    pulumi_in_stderr_diag: bool,
}

impl PlanScan {
    fn terraform() -> Self {
        Self::new(PlanEngine::Terraform)
    }

    fn pulumi() -> Self {
        let mut scan = Self::new(PlanEngine::Pulumi);
        scan.details.pulumi = true;
        scan
    }

    fn new(engine: PlanEngine) -> Self {
        Self {
            engine,
            items: Vec::new(),
            outcomes: Vec::new(),
            details: PlanDetails::default(),
            hash: Sha256::new(),
            tf_active: None,
            tf_in_outputs: false,
            tf_stdout_diag: TfDiagState::default(),
            tf_stderr_diag: TfDiagState::default(),
            pulumi_section: PulumiSection::Header,
            pulumi_active: None,
            pulumi_in_same_block: false,
            pulumi_resources: Vec::new(),
            pulumi_diag_subject: None,
            pulumi_stderr_diag_subject: None,
            pulumi_in_stderr_diag: false,
        }
    }

    fn observe(&mut self, raw: &str, n: usize) {
        let clean = strip_ansi_cow(raw);
        let line = clean.strip_suffix('\r').unwrap_or(&clean);
        match self.engine {
            PlanEngine::Terraform => self.observe_terraform(line, n),
            PlanEngine::Pulumi => self.observe_pulumi(line, n),
        }
    }

    fn observe_stderr(&mut self, raw: &str, n: usize) {
        let clean = strip_ansi_cow(raw);
        let line = clean.strip_suffix('\r').unwrap_or(&clean);
        match self.engine {
            PlanEngine::Terraform => {
                self.tf_stderr_diag
                    .observe(line, n, "stderr", &mut self.details.diagnostics);
            }
            PlanEngine::Pulumi => {
                let trimmed = line.trim();
                if trimmed == "Diagnostics:" {
                    self.pulumi_in_stderr_diag = true;
                    self.pulumi_stderr_diag_subject = None;
                } else if self.pulumi_in_stderr_diag {
                    if trimmed.is_empty() {
                        self.pulumi_stderr_diag_subject = None;
                    } else {
                        observe_pulumi_diag_line(
                            trimmed,
                            n,
                            "stderr",
                            &mut self.pulumi_stderr_diag_subject,
                            &mut self.details.diagnostics,
                        );
                    }
                } else if starts_with_diag_level(trimmed) && self.details.diagnostics.len() < LIMIT
                {
                    self.details
                        .diagnostics
                        .push(format!("{} [stderr:{n}]", short(trimmed, 240)));
                }
            }
        }
    }

    fn flush_tf(&mut self) {
        let Some(res) = self.tf_active.take() else {
            return;
        };
        let detail = if !res.forces_attrs.is_empty() {
            format!(
                "{} (replace: {})",
                res.action,
                format_attr_list(&res.forces_attrs, res.forces_extra)
            )
        } else if res.is_update && !res.changed_attrs.is_empty() {
            format!(
                "{} ({})",
                res.action,
                format_attr_list(&res.changed_attrs, res.changed_extra)
            )
        } else {
            res.action
        };
        let mut item = Item::new(
            &format!("{} {}", res.glyph, res.address),
            &detail,
            res.first,
        );
        item.last = res.last;
        item.digest = format!("{:x}", self.hash.finalize_reset());
        if self.items.len() < LIMIT {
            self.items.push(item);
        }
    }

    fn observe_terraform(&mut self, raw: &str, n: usize) {
        let trimmed = raw.trim();
        if TfDiagState::starts_diag(trimmed) {
            self.flush_tf();
            self.tf_in_outputs = false;
        }
        if self
            .tf_stdout_diag
            .observe(raw, n, "stdout", &mut self.details.diagnostics)
        {
            return;
        }
        if self.tf_active.is_none() && !self.tf_in_outputs && is_tf_refresh_line(trimmed) {
            self.details.refreshed += 1;
            if self.details.refreshed_first == 0 {
                self.details.refreshed_first = n;
            }
            self.details.refreshed_last = n;
            return;
        }
        if let Some(rest) = trimmed.strip_prefix("# ")
            && let Some((glyph, address, action)) = terraform_action(rest)
        {
            self.flush_tf();
            self.tf_in_outputs = false;
            self.hash = Sha256::new();
            self.tf_active = Some(ActiveTfResource {
                glyph,
                address: address.to_owned(),
                action: action.to_owned(),
                first: n,
                last: n,
                depth: 0,
                block_stack: Vec::new(),
                changed_attrs: Vec::new(),
                changed_extra: 0,
                forces_attrs: Vec::new(),
                forces_extra: 0,
                is_update: glyph == "~",
                is_replace: glyph == "-/+",
            });
            return;
        }
        if trimmed.starts_with("Plan: ") || trimmed.starts_with("No changes.") {
            self.flush_tf();
            self.tf_in_outputs = false;
            if self.outcomes.len() < 128 {
                self.outcomes.push(short(trimmed, 220));
            }
            return;
        }
        if trimmed == "Changes to Outputs:" {
            self.flush_tf();
            self.tf_in_outputs = true;
            return;
        }
        if trimmed.starts_with("Note:")
            || trimmed.starts_with("Saved the plan to:")
            || trimmed.starts_with("────")
        {
            self.flush_tf();
            self.tf_in_outputs = false;
            return;
        }
        if self.tf_in_outputs {
            if trimmed.is_empty() {
                return;
            }
            if raw.starts_with([' ', '\t']) {
                if self.details.outputs.len() < LIMIT {
                    self.details
                        .outputs
                        .push(format!("{} [stdout:{n}]", short(trimmed, 240)));
                }
                return;
            }
            self.tf_in_outputs = false;
            if self.tf_active.is_none() && is_tf_refresh_line(trimmed) {
                self.details.refreshed += 1;
                if self.details.refreshed_first == 0 {
                    self.details.refreshed_first = n;
                }
                self.details.refreshed_last = n;
                return;
            }
        }
        if let Some(res) = &mut self.tf_active {
            if trimmed.is_empty() {
                return;
            }
            self.hash.update(trimmed.as_bytes());
            self.hash.update(b"\n");
            res.last = n;
            if res.depth == 0 {
                if res.is_replace && trimmed.starts_with("+/- ") {
                    res.glyph = "+/-";
                }
                scan_tf_delimiters(trimmed, &mut res.depth, &mut res.block_stack, None);
                return;
            }
            let (has_change, attr_name) = parse_tf_attr_line(trimmed);
            if res.is_update
                && res.depth == 1
                && has_change
                && let Some(key) = attr_name
            {
                push_unique_capped(&mut res.changed_attrs, &mut res.changed_extra, key, 5);
            }
            if trimmed.contains("# forces replacement") {
                let forced = format_forced_attr(&res.block_stack, attr_name);
                if let Some(key) = forced {
                    push_unique_capped(&mut res.forces_attrs, &mut res.forces_extra, &key, 8);
                }
            }
            scan_tf_delimiters(trimmed, &mut res.depth, &mut res.block_stack, attr_name);
        }
    }

    fn flush_pulumi_active(&mut self) {
        let Some(active) = self.pulumi_active.take() else {
            return;
        };
        let name = match active.res_name {
            Some(rn) => format!("{} {} {rn}", active.glyph, active.res_type),
            None => format!("{} {}", active.glyph, active.res_type),
        };
        let detail = if active.changed_fields.is_empty() {
            active.action
        } else {
            format!(
                "{} ({})",
                active.action,
                format_attr_list(&active.changed_fields, active.changed_extra)
            )
        };
        let mut item = Item::new(&name, &detail, active.first);
        item.last = active.last;
        item.digest = format!("{:x}", self.hash.finalize_reset());
        if self.items.len() < LIMIT {
            self.items.push(item);
        }
    }

    fn flush_pulumi_resources(&mut self) {
        if self.pulumi_resources.is_empty() {
            return;
        }
        let parts = std::mem::take(&mut self.pulumi_resources);
        let mut actions = Vec::new();
        let mut totals = Vec::new();
        for part in parts {
            if part.starts_with(['+', '~', '-']) {
                actions.push(part);
            } else {
                totals.push(part);
            }
        }
        let line = match (actions.is_empty(), totals.is_empty()) {
            (false, false) => format!("Resources: {}; {}", actions.join(", "), totals.join(", ")),
            (false, true) => format!("Resources: {}", actions.join(", ")),
            (true, false) => format!("Resources: {}", totals.join(", ")),
            (true, true) => return,
        };
        if self.outcomes.len() < 128 {
            self.outcomes.push(short(&line, 220));
        }
    }

    fn observe_pulumi(&mut self, raw: &str, n: usize) {
        let trimmed = raw.trim();
        if trimmed.starts_with("Previewing update ") {
            self.flush_pulumi_active();
            self.flush_pulumi_resources();
            self.pulumi_in_same_block = false;
            self.details.header = Some(short(trimmed.trim_end_matches(':'), 220));
            self.pulumi_section = PulumiSection::Header;
            return;
        }
        if trimmed == "Outputs:" || trimmed == "--outputs:--" {
            self.flush_pulumi_active();
            self.flush_pulumi_resources();
            self.pulumi_in_same_block = false;
            self.pulumi_section = PulumiSection::Outputs;
            return;
        }
        if trimmed == "Diagnostics:" {
            self.flush_pulumi_active();
            self.flush_pulumi_resources();
            self.pulumi_in_same_block = false;
            self.pulumi_diag_subject = None;
            self.pulumi_section = PulumiSection::Diagnostics;
            return;
        }
        if trimmed == "Resources:" {
            self.flush_pulumi_active();
            self.flush_pulumi_resources();
            self.pulumi_in_same_block = false;
            self.pulumi_section = PulumiSection::Resources;
            return;
        }
        if trimmed.starts_with("Permalink:") || trimmed.starts_with("View in Browser") {
            return;
        }
        if trimmed.starts_with("Duration:") {
            self.flush_pulumi_active();
            self.flush_pulumi_resources();
            self.pulumi_in_same_block = false;
            self.pulumi_section = PulumiSection::Header;
            return;
        }
        if trimmed.starts_with("Type") && trimmed.contains("Name") && trimmed.contains("Plan") {
            self.flush_pulumi_active();
            self.flush_pulumi_resources();
            self.pulumi_in_same_block = false;
            self.pulumi_section = PulumiSection::Tree;
            return;
        }

        match self.pulumi_section {
            PulumiSection::Resources => {
                if trimmed.is_empty() {
                    self.flush_pulumi_resources();
                    self.pulumi_section = PulumiSection::Header;
                } else {
                    self.pulumi_resources.push(trimmed.to_owned());
                }
            }
            PulumiSection::Outputs => {
                if trimmed.is_empty() {
                    self.pulumi_section = PulumiSection::Header;
                } else if self.details.outputs.len() < LIMIT {
                    self.details
                        .outputs
                        .push(format!("{} [stdout:{n}]", short(trimmed, 240)));
                }
            }
            PulumiSection::Diagnostics => {
                if trimmed.is_empty() {
                    self.pulumi_diag_subject = None;
                } else {
                    observe_pulumi_diag_line(
                        trimmed,
                        n,
                        "stdout",
                        &mut self.pulumi_diag_subject,
                        &mut self.details.diagnostics,
                    );
                }
            }
            PulumiSection::Tree => {
                if trimmed.is_empty() {
                    self.pulumi_section = PulumiSection::Header;
                    return;
                }
                match parse_pulumi_tree_row(raw) {
                    Some(PulumiTreeRow::Unchanged) => {
                        self.details.unchanged += 1;
                        if self.details.unchanged_first == 0 {
                            self.details.unchanged_first = n;
                        }
                        self.details.unchanged_last = n;
                    }
                    Some(PulumiTreeRow::Changed {
                        glyph,
                        res_type,
                        res_name,
                        action,
                        info,
                    }) => {
                        let detail = if info.is_empty() {
                            action.to_owned()
                        } else {
                            format!("{action} {info}")
                        };
                        let mut item =
                            Item::new(&format!("{glyph} {res_type} {res_name}"), &detail, n);
                        item.last = n;
                        let mut h = Sha256::new();
                        h.update(glyph.as_bytes());
                        h.update(b"\0");
                        h.update(res_type.as_bytes());
                        h.update(b"\0");
                        h.update(res_name.as_bytes());
                        h.update(b"\0");
                        h.update(detail.as_bytes());
                        item.digest = format!("{:x}", h.finalize());
                        if self.items.len() < LIMIT {
                            self.items.push(item);
                        }
                    }
                    None => {}
                }
            }
            PulumiSection::Header | PulumiSection::Diff => {
                if let Some(header) = parse_pulumi_diff_header(raw) {
                    self.flush_pulumi_active();
                    self.pulumi_section = PulumiSection::Diff;
                    match header {
                        PulumiDiffHeader::Same => {
                            self.pulumi_in_same_block = true;
                            self.details.unchanged += 1;
                            if self.details.unchanged_first == 0 {
                                self.details.unchanged_first = n;
                            }
                            self.details.unchanged_last = n;
                        }
                        PulumiDiffHeader::Changed {
                            glyph,
                            res_type,
                            action,
                        } => {
                            self.pulumi_in_same_block = false;
                            self.hash = Sha256::new();
                            let track_fields = matches!(glyph, "~" | "+-" | "++" | "--")
                                || matches!(action, "update" | "replace");
                            self.pulumi_active = Some(ActivePulumiDiff {
                                glyph,
                                res_type: res_type.to_owned(),
                                res_name: None,
                                action: action.to_owned(),
                                first: n,
                                last: n,
                                depth: 0,
                                changed_fields: Vec::new(),
                                changed_extra: 0,
                                track_fields,
                            });
                        }
                    }
                    return;
                }
                if self.pulumi_in_same_block {
                    if trimmed.is_empty() {
                        self.pulumi_in_same_block = false;
                    } else {
                        self.details.unchanged_last = n;
                    }
                    return;
                }
                if let Some(active) = &mut self.pulumi_active {
                    if trimmed.is_empty() {
                        return;
                    }
                    self.hash.update(trimmed.as_bytes());
                    self.hash.update(b"\n");
                    active.last = n;
                    if let Some(urn) = trimmed
                        .strip_prefix("[urn=")
                        .and_then(|s| s.strip_suffix(']'))
                    {
                        if let Some(name) = urn.rsplit("::").next()
                            && !name.is_empty()
                        {
                            active.res_name = Some(name.to_owned());
                        }
                        return;
                    }
                    if trimmed.starts_with("[id=") && trimmed.ends_with(']') {
                        return;
                    }
                    if active.track_fields
                        && active.depth == 0
                        && let Some(field) = parse_pulumi_diff_field(trimmed)
                    {
                        push_unique_capped(
                            &mut active.changed_fields,
                            &mut active.changed_extra,
                            field,
                            5,
                        );
                    }
                    update_bracket_depth(trimmed, &mut active.depth);
                    return;
                }
                if starts_with_diag_level(trimmed) && self.details.diagnostics.len() < LIMIT {
                    self.details
                        .diagnostics
                        .push(format!("{} [stdout:{n}]", short(trimmed, 240)));
                }
            }
        }
    }

    fn finish(mut self) -> (Vec<Item>, Vec<String>, Option<PlanDetails>) {
        self.flush_tf();
        self.tf_stdout_diag
            .flush("stdout", &mut self.details.diagnostics);
        self.tf_stderr_diag
            .flush("stderr", &mut self.details.diagnostics);
        self.flush_pulumi_active();
        self.flush_pulumi_resources();
        self.items.sort_by_key(plan_item_priority);
        let details = (!self.details.is_empty()).then_some(self.details);
        (self.items, self.outcomes, details)
    }
}

impl PlanDetails {
    fn is_empty(&self) -> bool {
        self.header.is_none()
            && self.refreshed == 0
            && self.unchanged == 0
            && self.outputs.is_empty()
            && self.diagnostics.is_empty()
    }

    fn render_extras(&self, report: &mut String) {
        if !self.outputs.is_empty() {
            report.push_str(if self.pulumi {
                "Outputs:\n"
            } else {
                "Changes to Outputs:\n"
            });
            for line in &self.outputs {
                report.push_str("  ");
                report.push_str(line);
                report.push('\n');
            }
        }
        if !self.diagnostics.is_empty() {
            if self.pulumi {
                report.push_str("Diagnostics:\n");
                for line in &self.diagnostics {
                    report.push_str("  ");
                    report.push_str(line);
                    report.push('\n');
                }
            } else {
                for line in &self.diagnostics {
                    report.push_str(line);
                    report.push('\n');
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Modern Xcode 15/16 `xcodebuild` build/test/archive parser (`rtk PR #4480`)
// ---------------------------------------------------------------------------

const MAX_XCODE_BLOCK_DETAILS: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ActiveXcodeKind {
    Located,
    LinkerBlock,
    ErrorBlock,
}

struct BlockDetail {
    text: String,
    primary: bool,
    group: usize,
}

struct ActiveXcodeDiag {
    kind: ActiveXcodeKind,
    stream: justless_core::text::Stream,
    item: Item,
    context_lines: usize,
    details: Vec<BlockDetail>,
    omitted_lines: usize,
    base_indent: Option<usize>,
    has_ref_headers: bool,
    current_group: usize,
}

impl ActiveXcodeDiag {
    fn new(kind: ActiveXcodeKind, stream: justless_core::text::Stream, item: Item) -> Self {
        Self {
            kind,
            stream,
            item,
            context_lines: 0,
            details: Vec::new(),
            omitted_lines: 0,
            base_indent: None,
            has_ref_headers: false,
            current_group: 0,
        }
    }

    fn push_linker_line(&mut self, line: &str, trimmed: &str) {
        let indent = leading_indent(line);
        let is_ref_header = trimmed.ends_with("referenced from:");
        if is_ref_header {
            self.has_ref_headers = true;
        }
        let base = *self.base_indent.get_or_insert(indent);
        let primary = if self.has_ref_headers {
            is_ref_header
        } else {
            indent <= base
        };
        if primary {
            self.current_group += 1;
        }
        let group = self.current_group;
        let entry = BlockDetail {
            text: short(trimmed, 180),
            primary,
            group,
        };
        if self.details.len() < MAX_XCODE_BLOCK_DETAILS {
            self.details.push(entry);
            return;
        }
        if primary {
            if let Some(evict_idx) = self.pick_secondary_to_evict(false) {
                self.details.remove(evict_idx);
                self.omitted_lines += 1;
                self.details.push(entry);
                return;
            }
        } else {
            let group_secondary_count = self
                .details
                .iter()
                .filter(|d| !d.primary && d.group == group)
                .count();
            if group_secondary_count == 0
                && let Some(evict_idx) = self.pick_secondary_to_evict(true)
            {
                self.details.remove(evict_idx);
                self.omitted_lines += 1;
                self.details.push(entry);
                return;
            }
        }
        self.omitted_lines += 1;
    }

    fn pick_secondary_to_evict(&self, only_redundant: bool) -> Option<usize> {
        let mut best: Option<(usize, usize)> = None;
        for (idx, detail) in self.details.iter().enumerate() {
            if detail.primary {
                continue;
            }
            let count = self
                .details
                .iter()
                .filter(|d| !d.primary && d.group == detail.group)
                .count();
            if only_redundant && count < 2 {
                continue;
            }
            if best.is_none_or(|(best_count, best_idx)| {
                count > best_count || (count == best_count && idx > best_idx)
            }) {
                best = Some((count, idx));
            }
        }
        best.map(|(_, idx)| idx)
    }

    fn push_error_line(&mut self, trimmed: &str) {
        if self.details.len() < MAX_XCODE_BLOCK_DETAILS {
            self.details.push(BlockDetail {
                text: short(trimmed, 180),
                primary: true,
                group: 0,
            });
        } else {
            self.omitted_lines += 1;
        }
    }
}

#[derive(Default)]
struct XcodebuildScan {
    items: Vec<Item>,
    outcomes: Vec<String>,
    details: XcodebuildDetails,
    active: Option<ActiveXcodeDiag>,
    in_failed_commands: Option<justless_core::text::Stream>,
    in_testing_failed: Option<justless_core::text::Stream>,
    overflowed: bool,
}

impl XcodebuildScan {
    fn flush_active(&mut self) {
        if let Some(mut diag) = self.active.take() {
            for detail in &diag.details {
                if !diag.item.detail.is_empty() {
                    diag.item.detail.push(' ');
                }
                diag.item.detail.push_str(&detail.text);
            }
            if diag.omitted_lines > 0 {
                if !diag.item.detail.is_empty() {
                    diag.item.detail.push(' ');
                }
                let _ = write!(diag.item.detail, "(+{} more line(s))", diag.omitted_lines);
            }
            if diag.item.digest.is_empty() {
                let mut hash = Sha256::new();
                hash.update(diag.item.name.as_bytes());
                hash.update(b"\0");
                hash.update(diag.item.detail.as_bytes());
                diag.item.digest = format!("{:x}", hash.finalize());
            }
            if self.items.len() >= LIMIT {
                self.overflowed = true;
                return;
            }
            self.items.push(diag.item);
        }
    }

    fn note_collapsed(&mut self, n: usize, stream: justless_core::text::Stream) {
        match stream {
            justless_core::text::Stream::Stdout => {
                if self.details.collapsed_stdout_first == 0 {
                    self.details.collapsed_stdout_first = n;
                }
                self.details.collapsed_stdout_last = n;
                self.details.collapsed_stdout += 1;
            }
            justless_core::text::Stream::Stderr => {
                if self.details.collapsed_stderr_first == 0 {
                    self.details.collapsed_stderr_first = n;
                }
                self.details.collapsed_stderr_last = n;
                self.details.collapsed_stderr += 1;
            }
        }
    }

    fn observe(&mut self, raw: &str, n: usize, stream: justless_core::text::Stream) {
        if self.overflowed {
            return;
        }
        let clean = strip_ansi_cow(raw);
        let line = clean.strip_suffix('\r').unwrap_or(&clean);
        let trimmed = line.trim();
        let indented = line.starts_with([' ', '\t']);

        if self.active.as_ref().is_some_and(|a| a.stream != stream) {
            self.flush_active();
        }
        if self.in_failed_commands.is_some_and(|s| s != stream) {
            self.in_failed_commands = None;
        }
        if self.in_testing_failed.is_some_and(|s| s != stream) {
            self.in_testing_failed = None;
        }

        if trimmed.is_empty() {
            if !self
                .active
                .as_ref()
                .is_some_and(|a| a.kind == ActiveXcodeKind::ErrorBlock)
            {
                self.flush_active();
            }
            if self.in_failed_commands == Some(stream) && !self.details.failed_commands.is_empty() {
                self.in_failed_commands = None;
            }
            return;
        }

        // 1. `** BUILD SUCCEEDED **`, `** BUILD FAILED **`, `** TEST FAILED **`, etc.
        if let Some(succeeded) = parse_xcodebuild_banner(trimmed) {
            self.flush_active();
            self.in_failed_commands = None;
            self.in_testing_failed = None;
            if succeeded {
                self.details.succeeded = true;
            } else {
                self.details.failed = true;
            }
            if self.outcomes.len() < 128 {
                self.outcomes
                    .push(format!("{trimmed} [{}:{n}-{n}]", stream.name()));
            }
            return;
        }

        // 2. `The following build commands failed:` block.
        if trimmed == "The following build commands failed:" {
            self.flush_active();
            self.in_testing_failed = None;
            self.in_failed_commands = Some(stream);
            if self.details.failed_commands_first == 0 {
                self.details.failed_commands_stream = stream.name().to_owned();
                self.details.failed_commands_first = n;
            }
            if self.details.failed_commands_stream == stream.name() {
                self.details.failed_commands_last = n;
            }
            return;
        }
        if self.in_failed_commands == Some(stream) {
            let is_count = is_xcodebuild_failure_count(trimmed);
            if indented || is_count {
                if self.details.failed_commands_stream == stream.name() {
                    self.details.failed_commands_last = n;
                }
                if self.details.failed_commands.len() < 64 {
                    self.details.failed_commands.push(short(trimmed, 260));
                }
                if is_count {
                    self.in_failed_commands = None;
                }
                return;
            }
            self.in_failed_commands = None;
        }

        // 2b. `Testing failed:` block (XCTest failures and test runner crashes).
        if trimmed == "Testing failed:" {
            self.flush_active();
            self.in_failed_commands = None;
            self.in_testing_failed = Some(stream);
            if self.details.testing_failed_first == 0 {
                self.details.testing_failed_stream = stream.name().to_owned();
                self.details.testing_failed_first = n;
            }
            if self.details.testing_failed_stream == stream.name() {
                self.details.testing_failed_last = n;
            }
            return;
        }
        if self.in_testing_failed == Some(stream) {
            if indented {
                if self.details.testing_failed_stream == stream.name() {
                    self.details.testing_failed_last = n;
                }
                if self.details.testing_failed.len() < 64 {
                    self.details.testing_failed.push(short(trimmed, 260));
                }
                return;
            }
            self.in_testing_failed = None;
        }

        // 3. New compiler, linker, tool, or test error line.
        if let Some((kind, name, detail)) = parse_xcodebuild_error(line, trimmed, indented) {
            self.flush_active();
            let item = Item::new_in_stream(name, detail, n, stream);
            match kind {
                Some(active_kind) => {
                    self.active = Some(ActiveXcodeDiag::new(active_kind, stream, item));
                }
                None => {
                    let mut item = item;
                    let mut hash = Sha256::new();
                    hash.update(item.name.as_bytes());
                    hash.update(b"\0");
                    hash.update(item.detail.as_bytes());
                    item.digest = format!("{:x}", hash.finalize());
                    if self.items.len() >= LIMIT {
                        self.overflowed = true;
                    } else {
                        self.items.push(item);
                    }
                }
            }
            return;
        }

        // 4. Continuation lines for an active multi-line diagnostic (linker symbols, xcodebuild error block, or source/caret).
        if let Some(active) = self.active.as_mut() {
            match active.kind {
                ActiveXcodeKind::LinkerBlock => {
                    if indented {
                        active.item.last = n;
                        active.push_linker_line(line, trimmed);
                        return;
                    }
                }
                ActiveXcodeKind::ErrorBlock => {
                    if indented {
                        active.item.last = n;
                        active.push_error_line(trimmed);
                        return;
                    }
                }
                ActiveXcodeKind::Located => {
                    if !is_xcodebuild_noise_step(line) && !is_xcodebuild_warning(line, trimmed) {
                        if is_xcodebuild_located_note(line) {
                            active.item.last = n;
                            active.context_lines = 4;
                            return;
                        }
                        if active.context_lines < 3
                            && (indented
                                || active.context_lines == 0
                                || is_xcodebuild_caret_line(trimmed)
                                || line.contains(" | "))
                        {
                            active.item.last = n;
                            active.context_lines += 1;
                            return;
                        }
                    }
                }
            }
            self.flush_active();
        }

        // 5. Collapse verbose build step lines, commands, notes, and passing test output.
        if is_xcodebuild_warning(line, trimmed) {
            self.details.warnings += 1;
        }
        self.note_collapsed(n, stream);
    }

    fn finish(mut self) -> Option<(Vec<Item>, Vec<String>, XcodebuildDetails)> {
        self.flush_active();
        if self.overflowed {
            return None;
        }
        if self.items.is_empty()
            && self.outcomes.is_empty()
            && self.details.failed_commands.is_empty()
            && self.details.testing_failed.is_empty()
        {
            return None;
        }
        Some((self.items, self.outcomes, self.details))
    }
}

fn leading_indent(line: &str) -> usize {
    line.bytes()
        .take_while(|&b| b == b' ' || b == b'\t')
        .map(|b| if b == b'\t' { 4 } else { 1 })
        .sum()
}

fn parse_xcodebuild_banner(trimmed: &str) -> Option<bool> {
    let inner = trimmed.strip_prefix("** ")?.strip_suffix(" **")?;
    let (action, succeeded) = match inner.strip_suffix(" SUCCEEDED") {
        Some(action) => (action, true),
        None => (inner.strip_suffix(" FAILED")?, false),
    };
    (!action.is_empty()
        && action
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b == b' ' || b == b'-'))
    .then_some(succeeded)
}

fn is_xcodebuild_failure_count(trimmed: &str) -> bool {
    let Some(inner) = trimmed.strip_prefix('(').and_then(|s| s.strip_suffix(')')) else {
        return false;
    };
    let Some(count) = inner
        .strip_suffix(" failures")
        .or_else(|| inner.strip_suffix(" failure"))
    else {
        return false;
    };
    !count.is_empty() && count.bytes().all(|b| b.is_ascii_digit())
}

fn is_xcodebuild_path_location(lhs: &str) -> bool {
    if lhs.is_empty() || lhs.starts_with(char::is_whitespace) {
        return false;
    }
    // Check `<path>:<line>:<col>` or `<path>:<line>`.
    let mut parts = lhs.rsplitn(3, ':');
    let last = parts.next().unwrap_or("");
    if !last.is_empty()
        && last.bytes().all(|b| b.is_ascii_digit())
        && let Some(second) = parts.next()
    {
        return if !second.is_empty() && second.bytes().all(|b| b.is_ascii_digit()) {
            parts.next().is_some_and(is_xcodebuild_source_path)
        } else {
            is_xcodebuild_source_path(second)
        };
    }
    // Unnumbered file/project error such as `MyApp.xcodeproj: error: ...`.
    let path = lhs;
    const EXTS: &[&str] = &[
        ".xcodeproj",
        ".xcworkspace",
        ".plist",
        ".xcassets",
        ".swift",
        ".m",
        ".mm",
        ".c",
        ".cc",
        ".cpp",
        ".h",
        ".hpp",
        ".metal",
        ".storyboard",
        ".xib",
        ".entitlements",
        ".xcconfig",
        ".modulemap",
        ".sh",
        ".xcstrings",
        ".xcdatamodeld",
        ".xcdatamodel",
        ".strings",
        ".stringsdict",
        ".mlmodel",
        ".app",
        ".framework",
        ".xcframework",
        ".dylib",
        ".appex",
    ];
    EXTS.iter().any(|ext| path.ends_with(ext))
}

fn is_xcodebuild_source_path(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with(char::is_whitespace)
        && (path.contains('.')
            || path.contains('/')
            || path == "<unknown>"
            || path == "<module-includes>")
}

fn parse_xcodebuild_codesign_error(line: &str) -> Option<(&str, &str)> {
    const MARKERS: &[&str] = &[
        ": errSec",
        ": code object is not signed",
        ": resource fork, Finder information, or similar detritus not allowed",
        ": CSSMERR_",
        ": A timestamp was expected",
        ": invalid signature",
        ": unsealed contents present",
    ];
    for &marker in MARKERS {
        if let Some(pos) = line.find(marker) {
            let lhs = &line[..pos];
            if !lhs.is_empty() && !lhs.starts_with(char::is_whitespace) {
                return Some((&line[..pos + 1], &line[pos + 2..]));
            }
        }
    }
    None
}

fn parse_xcodebuild_error<'a>(
    line: &'a str,
    trimmed: &'a str,
    indented: bool,
) -> Option<(Option<ActiveXcodeKind>, &'a str, &'a str)> {
    // Test failures during `xcodebuild test` (may be indented or flush-left).
    if trimmed.starts_with("Test Case '") && trimmed.contains("' failed ") {
        return Some((None, trimmed, ""));
    }
    if trimmed.starts_with('✘')
        && (trimmed.contains(" failed after ") || trimmed.contains(" recorded an issue at "))
    {
        return Some((None, trimmed, ""));
    }
    if indented {
        return None;
    }

    // Multi-line linker blocks (classic ld64 and Xcode 15/16 ld_prime).
    let is_ld_symbol_rest = |rest: &str| {
        let rest = rest.trim();
        for prefix in ["undefined symbols", "duplicate symbols"] {
            if starts_with_ignore_ascii_case(rest, prefix) {
                let tail = &rest[prefix.len()..];
                if tail.is_empty()
                    || tail == ":"
                    || starts_with_ignore_ascii_case(tail, " for architecture ")
                {
                    return true;
                }
            }
        }
        false
    };
    if line.starts_with("Undefined symbols for architecture ")
        || line.starts_with("Duplicate symbols for architecture ")
        || (line.starts_with("duplicate symbol '") && line.ends_with(" in:"))
    {
        return Some((Some(ActiveXcodeKind::LinkerBlock), trimmed, ""));
    }

    // Located Swift / Clang / ObjC / Metal / project compiler errors and fatal errors
    // (including Swift runtime `Fatal error:`).
    if line.contains(": ") {
        for marker in [": fatal error: ", ": error: "] {
            if let Some(pos) = find_ignore_ascii_case(line, marker) {
                let lhs = &line[..pos];
                if is_xcodebuild_path_location(lhs) {
                    return Some((Some(ActiveXcodeKind::Located), lhs, &line[pos + 2..]));
                }
            }
        }
    }

    // Bundle/path-prefixed `codesign` diagnostics (macOS `codesign` prefixes with the
    // bundle or binary path rather than `codesign:`).
    if !is_xcodebuild_warning(line, trimmed)
        && !trimmed.starts_with("note: ")
        && !is_xcodebuild_located_note(line)
        && let Some((target, rest)) = parse_xcodebuild_codesign_error(line)
    {
        return Some((None, target, rest));
    }

    // Tool-prefixed diagnostics (`clang:`, `ld:`, `swift:`, `swiftc:`, `xcodebuild:`, etc.).
    if let Some((tool, rest)) = line.split_once(": ") {
        let tool_base = tool.rsplit('/').next().unwrap_or(tool);
        if tool_base == "ld" {
            if rest.starts_with("warning:") {
                return None;
            }
            if is_ld_symbol_rest(rest) {
                return Some((Some(ActiveXcodeKind::LinkerBlock), "ld:", rest.trim()));
            }
            if starts_with_ignore_ascii_case(rest, "error:")
                || rest.starts_with("symbol(s) not found")
                || rest.contains("not found")
                || rest.starts_with("duplicate symbol")
                || rest.contains("duplicate symbols")
                || rest.starts_with("building for ")
                || starts_with_ignore_ascii_case(rest, "undefined ")
                || rest.starts_with("cannot ")
                || rest.starts_with("failed ")
                || rest.starts_with("entry point")
                || rest.starts_with("framework ")
                || rest.starts_with("library ")
            {
                return Some((None, "ld:", rest));
            }
        } else if matches!(
            tool_base,
            "clang"
                | "clang++"
                | "swift"
                | "swiftc"
                | "swift-frontend"
                | "xcodebuild"
                | "ibtool"
                | "actool"
                | "metal"
                | "metallib"
                | "codesign"
                | "libtool"
                | "lipo"
                | "dsymutil"
                | "xcrun"
                | "plutil"
                | "CompileAssetCatalog"
        ) {
            if rest.starts_with("warning:") || rest.starts_with("note:") {
                return None;
            }
            if starts_with_ignore_ascii_case(rest, "error:")
                || starts_with_ignore_ascii_case(rest, "fatal error:")
                || (tool_base == "codesign"
                    && (rest.contains("errSec")
                        || rest.contains("not signed")
                        || rest.contains("failed")))
            {
                let kind = (tool_base == "xcodebuild" && rest.trim_end().ends_with(':'))
                    .then_some(ActiveXcodeKind::ErrorBlock);
                return Some((kind, &line[..tool.len() + 1], rest));
            }
        }
    }

    // Top-level unlocated compiler/driver fatal or error lines.
    if starts_with_ignore_ascii_case(line, "fatal error: ") {
        return Some((None, &line[..12], line[13..].trim_start()));
    }
    if starts_with_ignore_ascii_case(line, "error: ") {
        return Some((None, &line[..6], line[7..].trim_start()));
    }
    if line.starts_with("Command ") && line.ends_with(" failed with a nonzero exit code") {
        return Some((None, line, ""));
    }
    None
}

fn is_xcodebuild_located_note(line: &str) -> bool {
    line.find(": note: ")
        .is_some_and(|pos| is_xcodebuild_path_location(&line[..pos]))
}

fn is_xcodebuild_caret_line(trimmed: &str) -> bool {
    !trimmed.is_empty()
        && trimmed.contains(['^', '~'])
        && trimmed
            .chars()
            .all(|c| matches!(c, '^' | '~' | ' ' | '\t' | '|' | '-' | '`' | '\''))
}

fn is_xcodebuild_warning(line: &str, trimmed: &str) -> bool {
    trimmed.starts_with("warning: ")
        || trimmed.starts_with("ld: warning:")
        || trimmed.starts_with("clang: warning:")
        || trimmed.starts_with("--- xcodebuild: WARNING:")
        || line
            .find(": warning: ")
            .is_some_and(|pos| is_xcodebuild_path_location(&line[..pos]))
}

fn is_xcodebuild_noise_step(line: &str) -> bool {
    if line.starts_with("note: ")
        || line.starts_with("=== ")
        || line.starts_with("--- ")
        || line.starts_with("Build ")
        || line.starts_with("Command line invocation:")
        || line.starts_with("User defaults from command line:")
        || line.starts_with("Test Suite '")
        || line.starts_with("Test Case '")
    {
        return true;
    }
    let head = line.split_whitespace().next().unwrap_or("");
    matches!(
        head,
        "CompileSwift"
            | "CompileSwiftSources"
            | "SwiftCompile"
            | "SwiftDriver"
            | "SwiftDriverJobDiscovery"
            | "SwiftEmitModule"
            | "SwiftMergeGeneratedHeaders"
            | "CompileC"
            | "CompileAssetCatalog"
            | "CompileAssetCatalogVariant"
            | "CompileStoryboard"
            | "CompileXIB"
            | "CompileMetalFile"
            | "LinkStoryboards"
            | "MetalLink"
            | "Ld"
            | "Libtool"
            | "CopySwiftLibs"
            | "CopyPlistFile"
            | "CopyStringsFile"
            | "CpResource"
            | "CpHeader"
            | "PBXCp"
            | "Ditto"
            | "ProcessInfoPlistFile"
            | "ProcessPCH"
            | "ProcessPCH++"
            | "ProcessProductPackaging"
            | "ProcessProductPackagingDER"
            | "Preprocess"
            | "PhaseScriptExecution"
            | "CodeSign"
            | "RegisterExecutionPolicyException"
            | "Validate"
            | "ValidateEmbeddedBinary"
            | "Touch"
            | "MkDir"
            | "SymLink"
            | "WriteAuxiliaryFile"
            | "CreateUniversalBinary"
            | "GenerateDSYMFile"
            | "Strip"
            | "SetOwnerAndGroup"
            | "SetMode"
            | "ExtractAppIntentsMetadata"
            | "AppIntentsSSUTraining"
            | "RegisterWithLaunchServices"
            | "Analyze"
            | "AnalyzeShallow"
            | "CreateBuildDirectory"
            | "Clean.Remove"
            | "ComputeTargetDependencyGraph"
            | "GatherProvisioningInputs"
            | "CreateBuildDescription"
            | "ExecuteExternalTool"
            | "ClangStatCache"
    )
}

impl XcodebuildDetails {
    fn write_collapsed(&self, out: &mut String, capitalized: bool) {
        let mut parts: Vec<String> = Vec::new();
        if self.collapsed_stdout > 0 {
            parts.push(format!(
                "{} build line(s) [stdout:{}-{}]",
                self.collapsed_stdout, self.collapsed_stdout_first, self.collapsed_stdout_last
            ));
        }
        if self.collapsed_stderr > 0 {
            parts.push(format!(
                "{} stderr line(s) [stderr:{}-{}]",
                self.collapsed_stderr, self.collapsed_stderr_first, self.collapsed_stderr_last
            ));
        }
        if parts.is_empty() && self.warnings == 0 {
            return;
        }
        if !parts.is_empty() {
            out.push_str(if capitalized {
                "Collapsed "
            } else {
                "collapsed "
            });
            for (i, part) in parts.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push_str(part);
            }
        }
        if self.warnings > 0 {
            if !parts.is_empty() {
                let _ = write!(out, " ({} warning(s))", self.warnings);
            } else {
                let _ = write!(out, "{} warning(s)", self.warnings);
            }
        }
    }

    fn write_failed_commands(&self, out: &mut String) {
        if self.failed_commands.is_empty() {
            return;
        }
        let stream = if self.failed_commands_stream.is_empty() {
            "stdout"
        } else {
            self.failed_commands_stream.as_str()
        };
        let _ = writeln!(
            out,
            "The following build commands failed: [{stream}:{}-{}]",
            self.failed_commands_first, self.failed_commands_last
        );
        for cmd in &self.failed_commands {
            out.push_str("  ");
            out.push_str(cmd);
            out.push('\n');
        }
    }

    fn write_testing_failed(&self, out: &mut String) {
        if self.testing_failed.is_empty() {
            return;
        }
        let stream = if self.testing_failed_stream.is_empty() {
            "stdout"
        } else {
            self.testing_failed_stream.as_str()
        };
        let _ = writeln!(
            out,
            "Testing failed: [{stream}:{}-{}]",
            self.testing_failed_first, self.testing_failed_last
        );
        for line in &self.testing_failed {
            out.push_str("  ");
            out.push_str(line);
            out.push('\n');
        }
    }
}

fn is_tf_refresh_line(trimmed: &str) -> bool {
    trimmed.contains(": Refreshing state...")
        || trimmed.contains(": Reading...")
        || trimmed.contains(": Still reading...")
        || trimmed.contains(": Read complete after ")
}

fn push_unique_capped(list: &mut Vec<String>, extra: &mut usize, key: &str, max: usize) {
    if list.iter().any(|existing| existing == key) {
        return;
    }
    if list.len() < max {
        list.push(key.to_owned());
    } else {
        *extra += 1;
    }
}

fn format_attr_list(list: &[String], extra: usize) -> String {
    if extra == 0 {
        list.join(", ")
    } else {
        format!("{}, +{extra} more", list.join(", "))
    }
}

fn is_hcl_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
}

fn parse_tf_attr_line(trimmed: &str) -> (bool, Option<&str>) {
    let (has_change, rest) = if let Some(r) = trimmed
        .strip_prefix("-/+ ")
        .or_else(|| trimmed.strip_prefix("+/- "))
        .or_else(|| trimmed.strip_prefix("<= "))
        .or_else(|| trimmed.strip_prefix("~ "))
        .or_else(|| trimmed.strip_prefix("+ "))
        .or_else(|| trimmed.strip_prefix("- "))
    {
        (true, r.trim_start())
    } else {
        (false, trimmed)
    };
    if rest.starts_with('#') {
        return (has_change, None);
    }
    if let Some((left, _)) = rest.split_once('=') {
        let key = left.trim();
        let unquoted = key
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .unwrap_or(key);
        if !unquoted.is_empty()
            && !unquoted.contains(' ')
            && !matches!(unquoted, "resource" | "data" | "output" | "module")
        {
            return (has_change, Some(unquoted));
        }
    }
    let before_comment = rest.split(" # ").next().unwrap_or(rest).trim_end();
    if let Some(before_brace) = before_comment.strip_suffix('{') {
        let key = before_brace.trim();
        if is_hcl_ident(key) && !matches!(key, "resource" | "data" | "output" | "module") {
            return (has_change, Some(key));
        }
    }
    (has_change, None)
}

fn format_forced_attr(stack: &[(usize, String)], attr: Option<&str>) -> Option<String> {
    if stack.is_empty() {
        return attr.map(str::to_owned);
    }
    let prefix: Vec<&str> = stack.iter().map(|(_, name)| name.as_str()).collect();
    match attr {
        Some(key) if stack.last().map(|(_, n)| n.as_str()) != Some(key) => {
            Some(format!("{}.{key}", prefix.join(".")))
        }
        _ => Some(prefix.join(".")),
    }
}

fn scan_tf_delimiters(
    trimmed: &str,
    depth: &mut usize,
    stack: &mut Vec<(usize, String)>,
    attr_name: Option<&str>,
) {
    let mut in_quote = false;
    let mut escaped = false;
    let mut pushed_for_line = false;
    for ch in trimmed.chars() {
        if in_quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_quote = false;
            }
            continue;
        }
        match ch {
            '"' => in_quote = true,
            '#' => break,
            '{' | '[' | '(' => {
                if !pushed_for_line
                    && *depth >= 1
                    && let Some(name) = attr_name
                {
                    stack.push((*depth, name.to_owned()));
                    pushed_for_line = true;
                }
                *depth += 1;
            }
            '}' | ']' | ')' => {
                *depth = depth.saturating_sub(1);
                while stack.last().is_some_and(|(d, _)| *d >= *depth) {
                    stack.pop();
                }
            }
            _ => {}
        }
    }
}

fn update_bracket_depth(trimmed: &str, depth: &mut usize) {
    let mut in_quote = false;
    let mut escaped = false;
    for ch in trimmed.chars() {
        if in_quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_quote = false;
            }
            continue;
        }
        match ch {
            '"' => in_quote = true,
            '{' | '[' => *depth += 1,
            '}' | ']' => *depth = depth.saturating_sub(1),
            _ => {}
        }
    }
}

fn starts_with_diag_level(trimmed: &str) -> bool {
    starts_with_ignore_ascii_case(trimmed, "error:")
        || starts_with_ignore_ascii_case(trimmed, "warning:")
}

fn observe_pulumi_diag_line(
    trimmed: &str,
    n: usize,
    stream: &str,
    subject: &mut Option<(String, usize)>,
    diagnostics: &mut Vec<String>,
) {
    if trimmed.ends_with(':') && !starts_with_diag_level(trimmed) && trimmed != "Diagnostics:" {
        *subject = Some((short(trimmed.trim_end_matches(':'), 120), n));
        return;
    }
    if diagnostics.len() >= LIMIT {
        return;
    }
    if starts_with_diag_level(trimmed) {
        let line = if let Some((subj, first)) = subject.as_ref() {
            format!("{subj}: {} [{stream}:{first}-{n}]", short(trimmed, 240))
        } else {
            format!("{} [{stream}:{n}]", short(trimmed, 240))
        };
        diagnostics.push(line);
    } else {
        diagnostics.push(format!("  {} [{stream}:{n}]", short(trimmed, 240)));
    }
}

fn is_pulumi_action(word: &str) -> bool {
    matches!(
        word,
        "create"
            | "update"
            | "delete"
            | "replace"
            | "create-replacement"
            | "delete-original"
            | "delete-replaced"
            | "read"
            | "import"
            | "refresh"
            | "discard"
            | "same"
    )
}

fn pulumi_glyph_for_action(action: &str) -> &'static str {
    match action {
        "create" | "import" => "+",
        "update" | "refresh" => "~",
        "delete" | "discard" => "-",
        "replace" => "+-",
        "create-replacement" => "++",
        "delete-original" | "delete-replaced" => "--",
        "read" => "<=",
        _ => "~",
    }
}

enum PulumiTreeRow<'a> {
    Unchanged,
    Changed {
        glyph: &'static str,
        res_type: &'a str,
        res_name: &'a str,
        action: &'a str,
        info: &'a str,
    },
}

fn parse_pulumi_tree_row(raw: &str) -> Option<PulumiTreeRow<'_>> {
    let leading_spaces = raw.bytes().take_while(|&b| b == b' ').count();
    let trimmed = raw.trim_start();
    let (glyph, after_glyph) = if leading_spaces <= 2 {
        let mut found = None;
        for g in ["+-", "++", "--", "+", "~", "-"] {
            if let Some(rest) = trimmed.strip_prefix(g)
                && rest.starts_with([' ', '\t', '├', '└', '│'])
            {
                found = Some((g, rest));
                break;
            }
        }
        match found {
            Some((g, r)) => (Some(g), r),
            None => (None, trimmed),
        }
    } else {
        (None, trimmed)
    };
    let rest = after_glyph.trim_start_matches([' ', '\t', '├', '└', '─', '│', '|', '`']);
    // Also strip ASCII tree connectors like `|-` or `+-` when indented past column 2.
    let rest = if glyph.is_none() {
        rest.strip_prefix("|-")
            .or_else(|| rest.strip_prefix("+-"))
            .or_else(|| rest.strip_prefix("`-"))
            .map(str::trim_start)
            .unwrap_or(rest)
    } else {
        rest
    };
    let mut parts = rest.split_whitespace();
    let res_type = parts.next()?;
    if !res_type.contains(':') {
        return None;
    }
    let res_name = parts.next()?;
    let after_name = rest
        .strip_prefix(res_type)?
        .trim_start()
        .strip_prefix(res_name)?
        .trim();
    let (plan_action, info) = if after_name.is_empty() {
        (None, "")
    } else {
        let first = after_name.split_whitespace().next().unwrap_or("");
        if is_pulumi_action(first) {
            (
                Some(first),
                after_name.strip_prefix(first).unwrap_or("").trim(),
            )
        } else {
            (None, after_name)
        }
    };
    if glyph.is_none() && matches!(plan_action, None | Some("same")) {
        return Some(PulumiTreeRow::Unchanged);
    }
    let action = plan_action.unwrap_or(match glyph {
        Some("+") => "create",
        Some("~") => "update",
        Some("-") => "delete",
        Some("+-") => "replace",
        Some("++") => "create-replacement",
        Some("--") => "delete-original",
        _ => "change",
    });
    let glyph = glyph.unwrap_or_else(|| pulumi_glyph_for_action(action));
    Some(PulumiTreeRow::Changed {
        glyph,
        res_type,
        res_name,
        action,
        info,
    })
}

enum PulumiDiffHeader<'a> {
    Same,
    Changed {
        glyph: &'static str,
        res_type: &'a str,
        action: &'a str,
    },
}

fn parse_pulumi_diff_header(raw: &str) -> Option<PulumiDiffHeader<'_>> {
    let trimmed = raw.trim();
    let (left, action_paren) = trimmed.rsplit_once(": (")?;
    let action = action_paren.strip_suffix(')')?;
    if !is_pulumi_action(action) {
        return None;
    }
    let mut glyph = None;
    let mut rest = left;
    for g in ["+-", "++", "--", "+", "~", "-"] {
        if let Some(after) = left.strip_prefix(g) {
            glyph = Some(g);
            rest = after.trim_start();
            break;
        }
    }
    if rest.is_empty() || !rest.contains(':') || rest.contains(' ') {
        return None;
    }
    if action == "same" && glyph.is_none() {
        return Some(PulumiDiffHeader::Same);
    }
    let glyph = glyph.unwrap_or_else(|| pulumi_glyph_for_action(action));
    Some(PulumiDiffHeader::Changed {
        glyph,
        res_type: rest,
        action,
    })
}

fn parse_pulumi_diff_field(trimmed: &str) -> Option<&str> {
    let rest = trimmed
        .strip_prefix("+-")
        .or_else(|| trimmed.strip_prefix("~ "))
        .or_else(|| trimmed.strip_prefix("+ "))
        .or_else(|| trimmed.strip_prefix("- "))?
        .trim_start();
    let (key, _) = rest.split_once(':')?;
    let key = key.trim().trim_matches('"');
    (!key.is_empty() && !key.contains(' ')).then_some(key)
}

use justless_core::view_util::{is_indent_significant_path, is_ws_only_block};

/// Verbose pytest failure line (`tests/test_a.py::test_x FAILED [ 50%]`) when
/// `--no-summary` / `-rN` omits the short test summary block.
fn pytest_verbose_failure(line: &str) -> Option<&str> {
    let rest = line.strip_suffix(" FAILED").or_else(|| {
        let (before, pct) = line.rsplit_once(" [")?;
        pct.ends_with("%]")
            .then(|| before.strip_suffix(" FAILED"))?
    })?;
    let nodeid = rest.trim();
    (nodeid.contains("::") && !nodeid.contains(' ')).then_some(nodeid)
}

/// The detail of a commit header whose message is empty.
const NO_MESSAGE: &str = "(no message)";

/// The old and new line counts a `@@ -a,b +c,d @@` hunk header announces. An
/// omitted count is 1.
fn hunk_counts(line: &str) -> Option<(usize, usize)> {
    let ranges = line.strip_prefix("@@ -")?.split_once(" @@")?.0;
    let (old, new) = ranges.split_once(" +")?;
    let count = |range: &str| match range.split_once(',') {
        Some((_, count)) => count.parse().ok(),
        None => range.parse::<usize>().ok().map(|_| 1),
    };
    Some((count(old)?, count(new)?))
}

/// Parent count announced by a combined diff hunk header (`@@@ ... @@@` -> 2,
/// `@@@@ ... @@@@` -> 3, etc.).
fn combined_hunk_parents(line: &str) -> Option<usize> {
    let at = line.bytes().take_while(|&b| b == b'@').count();
    if at < 3 {
        return None;
    }
    let rest = line.get(at..)?;
    if !rest.starts_with(" -") {
        return None;
    }
    let closing = format!(" {}", "@".repeat(at));
    rest.contains(&closing).then_some(at - 1)
}

/// Whether `line` is a standard (`@@ ... @@`) or combined (`@@@ ... @@@`) hunk header.
fn is_hunk_header(line: &str) -> bool {
    line.starts_with("@@ ") || combined_hunk_parents(line).is_some()
}

/// The path named by a `diff --git a/... b/...`, `diff --cc ...` or
/// `diff --combined ...` header line.
/// A quoted name is unquoted unless it holds a control byte, and a name holding
/// ` b/`, such as a `plan b/` folder, keeps it.
fn diff_header_path(line: &str) -> Option<Cow<'_, str>> {
    if let Some(names) = line.strip_prefix("diff --git ") {
        if let Some((_, new)) = justless_core::git_paths::diff_git_paths(line)
            && justless_core::git_paths::printable(&new)
        {
            return Some(Cow::Owned(new));
        }
        Some(Cow::Borrowed(
            names.rsplit_once(" b/").map_or(names, |(_, new)| new),
        ))
    } else if let Some(path) = line
        .strip_prefix("diff --cc ")
        .or_else(|| line.strip_prefix("diff --combined "))
    {
        let path = path.trim();
        (!path.is_empty()).then(|| {
            if path.starts_with('"') {
                Cow::Owned(justless_core::git_paths::shown_path(path))
            } else {
                Cow::Borrowed(path)
            }
        })
    } else {
        None
    }
}

/// A per-file line of Git's `--stat` block, such as ` src/lib.rs | 12 ++++----`
/// or ` assets/logo.png | Bin 0 -> 1234 bytes`.
fn is_stat_line(line: &str) -> bool {
    let line = line.strip_suffix('\r').unwrap_or(line);
    let Some(rest) = line.strip_prefix(' ') else {
        return false;
    };
    let Some((path, stats)) = rest.rsplit_once(" | ") else {
        return false;
    };
    if path.trim().is_empty() {
        return false;
    }
    let stats = stats.trim();
    if stats == "Unmerged" || (stats.starts_with("Bin ") && stats.ends_with(" bytes")) {
        return true;
    }
    let mut parts = stats.split_whitespace();
    let Some(count) = parts.next() else {
        return false;
    };
    if count.is_empty() || !count.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    match parts.next() {
        None => true,
        Some(graph) => parts.next().is_none() && graph.bytes().all(|b| matches!(b, b'+' | b'-')),
    }
}

/// The trailing summary line of Git's `--stat` block, such as
/// ` 2 files changed, 8 insertions(+), 3 deletions(-)`.
fn is_stat_summary(line: &str) -> bool {
    let line = line.strip_suffix('\r').unwrap_or(line);
    let Some(rest) = line.strip_prefix(' ') else {
        return false;
    };
    let trimmed = rest.trim();
    let Some((num, tail)) = trimmed.split_once(' ') else {
        return false;
    };
    !num.is_empty()
        && num.bytes().all(|b| b.is_ascii_digit())
        && (tail.starts_with("file changed") || tail.starts_with("files changed"))
}

/// Whether `path` lies inside a vendored dependency tree (`vendor/`, `third_party/`,
/// `vendored/`, `node_modules/`, `Pods/`).
fn is_vendored_path(path: &str) -> bool {
    let mut parts = path.split(['/', '\\']).peekable();
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            break;
        }
        if matches!(
            part,
            "vendor" | "third_party" | "vendored" | "node_modules" | "Pods"
        ) {
            return true;
        }
    }
    false
}

/// Whether `path` is an explicitly minified JS/CSS bundle whose diffs fold aggressively.
fn is_minified_path(path: &str) -> bool {
    let Some(name) = std::path::Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
    else {
        return false;
    };
    [
        ".min.js",
        ".min.mjs",
        ".min.cjs",
        ".min.css",
        ".bundle.js",
        ".bundle.css",
        ".chunk.js",
    ]
    .iter()
    .any(|s| name.ends_with(s))
}

/// Additional generated code / source-map path conventions beyond `lockdiff::is_generated_path`.
fn is_extra_generated_path(path: &str) -> bool {
    let Some(name) = std::path::Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
    else {
        return false;
    };
    name.contains("_generated.")
        || [
            ".mjs.map",
            ".cjs.map",
            ".g.ts",
            ".g.js",
            ".pb.swift",
            ".pb.dart",
            ".pb.kt",
            ".pb.java",
            "_pb.js",
            "_pb.d.ts",
        ]
        .iter()
        .any(|s| name.ends_with(s))
}

/// Whether `line` is a valid `GIT binary patch` body line (`literal N`, `delta N`,
/// or a git base85 payload line).
fn is_git_binary_patch_body(line: &str) -> bool {
    if let Some(rest) = line
        .strip_prefix("literal ")
        .or_else(|| line.strip_prefix("delta "))
    {
        return !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit());
    }
    !line.is_empty()
        && line
            .bytes()
            .all(|b| b.is_ascii_graphic() && !matches!(b, b'\\' | b'"' | b'\''))
}

/// Mode/rename summary lines emitted by `git --stat --summary`.
fn is_stat_mode_line(line: &str) -> bool {
    let line = line.strip_suffix('\r').unwrap_or(line);
    let Some(rest) = line.strip_prefix(' ') else {
        return false;
    };
    [
        "create mode ",
        "delete mode ",
        "mode change ",
        "rename ",
        "copy ",
        "rewrite ",
    ]
    .iter()
    .any(|prefix| rest.starts_with(prefix))
}

/// Whether a file-header line carries semantic metadata (mode/rename/copy/binary)
/// that must be preserved verbatim in the compact diff tier.
fn is_preserved_meta_header(line: &str, saw_mode_header: bool) -> bool {
    if [
        "old mode ",
        "new mode ",
        "deleted file mode ",
        "new file mode ",
        "mode ",
        "similarity index ",
        "dissimilarity index ",
        "rename from ",
        "rename to ",
        "copy from ",
        "copy to ",
        "Binary files ",
        "GIT binary patch",
    ]
    .iter()
    .any(|prefix| line.starts_with(prefix))
    {
        return true;
    }
    !saw_mode_header && (line == "--- /dev/null" || line == "+++ /dev/null")
}

/// Whether a hunk body line is an addition or deletion (handling both standard
/// 2-way hunks and `N`-parent combined merge hunks).
fn hunk_line_delta(line: &str, combined_parents: usize) -> (bool, bool) {
    if combined_parents >= 2 {
        let prefix = line.as_bytes().get(..combined_parents).unwrap_or(&[]);
        if prefix.contains(&b'+') {
            (true, false)
        } else if prefix.contains(&b'-') {
            (false, true)
        } else {
            (false, false)
        }
    } else {
        match line.as_bytes().first() {
            Some(b'+') => (true, false),
            Some(b'-') => (false, true),
            _ => (false, false),
        }
    }
}

/// Keep 100% of `+`/`-` change lines and trim surrounding context from 3 lines down
/// to 1 line immediately adjacent to any change.
fn trim_hunk_context(lines: &[String], combined_parents: usize) -> Vec<String> {
    if lines.is_empty() {
        return Vec::new();
    }
    let changed: Vec<bool> = lines
        .iter()
        .map(|line| {
            let (add, del) = hunk_line_delta(line, combined_parents);
            add || del
        })
        .collect();
    if !changed.iter().any(|&c| c) {
        return lines.to_vec();
    }
    let len = lines.len();
    let mut keep = vec![false; len];
    for i in 0..len {
        if changed[i]
            || (i > 0 && changed[i - 1])
            || (i + 1 < len && changed[i + 1])
            || (lines[i].starts_with('\\') && i > 0 && (changed[i - 1] || keep[i - 1]))
        {
            keep[i] = true;
        }
    }
    let mut out = Vec::with_capacity(len);
    let mut emitted_any = false;
    let mut skipped_since_last = false;
    for (i, line) in lines.iter().enumerate() {
        if keep[i] {
            if emitted_any && skipped_since_last {
                out.push(" ...".to_owned());
            }
            out.push(line.clone());
            emitted_any = true;
            skipped_since_last = false;
        } else if emitted_any {
            skipped_since_last = true;
        }
    }
    out
}

/// The commit id on a `commit SHA` or `commit SHA (decorations)` line.
fn commit_id(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("commit ")?;
    let (id, decorations) = rest.split_once(' ').unwrap_or((rest, ""));
    (id.len() >= 7
        && id.bytes().all(|b| b.is_ascii_hexdigit())
        && (decorations.is_empty() || decorations.starts_with('(')))
    .then_some(id)
}

impl Item {
    /// Whether this is a commit header from `git show` or `git log -p`.
    pub fn is_commit(&self) -> bool {
        self.name
            .strip_prefix("commit ")
            .is_some_and(|id| id.len() >= 7 && id.bytes().all(|b| b.is_ascii_hexdigit()))
    }

    pub fn new(name: &str, detail: &str, n: usize) -> Self {
        Self::new_in_stream(name, detail, n, justless_core::text::Stream::Stdout)
    }

    pub fn new_in_stream(
        name: &str,
        detail: &str,
        n: usize,
        stream: justless_core::text::Stream,
    ) -> Self {
        Self {
            name: short(name, 320),
            detail: short(detail, 360),
            digest: String::new(),
            first: n,
            last: n,
            stderr: matches!(stream, justless_core::text::Stream::Stderr),
            added: 0,
            deleted: 0,
            file_first: 0,
        }
    }

    pub fn stream_name(&self) -> &'static str {
        if self.stderr { "stderr" } else { "stdout" }
    }
    /// The identity used to compare runs. A patch hunk drops its line ranges,
    /// which shift whenever an earlier hunk grows or shrinks.
    fn key(&self) -> (&str, &str, &str) {
        let detail = if is_hunk_header(&self.detail) {
            let at = self.detail.bytes().take_while(|&b| b == b'@').count();
            let after_open = &self.detail[at + 1..];
            let bytes = after_open.as_bytes();
            let mut found = None;
            let needle_len = at + 1;
            if bytes.len() >= needle_len {
                for i in 0..=bytes.len() - needle_len {
                    if bytes[i] == b' ' && bytes[i + 1..i + needle_len].iter().all(|&b| b == b'@') {
                        found = Some(&after_open[i + needle_len..]);
                        break;
                    }
                }
            }
            found.unwrap_or(after_open)
        } else {
            &self.detail
        };
        (&self.name, detail, &self.digest)
    }
    fn counts(items: &[Item]) -> BTreeMap<(&str, &str, &str), usize> {
        let mut counts = BTreeMap::new();
        for item in items {
            *counts.entry(item.key()).or_default() += 1;
        }
        counts
    }

    fn write_display(&self, out: &mut String) {
        let _ = write!(
            out,
            "{} {} [{}:{}-{}]",
            self.name,
            self.detail,
            self.stream_name(),
            self.first,
            self.last
        );
    }

    pub fn display(&self) -> String {
        let mut out = String::with_capacity(self.name.len() + self.detail.len() + 24);
        self.write_display(&mut out);
        out
    }
}

pub use justless_core::text::short;

impl Summary {
    /// A test outcome line that reports failures, such as `test result: FAILED.` or
    /// `1 failed, 2 passed in 0.10s`. Output cut by `| tail` can keep this line and
    /// lose the names of the failing tests.
    fn failing_outcome(&self) -> Option<&str> {
        static FAILED: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(
                r"\bFAILED\b|\bFAIL\b|\b(?:FAILURES|ERRORS|RISKY)!|\b(?:Failures|Errors):\s*[1-9][0-9]*\b|(?:^|[^0-9])[1-9][0-9]* (?:fail(?:ed|ing|s)?|failures?|errors?|timed out)\b",
            )
            .expect("failing outcome pattern")
        });
        (self.kind == "tests")
            .then(|| self.outcomes.iter().find(|line| FAILED.is_match(line)))
            .flatten()
            .map(String::as_str)
    }

    /// Whether this and `prior` are patches of different commits, as `git show HEAD`
    /// prints before and after a commit. Compared, every item of both would show.
    pub fn other_commits(&self, prior: &Summary) -> bool {
        fn ids(summary: &Summary) -> std::collections::BTreeSet<&str> {
            summary
                .items
                .iter()
                .filter(|item| item.is_commit())
                .map(|item| item.name.as_str())
                .collect()
        }
        let (now, then) = (ids(self), ids(prior));
        !now.is_empty() && !then.is_empty() && now.is_disjoint(&then)
    }

    /// The first line of a patch summary, such as `1 commit(s), 3 diff section(s)`.
    pub fn patch_heading(&self) -> String {
        let commits = self.items.iter().filter(|item| item.is_commit()).count();
        let sections = format!("{} diff section(s)", self.items.len() - commits);
        if commits == 0 {
            sections
        } else {
            format!("{commits} commit(s), {sections}")
        }
    }

    /// A one-line outcome for handoffs, such as a failing test count or top lint rule.
    pub fn headline(&self) -> Option<String> {
        match self.kind.as_str() {
            "tests" if !self.items.is_empty() => Some(format!(
                "{} failing test(s), first {}",
                self.items.len(),
                self.items[0].name
            )),
            "tests" => self
                .cargo
                .as_ref()
                .filter(|totals| !totals.nextest_failures.is_empty())
                .map(|totals| {
                    let first = totals.nextest_failures[0]
                        .lines()
                        .next()
                        .unwrap_or(&totals.nextest_failures[0]);
                    let first = first.rsplit_once(" [").map_or(first, |(head, _)| head);
                    format!(
                        "{} failing test(s), first {first}",
                        totals.nextest_failures.len()
                    )
                })
                .or_else(|| self.failing_outcome().map(str::to_owned)),
            "lint" => {
                let total: usize = self
                    .items
                    .iter()
                    .filter_map(|i| i.digest.parse::<usize>().ok())
                    .sum();
                let top = self.items.first()?;
                Some(format!(
                    "{total} finding(s) in {} rule(s), first {} ×{}",
                    self.items.len(),
                    top.name,
                    top.digest
                ))
            }
            "diff" if !self.items.is_empty() => Some(self.patch_heading()),
            "plan" if !self.items.is_empty() || !self.outcomes.is_empty() => self
                .outcomes
                .last()
                .cloned()
                .or_else(|| Some(format!("{} resource change(s)", self.items.len()))),
            "xcodebuild" => {
                if !self.items.is_empty() {
                    Some(format!(
                        "xcodebuild: {} error(s), first {}",
                        self.items.len(),
                        self.items[0].name
                    ))
                } else {
                    self.outcomes.last().cloned()
                }
            }
            "audit" | "inventory" | "search" | "listing" => self.outcomes.first().cloned(),
            _ => None,
        }
    }

    /// Concise rerun delta block (`Compared with <id>:`) for security audit
    /// summaries (`kind == "audit"`), listing newly appeared advisories with
    /// exact line pointers into the new run and resolved advisories with prior
    /// line pointers. Returns `None` when kinds do not match or both runs have
    /// no indexed advisories.
    pub fn audit_delta(&self, prior_id: &str, old: &Summary) -> Option<String> {
        if self.kind != "audit"
            || old.kind != "audit"
            || (self.items.is_empty() && old.items.is_empty())
        {
            return None;
        }
        let known = Item::counts(&old.items);
        let current = Item::counts(&self.items);
        let mut out = format!("Compared with {prior_id}:\n");
        let mut unmatched = known.clone();
        let mut added = 0usize;
        for item in &self.items {
            match unmatched.get_mut(&item.key()) {
                Some(left) if *left > 0 => *left -= 1,
                _ => {
                    added += 1;
                    out.push_str("+ ");
                    item.write_display(&mut out);
                    out.push('\n');
                }
            }
        }
        let mut unmatched = current.clone();
        let mut resolved = 0usize;
        for item in &old.items {
            match unmatched.get_mut(&item.key()) {
                Some(left) if *left > 0 => *left -= 1,
                _ => {
                    resolved += 1;
                    let _ = writeln!(
                        out,
                        "- {} {} [prior {}:{}-{}]",
                        item.name,
                        item.detail,
                        item.stream_name(),
                        item.first,
                        item.last
                    );
                }
            }
        }
        if added == 0 && resolved == 0 {
            out.push_str("Advisories unchanged; raw output may differ.\n");
        } else if self.items.is_empty() && resolved > 0 {
            let _ = writeln!(out, "All {resolved} prior advisory/advisories resolved.");
        }
        Some(out)
    }

    pub fn render(&self, previous: Option<(&str, &Summary)>, status: i32) -> Option<String> {
        self.render_with_budget(previous, status, COMPACT_DIFF_BUDGET)
    }

    pub fn render_with_budget(
        &self,
        previous: Option<(&str, &Summary)>,
        status: i32,
        diff_budget: usize,
    ) -> Option<String> {
        if self.kind.is_empty()
            || (self.items.is_empty()
                && self.outcomes.is_empty()
                && self.cargo.is_none()
                && self.js.is_none()
                && self.plan.is_none()
                && self.xcodebuild.is_none()
                && !(self.kind == "diff" && previous.is_some_and(|(_, s)| !s.items.is_empty())))
        {
            return None;
        }
        if self.kind == "xcodebuild" {
            let xb = self.xcodebuild.as_ref()?;
            if status != 0
                && self.items.is_empty()
                && xb.failed_commands.is_empty()
                && xb.testing_failed.is_empty()
            {
                return None;
            }
            if status == 0
                && self.items.is_empty()
                && xb.failed_commands.is_empty()
                && xb.testing_failed.is_empty()
                && (!xb.succeeded || xb.failed)
            {
                return None;
            }
        }
        let mut report =
            String::with_capacity(self.items.len() * 80 + self.outcomes.len() * 48 + 64);
        if self.kind == "inventory" {
            if status != 0 {
                return None;
            }
            report.push_str(self.outcomes.first()?);
            report.push('\n');
        }
        if self.kind == "plan" && status != 0 && self.items.is_empty() {
            return None;
        }
        if self.kind == "tests" {
            if let Some(js) = self.js.as_ref() {
                let has_diff = previous.is_some_and(|(_, old)| {
                    old.kind == self.kind && (!self.items.is_empty() || !old.items.is_empty())
                });
                if !has_diff {
                    if status != 0 && self.items.is_empty() {
                        return None;
                    }
                    return Some(js.render());
                }
            }
            if let Some(totals) = self
                .cargo
                .as_ref()
                .filter(|totals| totals.nextest_summary.is_some())
            {
                let has_stdout_diff = previous.is_some_and(|(_, old)| {
                    old.kind == self.kind && (!self.items.is_empty() || !old.items.is_empty())
                });
                if !has_stdout_diff {
                    if status != 0 && totals.nextest_failures.is_empty() && self.items.is_empty() {
                        return None;
                    }
                    return Some(totals.render());
                }
            }
            if status != 0 && self.items.is_empty() {
                return None;
            }
            // With no failing test, cargo's totals line comes first.
            if !self.items.is_empty() || (self.cargo.is_none() && self.js.is_none()) {
                if self.items.is_empty() && self.failing_outcome().is_some() {
                    report.push_str("failing test names not in the captured output\n");
                } else {
                    let _ = writeln!(report, "{} reported failing test(s)", self.items.len());
                }
            }
        }
        let previous = previous.filter(|(_, s)| {
            s.kind == self.kind
                && !(self.kind == "tests" && self.items.is_empty() && s.items.is_empty())
        });
        let mut remaining = Vec::new();
        if let Some((id, old)) = previous {
            // Compare as multisets so identical hunks are matched one for one.
            let known = Item::counts(&old.items);
            let current = Item::counts(&self.items);
            let _ = writeln!(report, "Compared with {id}:");
            let mut unmatched = known.clone();
            for item in &self.items {
                match unmatched.get_mut(&item.key()) {
                    Some(left) if *left > 0 => {
                        *left -= 1;
                        remaining.push(item);
                    }
                    _ => {
                        report.push_str("+ ");
                        item.write_display(&mut report);
                        report.push('\n');
                    }
                }
            }
            let mut unmatched = current.clone();
            let mut resolved = 0usize;
            for item in &old.items {
                match unmatched.get_mut(&item.key()) {
                    Some(left) if *left > 0 => *left -= 1,
                    _ => {
                        resolved += 1;
                        let _ = writeln!(
                            report,
                            "- {} {} [prior {}:{}-{}]",
                            item.name,
                            item.detail,
                            item.stream_name(),
                            item.first,
                            item.last
                        );
                    }
                }
            }
            if known == current {
                report.push_str(if self.kind == "inventory" {
                    "Attention list unchanged.\n"
                } else {
                    "Indexed items unchanged; raw output may differ.\n"
                });
            }
            if self.kind == "tests" {
                if status == 0 && self.items.is_empty() && resolved > 0 {
                    let _ = writeln!(report, "All {resolved} prior failure(s) resolved.");
                } else if self.js.is_none() && !remaining.is_empty() {
                    let mut ptrs = String::new();
                    for (idx, item) in remaining.iter().take(6).enumerate() {
                        if idx > 0 {
                            ptrs.push_str(", ");
                        }
                        if item.first == item.last {
                            let _ = write!(ptrs, "{}:{}", item.stream_name(), item.first);
                        } else {
                            let _ =
                                write!(ptrs, "{}:{}-{}", item.stream_name(), item.first, item.last);
                        }
                    }
                    if remaining.len() > 6 {
                        let _ = write!(ptrs, ", +{} more", remaining.len() - 6);
                    }
                    let _ = writeln!(
                        report,
                        "Still failing: {} unchanged [{ptrs}]",
                        remaining.len()
                    );
                }
            }
            if self.kind == "plan"
                && let Some(plan) = &self.plan
            {
                plan.render_extras(&mut report);
            }
            if self.kind == "xcodebuild"
                && let Some(xb) = &self.xcodebuild
            {
                xb.write_failed_commands(&mut report);
                xb.write_testing_failed(&mut report);
            }
        } else if self.kind == "tests" {
            let mut groups: BTreeMap<(&str, &str), Vec<&Item>> = BTreeMap::new();
            for item in &self.items {
                groups
                    .entry((&item.detail, &item.digest))
                    .or_default()
                    .push(item);
            }
            for ((detail, _), items) in groups {
                if detail.is_empty() {
                    for item in items {
                        item.write_display(&mut report);
                        report.push('\n');
                    }
                } else {
                    let _ = write!(report, "{} test(s): ", items.len());
                    items[0].write_display(&mut report);
                    report.push('\n');
                    for item in &items[1..] {
                        let _ = writeln!(
                            report,
                            "  {} [{}:{}]",
                            item.name,
                            item.stream_name(),
                            item.first
                        );
                    }
                }
            }
        } else if self.kind == "diff" {
            return Some(self.render_diff_with(diff_budget, "", |_, _, _, _| None));
        } else if self.kind == "plan" {
            if let Some(plan) = &self.plan {
                if let Some(header) = &plan.header {
                    report.push_str(header);
                    report.push('\n');
                }
                if plan.refreshed > 0 {
                    let last = if plan.refreshed_last == 0 {
                        plan.refreshed_first
                    } else {
                        plan.refreshed_last
                    };
                    let _ = writeln!(
                        report,
                        "Refreshed/read {} resource(s) {}",
                        plan.refreshed,
                        stdout_tag(plan.refreshed_first, last)
                    );
                }
            }
            if !self.items.is_empty() {
                let _ = writeln!(report, "{} resource change(s)", self.items.len());
            }
            for item in &self.items {
                item.write_display(&mut report);
                report.push('\n');
            }
            if let Some(plan) = &self.plan {
                if plan.unchanged > 0 {
                    let last = if plan.unchanged_last == 0 {
                        plan.unchanged_first
                    } else {
                        plan.unchanged_last
                    };
                    let _ = writeln!(
                        report,
                        "{} unchanged {}",
                        plan.unchanged,
                        stdout_tag(plan.unchanged_first, last)
                    );
                }
                plan.render_extras(&mut report);
            }
        } else if self.kind == "xcodebuild" {
            if let Some(xb) = &self.xcodebuild {
                if self.items.is_empty()
                    && xb.failed_commands.is_empty()
                    && xb.testing_failed.is_empty()
                    && xb.succeeded
                {
                    for line in &self.outcomes {
                        report.push_str(line);
                        report.push('\n');
                    }
                    let before = report.len();
                    xb.write_collapsed(&mut report, true);
                    if report.len() > before {
                        report.push('\n');
                    }
                    return Some(report);
                }
                let _ = write!(report, "xcodebuild: {} error(s)", self.items.len());
                if xb.collapsed_stdout > 0 || xb.collapsed_stderr > 0 || xb.warnings > 0 {
                    report.push_str(" · ");
                    xb.write_collapsed(&mut report, false);
                }
                report.push('\n');
                for item in &self.items {
                    if item.detail.is_empty() {
                        let _ = writeln!(
                            report,
                            "{} [{}:{}-{}]",
                            item.name,
                            item.stream_name(),
                            item.first,
                            item.last
                        );
                    } else {
                        item.write_display(&mut report);
                        report.push('\n');
                    }
                }
                xb.write_failed_commands(&mut report);
                xb.write_testing_failed(&mut report);
            }
        } else {
            for item in &self.items {
                item.write_display(&mut report);
                report.push('\n');
            }
        }
        if let Some(js) = self.js.as_ref().filter(|_| self.kind == "tests") {
            report.push_str(&js.render_after_diff(&remaining));
            return Some(report);
        }
        if let Some(totals) = self.cargo.as_ref().filter(|_| self.kind == "tests") {
            if totals.nextest_summary.is_some() {
                if totals.nextest_failures.len() > self.items.len() {
                    for fail in &totals.nextest_failures {
                        if !self.items.iter().any(|item| fail.contains(&item.name)) {
                            report.push_str(fail);
                            report.push('\n');
                        }
                    }
                }
                report.push_str(&totals.render_nextest_summary());
            } else {
                report.push_str(&totals.render());
            }
            return Some(report);
        }
        for line in self
            .outcomes
            .iter()
            .skip(usize::from(self.kind == "inventory"))
        {
            report.push_str(line);
            report.push('\n');
        }
        Some(report)
    }

    /// Render a diff/patch summary in two tiers:
    /// 1. **Compact diff** (`<= budget` and strictly smaller than raw): replaces
    ///    redundant 4-line git headers with `=== path (+A -D) [stdout:first-last]`,
    ///    preserves mode/rename/binary lines verbatim, folds large generated files,
    ///    and keeps 100% of `+`/`-` lines with 1 line of context.
    /// 2. **File-grouped hunk index**: falls back when even the compact diff exceeds
    ///    `budget`, grouping multi-hunk files with `(+A -D, N hunks)` stats and
    ///    folding large generated files to 1 line.
    pub fn render_diff_with<F>(&self, budget: usize, flags: &str, replace: F) -> String
    where
        F: Fn(&str, usize, usize, Option<usize>) -> Option<String>,
    {
        let heading = format!("{}\n", self.patch_heading());
        if !self.diff_entries.is_empty()
            && !self.compact_overflowed
            && let Some(compact) = self.try_render_compact(&heading, flags, budget, &replace)
        {
            return compact;
        }
        self.render_hunk_index(&heading, flags, &replace)
    }

    fn ordered_diff_entries(&self) -> Vec<usize> {
        let has_commits = self
            .diff_entries
            .iter()
            .any(|e| matches!(e, DiffEntry::Commit { .. }));
        if !has_commits {
            let mut indices: Vec<usize> = (0..self.diff_entries.len()).collect();
            indices.sort_by_key(|&idx| match &self.diff_entries[idx] {
                DiffEntry::Commit { .. } => 0u8,
                DiffEntry::File(file) if file.lockfile || file.generated_folded => 1u8,
                DiffEntry::File(_) => 0u8,
            });
            return indices;
        }
        // Within commit-bearing diffs (`git show` / `git log -p`), keep each commit's
        // files attached to its commit header and place folded generated/vendored files
        // after real code files.
        let mut out = Vec::with_capacity(self.diff_entries.len());
        let mut i = 0;
        while i < self.diff_entries.len() {
            if matches!(self.diff_entries[i], DiffEntry::Commit { .. }) {
                out.push(i);
                i += 1;
            }
            let start = i;
            while i < self.diff_entries.len()
                && !matches!(self.diff_entries[i], DiffEntry::Commit { .. })
            {
                i += 1;
            }
            let mut slice: Vec<usize> = (start..i).collect();
            slice.sort_by_key(|&idx| match &self.diff_entries[idx] {
                DiffEntry::File(file) if file.generated_folded => 1u8,
                _ => 0u8,
            });
            out.extend(slice);
        }
        out
    }

    fn try_render_compact<F>(
        &self,
        heading: &str,
        flags: &str,
        budget: usize,
        replace: &F,
    ) -> Option<String>
    where
        F: Fn(&str, usize, usize, Option<usize>) -> Option<String>,
    {
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum LockMode {
            Normal,
            HunkGroup,
            OneLine,
            HeadOnly,
        }
        let order = self.ordered_diff_entries();
        let has_lockfile = self
            .diff_entries
            .iter()
            .any(|e| matches!(e, DiffEntry::File(f) if f.lockfile));
        let modes: &[LockMode] = if has_lockfile {
            &[
                LockMode::Normal,
                LockMode::HunkGroup,
                LockMode::OneLine,
                LockMode::HeadOnly,
            ]
        } else {
            &[LockMode::Normal]
        };
        for &mode in modes {
            let mut out = String::with_capacity(heading.len() + flags.len() + budget.min(4096));
            out.push_str(heading);
            out.push_str(flags);
            let mut failed_default = false;
            let mut over_budget = false;
            for &entry_idx in &order {
                match &self.diff_entries[entry_idx] {
                    DiffEntry::Commit { item_index } => {
                        if let Some(item) = self.items.get(*item_index) {
                            item.write_display(&mut out);
                            out.push('\n');
                        }
                    }
                    DiffEntry::File(file) => {
                        let default = file.render_compact();
                        let replaced = replace(
                            &file.path,
                            file.first,
                            file.last,
                            default.as_ref().map(String::len),
                        );
                        let chosen = if file.lockfile {
                            match (mode, replaced) {
                                (LockMode::HeadOnly, Some(text)) => {
                                    if let Some(head) = text.lines().next() {
                                        format!("{head}\n")
                                    } else {
                                        text
                                    }
                                }
                                (_, Some(text)) => text,
                                (LockMode::Normal, None) => match default {
                                    Some(compact) => compact,
                                    None => file.render_hunk_group(&self.items),
                                },
                                (LockMode::HunkGroup, None) => file.render_hunk_group(&self.items),
                                (LockMode::OneLine | LockMode::HeadOnly, None) => {
                                    file.render_lockfile_folded(&self.items)
                                }
                            }
                        } else {
                            match replaced {
                                Some(text) => text,
                                None => match default {
                                    Some(compact) => compact,
                                    None => {
                                        failed_default = true;
                                        break;
                                    }
                                },
                            }
                        };
                        out.push_str(&chosen);
                    }
                }
                if out.len() > budget {
                    over_budget = true;
                    break;
                }
            }
            if failed_default {
                return None;
            }
            if over_budget {
                continue;
            }
            for line in &self.outcomes {
                out.push_str(line);
                out.push('\n');
            }
            let smaller = self.diff_raw_bytes == 0 || out.len() < self.diff_raw_bytes;
            if out.len() <= budget && smaller {
                return Some(out);
            }
        }
        None
    }

    fn render_hunk_index<F>(&self, heading: &str, flags: &str, replace: &F) -> String
    where
        F: Fn(&str, usize, usize, Option<usize>) -> Option<String>,
    {
        let mut out = String::with_capacity(heading.len() + flags.len() + self.items.len() * 64);
        out.push_str(heading);
        out.push_str(flags);
        if self.diff_entries.is_empty() {
            let mut i = 0;
            while i < self.items.len() {
                let item = &self.items[i];
                if item.is_commit() {
                    item.write_display(&mut out);
                    out.push('\n');
                    i += 1;
                    continue;
                }
                let mut end = i + 1;
                while end < self.items.len()
                    && !self.items[end].is_commit()
                    && self.items[end].name == item.name
                {
                    end += 1;
                }
                let group = &self.items[i..end];
                let first = group[0].first;
                let last = group.last().map_or(first, |it| it.last);
                let default_len: usize = group.iter().map(|it| it.display().len() + 1).sum();
                if let Some(replaced) = replace(&item.name, first, last, Some(default_len)) {
                    out.push_str(&replaced);
                } else {
                    for it in group {
                        it.write_display(&mut out);
                        out.push('\n');
                    }
                }
                i = end;
            }
        } else {
            let order = self.ordered_diff_entries();
            for entry_idx in order {
                match &self.diff_entries[entry_idx] {
                    DiffEntry::Commit { item_index } => {
                        if let Some(item) = self.items.get(*item_index) {
                            item.write_display(&mut out);
                            out.push('\n');
                        }
                    }
                    DiffEntry::File(file) => {
                        let default = file.render_hunk_group(&self.items);
                        if let Some(replaced) =
                            replace(&file.path, file.first, file.last, Some(default.len()))
                        {
                            out.push_str(&replaced);
                        } else {
                            out.push_str(&default);
                        }
                    }
                }
            }
        }
        for line in &self.outcomes {
            out.push_str(line);
            out.push('\n');
        }
        out
    }
}

impl DiffFile {
    fn render_folded(&self) -> String {
        let tag = if self.vendored_folded {
            "vendored"
        } else {
            "generated"
        };
        format!(
            "=== {} ({tag}, +{} -{}) [stdout:{}-{}]\n",
            self.path, self.added, self.deleted, self.first, self.last
        )
    }

    fn render_lockfile_folded(&self, items: &[Item]) -> String {
        let slice = items.get(self.items_start..self.items_end).unwrap_or(&[]);
        let hunk_count = slice.iter().filter(|i| is_hunk_header(&i.detail)).count();
        if hunk_count > 0 {
            let noun = if hunk_count == 1 { "hunk" } else { "hunks" };
            format!(
                "=== {} (lockfile, +{} -{}, {hunk_count} {noun}) [stdout:{}-{}]\n",
                self.path, self.added, self.deleted, self.first, self.last
            )
        } else {
            format!(
                "=== {} (lockfile, +{} -{}) [stdout:{}-{}]\n",
                self.path, self.added, self.deleted, self.first, self.last
            )
        }
    }

    fn render_pure_rename(&self) -> Option<String> {
        let (old, new) = self.pure_rename.as_ref()?;
        Some(format!(
            "rename {old} -> {new} (100%) [stdout:{}-{}]\n",
            self.first, self.last
        ))
    }

    fn render_compact(&self) -> Option<String> {
        if self.generated_folded {
            return Some(self.render_folded());
        }
        if let Some(renamed) = self.render_pure_rename() {
            return Some(renamed);
        }
        let hunks = self.hunks.as_ref()?;
        let mut out = String::with_capacity(self.path.len() + 64 + hunks.len() * 128);
        if self.added > 0 || self.deleted > 0 {
            let _ = writeln!(
                out,
                "=== {} (+{} -{}) [stdout:{}-{}]",
                self.path, self.added, self.deleted, self.first, self.last
            );
        } else {
            let _ = writeln!(
                out,
                "=== {} [stdout:{}-{}]",
                self.path, self.first, self.last
            );
        }
        for meta in &self.meta_lines {
            out.push_str(meta);
            out.push('\n');
        }
        for hunk in hunks {
            out.push_str(&hunk.header);
            out.push('\n');
            for line in &hunk.lines {
                out.push_str(line);
                out.push('\n');
            }
        }
        Some(out)
    }

    fn render_hunk_group(&self, items: &[Item]) -> String {
        if self.generated_folded {
            return self.render_folded();
        }
        if let Some(renamed) = self.render_pure_rename() {
            return renamed;
        }
        let slice = items.get(self.items_start..self.items_end).unwrap_or(&[]);
        if slice.is_empty() {
            return String::new();
        }
        if slice.len() == 1 {
            let item = &slice[0];
            if is_hunk_header(&item.detail) && self.whitespace_hunk_firsts.contains(&item.first) {
                return format!(
                    "{} {} (whitespace/indent only, -{} +{} lines) [{}:{}-{}]\n",
                    item.name,
                    item.detail,
                    item.deleted,
                    item.added,
                    item.stream_name(),
                    item.first,
                    item.last
                );
            }
            return format!("{}\n", item.display());
        }
        let hunk_count = slice.iter().filter(|i| is_hunk_header(&i.detail)).count();
        let mut out = String::with_capacity(self.path.len() + 64 + slice.len() * 64);
        if hunk_count > 0 {
            let noun = if hunk_count == 1 { "hunk" } else { "hunks" };
            let _ = writeln!(
                out,
                "{} (+{} -{}, {hunk_count} {noun}) [stdout:{}-{}]",
                self.path, self.added, self.deleted, self.first, self.last
            );
        } else {
            let _ = writeln!(out, "{} [stdout:{}-{}]", self.path, self.first, self.last);
        }
        for item in slice {
            if is_hunk_header(&item.detail) {
                if self.whitespace_hunk_firsts.contains(&item.first) {
                    let _ = writeln!(
                        out,
                        "  {} (whitespace/indent only, -{} +{} lines) [{}:{}-{}]",
                        item.detail,
                        item.deleted,
                        item.added,
                        item.stream_name(),
                        item.first,
                        item.last
                    );
                } else {
                    let _ = writeln!(
                        out,
                        "  {} (+{} -{}) [{}:{}-{}]",
                        item.detail,
                        item.added,
                        item.deleted,
                        item.stream_name(),
                        item.first,
                        item.last
                    );
                }
            } else {
                let _ = writeln!(
                    out,
                    "  {} [{}:{}-{}]",
                    item.detail,
                    item.stream_name(),
                    item.first,
                    item.last
                );
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Real `git show 0940ff5 4e5ef6a` output from this repository.
    const SHOW: &str = include_str!("../../../fixtures/patches/git_show.txt");

    #[test]
    fn container_exec_selects_the_inner_test_summary_family() {
        let cases: &[(&[&str], &str)] = &[
            (
                &[
                    "docker",
                    "exec",
                    "-w",
                    "/app",
                    "web",
                    "pnpm",
                    "exec",
                    "playwright",
                    "test",
                ],
                "playwright test",
            ),
            (
                &[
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
                ],
                "playwright test",
            ),
            (
                &[
                    "docker",
                    "compose",
                    "-f",
                    "compose.yml",
                    "exec",
                    "--no-TTY",
                    "--index=2",
                    "-e",
                    "CI=1",
                    "web",
                    "playwright",
                    "test",
                    "--reporter=list",
                ],
                "playwright test",
            ),
            (
                &[
                    "podman",
                    "exec",
                    "-w/app",
                    "-e",
                    "NO_COLOR=1",
                    "web",
                    "pnpm",
                    "exec",
                    "playwright",
                    "test",
                ],
                "playwright test",
            ),
            (&["docker", "exec", "web", "pytest"], "pytest"),
            (
                &[
                    "docker",
                    "exec",
                    "-e",
                    "PYTHONUNBUFFERED=1",
                    "web",
                    "python3",
                    "-m",
                    "pytest",
                    "-q",
                ],
                "pytest",
            ),
            (
                &["podman", "compose", "exec", "-T", "web", "pytest", "-q"],
                "pytest",
            ),
            (
                &[
                    "docker", "exec", "web", "python3", "-m", "unittest", "discover",
                ],
                "unittest",
            ),
            (
                &[
                    "docker", "compose", "exec", "-T", "web", "go", "test", "./...",
                ],
                "go test",
            ),
            (
                &["docker", "exec", "web", "cargo", "test", "--lib"],
                "cargo test",
            ),
            (
                &[
                    "podman", "exec", "web", "cargo", "+nightly", "nextest", "run",
                ],
                "cargo nextest",
            ),
            (
                &["podman", "exec", "web", "bundle", "exec", "rspec"],
                "rspec",
            ),
            (
                &[
                    "docker",
                    "compose",
                    "exec",
                    "-T",
                    "web",
                    "vendor/bin/phpunit",
                ],
                "phpunit",
            ),
            (
                &["docker", "exec", "web", "php", "artisan", "test"],
                "phpunit",
            ),
            (&["docker", "exec", "web", "mix", "test"], "mix test"),
            (&["docker", "exec", "web", "deno", "test"], "deno test"),
            (&["docker", "exec", "web", "dotnet", "test"], "dotnet test"),
            (&["docker", "exec", "web", "swift", "test"], "swift test"),
            (&["docker", "exec", "web", "ctest"], "ctest"),
            // Non-display or rejected container exec invocations fall back to "other".
            (
                &["docker", "exec", "web", "playwright", "test", "--ui"],
                "other",
            ),
            (
                &[
                    "docker",
                    "exec",
                    "web",
                    "playwright",
                    "test",
                    "--reporter=json",
                ],
                "other",
            ),
            (&["docker", "exec", "-it", "web", "pytest"], "other"),
            (
                &["docker", "exec", "-d", "web", "playwright", "test"],
                "other",
            ),
            (
                &[
                    "docker",
                    "exec",
                    "--privileged",
                    "web",
                    "playwright",
                    "test",
                ],
                "other",
            ),
            (
                &["docker", "exec", "-e", "SECRET=abc", "web", "pytest"],
                "other",
            ),
            (&["docker", "exec", "web", "env"], "other"),
            (
                &[
                    "docker",
                    "compose",
                    "exec",
                    "-T",
                    "web",
                    "sh",
                    "-c",
                    "pytest -q",
                ],
                "other",
            ),
            (
                &[
                    "docker",
                    "compose",
                    "-f",
                    "../outside.yml",
                    "exec",
                    "-T",
                    "web",
                    "pytest",
                ],
                "other",
            ),
        ];
        for (argv, expected) in cases {
            let args: Vec<_> = argv.iter().map(std::ffi::OsString::from).collect();
            assert_eq!(super::family(&args), *expected, "{argv:?}");
        }
    }

    fn parse(family: &str, text: &str) -> Summary {
        let mut parser = Parser::new(family, None);
        for (index, line) in text.split_inclusive('\n').enumerate() {
            parser.observe(line, index + 1);
        }
        parser.finish()
    }

    #[test]
    fn commit_patches_list_each_header_then_its_hunks() {
        let args = |line: &str| line.split(' ').map(OsString::from).collect::<Vec<_>>();
        for (line, expected) in [
            ("git show HEAD~3", "git show"),
            ("git log -p -2", "git log"),
            ("git log -U1", "git log"),
            ("git log --oneline -5", "git"),
            ("git log -- -p", "git"),
            ("gh pr diff 42", "git diff"),
            ("glab mr diff 17", "git diff"),
        ] {
            assert_eq!(family(&args(line)), expected, "{line}");
        }
        let summary = parse("git show", SHOW);
        // `SHOW` (~1.6 KB) fits in Tier 1 (Compact Diff): preserves 100% of `+`/`-`
        // lines, mode/binary headers, and trims context to 1 line.
        let compact = summary.render(None, 0).unwrap();
        assert!(
            compact.len() < SHOW.len(),
            "{} vs {}",
            compact.len(),
            SHOW.len()
        );
        assert!(
            compact.starts_with(
                "2 commit(s), 4 diff section(s)\n\
                 commit 0940ff5cd49d build(deps): depend on libc on Unix for signal forwarding [stdout:1-7]\n\
                 === Cargo.lock (+1 -0) [stdout:9-20]\n"
            ),
            "{compact}"
        );
        assert!(compact.contains("+ \"libc\",\n"), "{compact}");
        assert!(compact.contains("+libc = \"0.2\"\n"), "{compact}");
        assert!(compact.contains("-# Justless\n"), "{compact}");
        assert!(
            compact.contains(
                "=== assets/logo.png [stdout:62-65]\n\
                 new file mode 100644\n\
                 Binary files /dev/null and b/assets/logo.png differ\n"
            ),
            "{compact}"
        );
        // Context trimmed from 3 lines down to 1 adjacent line: `"anyhow"` and `"clap"` are cut, `"ignore"` and `"proc-macro2"` remain.
        assert!(!compact.contains("\"anyhow\""), "{compact}");
        assert!(
            compact.contains("  \"ignore\",\n+ \"libc\",\n  \"proc-macro2\","),
            "{compact}"
        );
        // Tier 2 (Hunk Index) when compact diff does not fit the budget:
        let index = summary.render_diff_with(10, "", |_, _, _, _| None);
        assert_eq!(
            index,
            "2 commit(s), 4 diff section(s)\n\
             commit 0940ff5cd49d build(deps): depend on libc on Unix for signal forwarding [stdout:1-7]\n\
             Cargo.lock @@ -274,6 +274,7 @@ dependencies = [ [stdout:13-20]\n\
             Cargo.toml @@ -41,3 +41,6 @@ tree-sitter-zig = \"1.1\" [stdout:25-31]\n\
             commit 4e5ef6a7fe67 docs(readme): add the logo and tagline [stdout:33-37]\n\
             README.md @@ -1,4 +1,17 @@ [stdout:43-61]\n\
             assets/logo.png new file mode 100644 [stdout:62-65]\n"
        );
        assert_eq!(
            summary.headline().as_deref(),
            Some("2 commit(s), 4 diff section(s)")
        );
        // A rerun with a changed message reports that header only.
        let reworded = parse("git log", &SHOW.replace("add the logo", "add a logo"));
        let delta = reworded.render(Some(("run-1", &summary)), 0).unwrap();
        assert_eq!(
            delta,
            "Compared with run-1:\n\
             + commit 4e5ef6a7fe67 docs(readme): add a logo and tagline [stdout:33-37]\n\
             - commit 4e5ef6a7fe67 docs(readme): add the logo and tagline [prior stdout:33-37]\n"
        );
        // A rerun that shows only other commits is not compared with them.
        let second = &SHOW[SHOW.find("commit 4e5").unwrap()..];
        let other = second.replacen("4e5ef6a7fe67", "fedcba987654", 1);
        assert!(!parse("git show", second).other_commits(&summary));
        assert!(parse("git show", &other).other_commits(&summary));
        assert!(!summary.other_commits(&Summary::default()));
    }

    #[test]
    fn commit_output_without_a_plain_patch_keeps_the_preview() {
        let header = SHOW.split("diff --git").next().unwrap();
        for text in [
            // `--raw`, `--oneline`, a blank inside a hunk, `git show -s`, and `git show REV:path`.
            SHOW.replacen(
                "\ndiff --git",
                "\n:100644 100644 1111111 2222222 M\tCargo.lock\n\ndiff --git",
                1,
            ),
            SHOW.replacen(
                "commit 0940ff5cd49d5b8fc541e004d5dd8e69e793adad",
                "0940ff5 build(deps)",
                1,
            ),
            SHOW.replacen("  \"clap\",\n", "\n", 1),
            header.to_owned(),
            "[package]\nname = \"justless\"\n".to_owned(),
            // `--stat` alone without a patch still keeps the verbatim preview.
            format!("{header} Cargo.lock | 1 +\n 1 file changed, 1 insertion(+)\n"),
        ] {
            assert!(parse("git show", &text).items.is_empty(), "{text}");
        }
        // `git diff` output with non-stat prose before `diff --git` is discarded.
        assert!(parse("git diff", SHOW).items.is_empty());
        // `git diff --stat` alone (no patch) produces no items so raw stat stays verbatim.
        assert!(
            parse(
                "git diff",
                " src/lib.rs | 4 ++--\n 1 file changed, 2 insertions(+), 2 deletions(-)\n"
            )
            .items
            .is_empty()
        );
    }

    #[test]
    fn stat_blocks_merge_commits_and_tiered_rendering_preserve_all_changes() {
        // 1. `--stat` alongside `-p` on both `git show` and `git diff` is parsed cleanly.
        let with_stat = SHOW.replacen(
            "\ndiff --git",
            "\n Cargo.lock | 1 +\n Cargo.toml | 3 +++\n 2 files changed, 4 insertions(+)\n\ndiff --git",
            1,
        );
        let parsed_stat = parse("git show", &with_stat);
        assert_eq!(parsed_stat.items.len(), 6);
        assert!(
            parsed_stat
                .render(None, 0)
                .unwrap()
                .contains("+libc = \"0.2\""),
            "{:?}",
            parsed_stat.render(None, 0)
        );
        let diff_with_stat = concat!(
            " src/lib.rs | 2 +-\n",
            " 1 file changed, 1 insertion(+), 1 deletion(-)\n",
            "\n",
            "diff --git a/src/lib.rs b/src/lib.rs\n",
            "index 1111111..2222222 100644\n",
            "--- a/src/lib.rs\n",
            "+++ b/src/lib.rs\n",
            "@@ -1,5 +1,5 @@ fn f() {\n",
            " a\n",
            " b\n",
            "-c\n",
            "+d\n",
            " e\n",
        );
        let parsed_diff_stat = parse("git diff", diff_with_stat);
        let rendered_diff_stat = parsed_diff_stat.render(None, 0).unwrap();
        assert!(
            rendered_diff_stat.contains("=== src/lib.rs (+1 -1) [stdout:4-13]"),
            "{rendered_diff_stat}"
        );
        assert!(
            rendered_diff_stat.contains("-c\n+d\n"),
            "{rendered_diff_stat}"
        );

        // 2. Merge commit (`diff --cc` with `@@@` combined hunk and `mode` header).
        let merge = "\
commit 1234567890abcdef1234567890abcdef12345678
Merge: 1111111 2222222
Author: Dev <dev@example.com>
Date:   Mon Jan 1 00:00:00 2026 +0000

    Merge branch 'feature'

diff --cc src/lib.rs
index 1111111,2222222..3333333
mode 100644,100644..100755
--- a/src/lib.rs
+++ b/src/lib.rs
@@@ -1,5 -1,5 +1,7 @@@ fn main() {
  line1
  line2
  line3
 +from_b
+ from_a
++merged
 -old_b
  line4
  line5
  line6
";
        let merged = parse("git show", merge);
        assert_eq!(merged.items.len(), 2);
        assert_eq!((merged.items[1].added, merged.items[1].deleted), (3, 1));
        let merged_rendered = merged.render(None, 0).unwrap();
        assert!(
            merged_rendered
                .contains("=== src/lib.rs (+3 -1) [stdout:8-23]\nmode 100644,100644..100755\n"),
            "{merged_rendered}"
        );
        assert!(
            merged_rendered.contains(" +from_b\n+ from_a\n++merged\n -old_b\n"),
            "{merged_rendered}"
        );
        assert!(!merged_rendered.contains("  line1\n"), "{merged_rendered}");
        assert!(merged_rendered.contains("  line3\n"), "{merged_rendered}");

        // 3. Large multi-hunk diff exceeds compact tier and falls back to file-grouped hunk index with (+A -D).
        let mut big = String::new();
        big.push_str("diff --git a/src/foo.rs b/src/foo.rs\nindex 1111111..2222222 100644\n--- a/src/foo.rs\n+++ b/src/foo.rs\n");
        for h in 0..3 {
            let line = 10 + h * 100;
            big.push_str(&format!("@@ -{line},4 +{line},60 @@ fn f{h}() {{\n ctx\n"));
            big.push_str(&format!("-old_{h}\n"));
            for k in 0..57 {
                big.push_str(&format!(
                    "+    let value_{h}_{k} = compute_something_long({h}, {k});\n"
                ));
            }
            big.push_str(" end\n");
        }
        let big_summary = parse("git diff", &big);
        let big_rendered = big_summary.render(None, 0).unwrap();
        assert!(
            big_rendered.starts_with("3 diff section(s)\n"),
            "{big_rendered}"
        );
        assert!(
            big_rendered.contains("src/foo.rs (+171 -3, 3 hunks) [stdout:1-"),
            "{big_rendered}"
        );
        assert!(
            big_rendered.contains("  @@ -10,4 +10,60 @@ fn f0() { (+57 -1) [stdout:"),
            "{big_rendered}"
        );
        assert!(
            big_rendered.contains("  @@ -210,4 +210,60 @@ fn f2() { (+57 -1) [stdout:"),
            "{big_rendered}"
        );

        // 4. Huge generated snapshot section folds to 1 line so real code stays in Tier 1 Compact Diff!
        let mut snap = String::from(
            "diff --git a/tests/out.snap b/tests/out.snap\nindex 111..222 100644\n--- a/tests/out.snap\n+++ b/tests/out.snap\n@@ -1,1 +1,200 @@\n-old\n",
        );
        for i in 0..200 {
            snap.push_str(&format!(
                "+generated snapshot output row {i:03} with payload\n"
            ));
        }
        snap.push_str(
            "diff --git a/src/real.rs b/src/real.rs\nindex 333..444 100644\n--- a/src/real.rs\n+++ b/src/real.rs\n@@ -1,5 +1,5 @@ fn real() {\n c1\n c2\n-let x = 1;\n+let x = 2;\n c3\n",
        );
        let snap_summary = parse("git diff", &snap);
        let snap_rendered = snap_summary.render(None, 0).unwrap();
        assert!(
            snap_rendered.len() < 400,
            "got {} bytes:\n{snap_rendered}",
            snap_rendered.len()
        );
        assert!(
            snap_rendered.contains("=== tests/out.snap (generated, +200 -1) [stdout:1-206]\n"),
            "{snap_rendered}"
        );
        assert!(
            snap_rendered.contains("=== src/real.rs (+1 -1) [stdout:207-216]\n"),
            "{snap_rendered}"
        );
        assert!(
            snap_rendered.contains("-let x = 1;\n+let x = 2;\n"),
            "{snap_rendered}"
        );
    }

    #[test]
    fn a_last_hunk_cut_short_is_marked_only_when_the_output_can_end_early() {
        let patch = "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1,3 +1,3 @@ fn a\n x\n-y\n+z\n w\n@@ -9 +9,2 @@\n-q\n+r\n+s\n";
        let lines: Vec<&str> = patch.split_inclusive('\n').collect();
        let thinned: String = lines
            .iter()
            .filter(|line| !line.starts_with(' '))
            .copied()
            .collect();
        // The text, whether it can end early, and the last item's detail.
        for (text, ends_early, last) in [
            (patch.to_owned(), true, "@@ -9 +9,2 @@"),
            (lines[..11].concat(), true, "@@ -9 +9,2 @@ (cut off)"),
            (lines[..11].concat(), false, "@@ -9 +9,2 @@"),
            (lines[..7].concat(), true, "@@ -1,3 +1,3 @@ fn a (cut off)"),
            (
                thinned[..thinned.len() - 2].to_owned(),
                true,
                "@@ -9 +9,2 @@",
            ),
        ] {
            let mut parser = Parser::new("git diff", None);
            if ends_early {
                parser.ends_early();
            }
            for (index, line) in text.split_inclusive('\n').enumerate() {
                parser.observe(line, index + 1);
            }
            let summary = parser.finish();
            assert_eq!(summary.items.last().unwrap().detail, last, "{text}");
        }
    }

    #[test]
    fn doctest_compile_failure_points_at_its_failure_block() {
        // A doctest that does not compile has no panic, so its reason is the
        // compiler error in its block under `failures:`, not its `... FAILED` line.
        let output = "\nrunning 1 test\n\
            test src/lib.rs - f (line 3) ... FAILED\n\
            \n\
            failures:\n\
            \n\
            ---- src/lib.rs - f (line 3) stdout ----\n\
            error[E0425]: cannot find value `y` in this scope\n \
            --> src/lib.rs:4:1\n  \
            |\n\
            4 | y\n  \
            | ^ not found in this scope\n\
            \n\
            error: aborting due to 1 previous error\n\
            \n\
            Couldn't compile the test.\n\
            \n\
            failures:\n    \
            src/lib.rs - f (line 3)\n\
            \n\
            test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.05s\n\n";
        let rendered = parse("cargo test", output).render(None, 100).unwrap();
        assert!(
            rendered.contains("src/lib.rs - f (line 3)  [stdout:7-16]"),
            "{rendered}"
        );
        // A panicking test keeps its reference to the panic and its message.
        let panicked = "\nrunning 1 test\n\
            test tests::b ... FAILED\n\
            \n\
            failures:\n\
            \n\
            ---- tests::b stdout ----\n\
            \n\
            thread 'tests::b' panicked at src/lib.rs:9:9:\n\
            assertion `left == right` failed\n  \
            left: 1\n \
            right: 2\n\
            note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace\n\
            \n\
            \n\
            failures:\n    \
            tests::b\n\
            \n\
            test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n\n";
        let rendered = parse("cargo test", panicked).render(None, 100).unwrap();
        assert!(rendered.contains("[stdout:9-12]"), "{rendered}");
    }

    #[test]
    fn a_flaky_nextest_test_is_not_a_failure_when_streams_are_merged() {
        let merged = "    Starting 2 tests across 1 binary
        PASS [   0.003s] demo tests::ok
  TRY 1 FAIL [   0.003s] demo tests::flaky
   RETRY 2/2 [         ] demo tests::flaky
  TRY 2 PASS [   0.002s] demo tests::flaky
------------
     Summary [   0.020s] 2 tests run: 2 passed (1 flaky), 0 skipped
   FLAKY 2/2 [   0.002s] demo tests::flaky
";
        let summary = parse("cargo nextest", merged);
        let rendered = summary.render(None, 100).unwrap_or_default();
        assert!(!rendered.contains("reported failing"), "{rendered}");
        assert!(
            summary
                .items
                .iter()
                .all(|item| !item.name.contains("flaky")),
            "{rendered}"
        );
    }

    #[test]
    fn quoted_and_spaced_diff_names_label_their_files() {
        let diff = "diff --git \"a/caf\\303\\251.rs\" \"b/caf\\303\\251.rs\"\n\
             index 1111111..2222222 100644\n\
             --- \"a/caf\\303\\251.rs\"\n\
             +++ \"b/caf\\303\\251.rs\"\n\
             @@ -1 +1 @@\n\
             -pub fn a() {}\n\
             +pub fn a() -> u8 { 1 }\n\
             diff --git a/plan b/x.md b/plan b/x.md\n\
             index 3333333..4444444 100644\n\
             --- a/plan b/x.md\n\
             +++ b/plan b/x.md\n\
             @@ -1 +1 @@\n\
             -old\n\
             +new\n";
        let summary = parse("git diff", diff);
        let rendered = summary.render_diff_with(64 * 1024, "", |_, _, _, _| None);
        assert!(
            rendered.contains("=== café.rs (+1 -1) [stdout:1-7]"),
            "{rendered}"
        );
        assert!(
            rendered.contains("=== plan b/x.md (+1 -1) [stdout:8-14]"),
            "{rendered}"
        );
        let index = summary.render_diff_with(10, "", |_, _, _, _| None);
        assert!(
            index.contains("café.rs @@ -1 +1 @@ [stdout:5-7]"),
            "{index}"
        );
        assert!(
            index.contains("plan b/x.md @@ -1 +1 @@ [stdout:12-14]"),
            "{index}"
        );

        // A name with a control byte stays as Git quoted it, so it cannot forge a line.
        let evil = "diff --git \"a/evil\\n=== fake.rs\" \"b/evil\\n=== fake.rs\"\n\
             index 1111111..2222222 100644\n\
             --- \"a/evil\\n=== fake.rs\"\n\
             +++ \"b/evil\\n=== fake.rs\"\n\
             @@ -1 +1 @@\n\
             -a\n\
             +b\n";
        let rendered = parse("git diff", evil).render_diff_with(64 * 1024, "", |_, _, _, _| None);
        assert!(!rendered.contains("\n=== fake.rs"), "{rendered}");
        assert!(rendered.contains("evil\\n=== fake.rs"), "{rendered}");

        // A rename inside a `plan b/` folder takes its name from `rename to`.
        let renamed = "diff --git a/plan b/x.md b/plan b/y.md\n\
             similarity index 50%\n\
             rename from plan b/x.md\n\
             rename to plan b/y.md\n\
             index 1111111..2222222 100644\n\
             --- a/plan b/x.md\n\
             +++ b/plan b/y.md\n\
             @@ -1 +1 @@\n\
             -a\n\
             +b\n";
        let summary = parse("git diff", renamed);
        let rendered = summary.render_diff_with(64 * 1024, "", |_, _, _, _| None);
        assert!(rendered.contains("=== plan b/y.md (+1 -1)"), "{rendered}");
        let index = summary.render_diff_with(10, "", |_, _, _, _| None);
        assert!(
            index.contains("plan b/y.md (+1 -1, 1 hunk) [stdout:1-10]"),
            "{index}"
        );
        assert!(!index.contains("\ny.md"), "{index}");
    }

    #[test]
    fn an_oversized_lockfile_with_no_description_keeps_the_other_files_compact() {
        let mut diff = String::from(
            "diff --git a/src/lib.rs b/src/lib.rs\n\
             index 1111111..2222222 100644\n\
             --- a/src/lib.rs\n\
             +++ b/src/lib.rs\n\
             @@ -1,3 +1,3 @@\n\
              pub fn a() {}\n\
             -pub fn b() {}\n\
             +pub fn b() -> u8 { 1 }\n\
              pub fn c() {}\n\
             diff --git a/Cargo.lock b/sub/Cargo.lock\n\
             similarity index 90%\n\
             rename from Cargo.lock\n\
             rename to sub/Cargo.lock\n\
             index 3333333..4444444 100644\n\
             --- a/Cargo.lock\n\
             +++ b/sub/Cargo.lock\n\
             @@ -1,1 +1,400 @@\n\
              version = 4\n",
        );
        for i in 0..400 {
            diff.push_str(&format!(
                "+name = \"crate-number-{i:04}-with-a-long-name\"\n"
            ));
        }
        let summary = parse("git diff", &diff);
        let rendered = summary.render_diff_with(64 * 1024, "", |_, _, _, _| None);
        assert!(
            rendered.contains("+pub fn b() -> u8 { 1 }"),
            "the source file keeps its compact hunk: {rendered}"
        );
        // The lockfile keeps its hunk index, rename included.
        assert!(
            rendered.contains(
                "sub/Cargo.lock (+400 -0, 1 hunk) [stdout:10-418]\n  \
                 rename from Cargo.lock [stdout:10-16]\n  \
                 @@ -1,1 +1,400 @@ (+400 -0) [stdout:17-418]\n"
            ),
            "{rendered}"
        );
    }

    #[test]
    fn cargo_nextest_failures_panics_and_summaries_are_parsed() {
        let args = |line: &str| line.split(' ').map(OsString::from).collect::<Vec<_>>();
        assert_eq!(
            family(&args("cargo nextest run --workspace")),
            "cargo nextest"
        );
        assert_eq!(family(&args("cargo nextest list")), "cargo");

        let failing = "\
    Starting 3 tests across 1 binary
        PASS [   0.004s] demo::unit test_ok
        FAIL [   0.012s] (1/2) demo::unit test_bad
--- STDERR:              demo::unit test_bad ---
thread 'test_bad' panicked at src/lib.rs:42:5:
assertion `left == right` failed
  left: 1
 right: 2
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace
     TIMEOUT [  60.001s] demo::unit test_hang
------------
     Summary [  60.020s] 3 tests run: 1 passed, 1 failed, 1 timed out, 0 skipped
        FAIL [   0.012s] demo::unit test_bad
     TIMEOUT [  60.001s] demo::unit test_hang
";
        let summary = parse("cargo nextest", failing);
        let rendered = summary.render(None, 100).unwrap();
        assert!(
            rendered.contains("2 reported failing test(s)"),
            "{rendered}"
        );
        assert!(
            rendered.contains(
                "FAIL demo::unit test_bad [stdout:5-8]\n  thread 'test_bad' panicked at src/lib.rs:42:5:\n  assertion `left == right` failed\n  left: 1\n  right: 2"
            ),
            "{rendered}"
        );
        assert!(
            rendered.contains("TIMEOUT demo::unit test_hang [stdout:10]"),
            "{rendered}"
        );
        assert!(
            rendered.contains(
                "Summary [  60.020s] 3 tests run: 1 passed, 1 failed, 1 timed out, 0 skipped"
            ),
            "{rendered}"
        );
        assert!(
            rendered.contains("stdout: 3 nextest pass/status line(s)"),
            "{rendered}"
        );

        // Unmerged nextest output written to stderr compacts with `[stderr:...]` pointers.
        let mut parser = Parser::new("cargo nextest", None);
        for (index, line) in failing.split_inclusive('\n').enumerate() {
            parser.observe_stderr(line, index + 1);
        }
        let stderr_summary = parser.finish();
        let stderr_rendered = stderr_summary.render(None, 100).unwrap();
        assert!(
            stderr_rendered.contains("FAIL demo::unit test_bad [stderr:5-8]"),
            "{stderr_rendered}"
        );
        assert!(
            stderr_rendered.contains("TIMEOUT demo::unit test_hang [stderr:10]"),
            "{stderr_rendered}"
        );
        assert!(
            stderr_rendered.contains("stderr: 3 nextest pass/status line(s)"),
            "{stderr_rendered}"
        );
        assert_eq!(
            stderr_summary.headline().as_deref(),
            Some("2 failing test(s), first FAIL demo::unit test_bad")
        );

        let passing = "\
    Starting 3 tests across 1 binary
        PASS [   0.004s] demo::unit test_ok
        PASS [   0.005s] demo::unit test_bad
        PASS [   0.006s] demo::unit test_hang
------------
     Summary [   0.015s] 3 tests run: 3 passed, 0 skipped
";
        let fixed = parse("cargo nextest", passing);
        let delta = fixed.render(Some(("run-1", &summary)), 0).unwrap();
        assert!(delta.contains("Compared with run-1:"), "{delta}");
        assert!(delta.contains("- demo::unit test_bad "), "{delta}");
        assert!(delta.contains("- demo::unit test_hang "), "{delta}");
        assert!(
            delta.contains("Summary [   0.015s] 3 tests run: 3 passed, 0 skipped"),
            "{delta}"
        );
    }

    #[test]
    fn go_test_extracts_failure_diagnostics_and_compacts_many_passing_packages() {
        // Default non-verbose `go test ./...` prints diagnostic lines after `--- FAIL:`.
        let non_verbose = "\
--- FAIL: TestAdd (0.00s)
    math_test.go:18: got 3, want 4
FAIL
FAIL\texample.com/math\t0.004s
ok  \texample.com/util\t0.002s
";
        let summary = parse("go test", non_verbose);
        let rendered = summary.render(None, 1).unwrap();
        assert!(
            rendered.contains("1 test(s): TestAdd math_test.go:18: got 3, want 4 [stdout:1-2]"),
            "{rendered}"
        );
        assert!(
            rendered.contains("FAIL\texample.com/math\t0.004s"),
            "{rendered}"
        );
        assert!(
            rendered.contains("ok  \texample.com/util\t0.002s"),
            "{rendered}"
        );

        // Verbose `go test -v ./...` prints diagnostic lines between `=== RUN` and `--- FAIL:` (including subtests).
        let verbose = "\
=== RUN   TestParent
=== RUN   TestParent/sub
    parent_test.go:42: unexpected empty response
    --- FAIL: TestParent/sub (0.00s)
--- FAIL: TestParent (0.00s)
FAIL
FAIL\texample.com/api\t0.010s
";
        let verbose_summary = parse("go test", verbose);
        let verbose_rendered = verbose_summary.render(None, 1).unwrap();
        assert!(
            verbose_rendered.contains(
                "TestParent/sub parent_test.go:42: unexpected empty response [stdout:3-4]"
            ),
            "{verbose_rendered}"
        );

        // 150 passing/no-test packages never hit the 128-outcome cap and collapse to one range line.
        let mut many = String::new();
        for i in 1..=145 {
            many.push_str(&format!("ok  \texample.com/pkg{i}\t0.00{i}s\n"));
        }
        for i in 1..=5 {
            many.push_str(&format!("?\texample.com/empty{i}\t[no test files]\n"));
        }
        let many_summary = parse("go test", &many);
        let many_rendered = many_summary.render(None, 0).unwrap();
        assert!(
            many_rendered
                .contains("go test: 145 passed package(s), 5 without tests [stdout:1-150]"),
            "{many_rendered}"
        );
        assert!(many_rendered.len() < 150, "{many_rendered}");
    }

    #[test]
    fn pytest_verbose_failures_and_error_or_skipped_outcomes_are_captured() {
        let verbose_no_summary = "\
tests/test_a.py::test_ok PASSED [ 50%]
tests/test_a.py::test_bad FAILED [100%]
========================= 1 failed, 1 passed in 0.12s =========================
";
        let summary = parse("pytest", verbose_no_summary);
        let rendered = summary.render(None, 1).unwrap();
        assert!(
            rendered.contains("1 reported failing test(s)"),
            "{rendered}"
        );
        assert!(rendered.contains("tests/test_a.py::test_bad"), "{rendered}");

        // When both verbose FAILED and short-summary FAILED appear, they merge into one entry.
        let both = "\
tests/test_a.py::test_bad FAILED [100%]
FAILED tests/test_a.py::test_bad - AssertionError: assert 1 == 2
========================= 1 failed in 0.05s =========================
";
        let merged = parse("pytest", both);
        assert_eq!(merged.items.len(), 1);
        assert_eq!(merged.items[0].detail, "AssertionError: assert 1 == 2");

        // Error-only and skipped-only summary lines are captured.
        let skipped = "========================= 5 skipped in 0.08s =========================\n";
        let skipped_summary = parse("pytest", skipped);
        assert_eq!(skipped_summary.outcomes, ["5 skipped in 0.08s"]);
    }

    #[test]
    fn terraform_plan_summarizes_resource_changes_and_reruns() {
        let args = |line: &str| line.split(' ').map(OsString::from).collect::<Vec<_>>();
        assert_eq!(
            family(&args("terraform plan -out=tfplan")),
            "terraform plan"
        );
        assert_eq!(family(&args("tofu plan")), "terraform plan");

        let plan1 = "\
Terraform will perform the following actions:

  # aws_instance.web[0] will be created
  + resource \"aws_instance\" \"web\" {
      + ami           = \"ami-111\"
      + instance_type = \"t3.micro\"
    }

  # aws_security_group.api will be updated in-place
  ~ resource \"aws_security_group\" \"api\" {
      ~ description = \"old\" -> \"new\"
    }

  # aws_launch_template.worker must be replaced
-/+ resource \"aws_launch_template\" \"worker\" {
      ~ image_id = \"ami-1\" -> \"ami-2\" # forces replacement
    }

Plan: 2 to add, 1 to change, 1 to destroy.
";
        let summary = parse("terraform plan", plan1);
        let rendered = summary.render(None, 0).unwrap();
        assert!(rendered.contains("3 resource change(s)"), "{rendered}");
        assert!(
            rendered.contains("+ aws_instance.web[0] will be created [stdout:3-7]"),
            "{rendered}"
        );
        assert!(
            rendered.contains(
                "~ aws_security_group.api will be updated in-place (description) [stdout:9-12]"
            ),
            "{rendered}"
        );
        assert!(
            rendered.contains(
                "-/+ aws_launch_template.worker must be replaced (replace: image_id) [stdout:14-17]"
            ),
            "{rendered}"
        );
        assert!(
            rendered.contains("Plan: 2 to add, 1 to change, 1 to destroy."),
            "{rendered}"
        );
        assert_eq!(
            summary.headline().as_deref(),
            Some("Plan: 2 to add, 1 to change, 1 to destroy.")
        );

        // Rerun reports only the resource whose attribute changed.
        let plan2 = plan1.replace("\"t3.micro\"", "\"t3.small\"");
        let summary2 = parse("terraform plan", &plan2);
        let delta = summary2.render(Some(("run-1", &summary)), 0).unwrap();
        assert!(delta.contains("Compared with run-1:"), "{delta}");
        assert!(delta.contains("+ + aws_instance.web[0]"), "{delta}");
        assert!(!delta.contains("aws_security_group.api"), "{delta}");

        // A failing plan with no resource items returns None so error preview stays verbatim.
        let errored = parse(
            "terraform plan",
            "Error: Unsupported argument on main.tf line 12\n",
        );
        assert!(errored.render(None, 1).is_none());
    }

    #[test]
    fn rspec_parses_failures_groups_identical_errors_passes_and_diffs_reruns() {
        let args = |line: &str| line.split(' ').map(OsString::from).collect::<Vec<_>>();
        assert_eq!(family(&args("rspec spec/")), "rspec");
        assert_eq!(family(&args("bundle exec rspec spec/")), "rspec");
        assert_eq!(family(&args("bundle exec rspec -f doc")), "rspec");
        assert_eq!(family(&args("rspec --format json")), "other");
        assert_eq!(family(&args("rspec -fj")), "other");

        // Passing documentation-format run compacts dramatically to clean pass summary.
        let mut passing = String::new();
        for i in 1..=80 {
            passing.push_str(&format!(
                "OrderCalculator\n  handles billing scenario case #{i:02} with tax and discount\n"
            ));
        }
        passing.push_str(
            "\nFinished in 1.42 seconds (files took 0.65 seconds to load)\n80 examples, 0 failures\n",
        );
        let pass_summary = parse("rspec", &passing);
        let pass_rendered = pass_summary.render(None, 0).unwrap();
        assert!(
            pass_rendered.contains("0 reported failing test(s)\n80 examples, 0 failures\n"),
            "{pass_rendered}"
        );
        assert!(pass_rendered.len() * 40 < passing.len(), "{pass_rendered}");

        // Failing run with two identical failures (grouped!) plus one distinct failure.
        let run1 = "\
FF.F.....

Failures:

  1) Api#get returns 200
     Failure/Error: expect(status).to eq(200)

       expected: 200
            got: 500

       (compared using ==)
     # ./spec/api_spec.rb:14:in `block (3 levels) in <top (required)>'

  2) Api#post returns 200
     Failure/Error: expect(status).to eq(200)

       expected: 200
            got: 500

       (compared using ==)
     # ./spec/api_spec.rb:28:in `block (3 levels) in <top (required)>'

  3) UserMailer#welcome sends email
     Failure/Error: raise RuntimeError, \"SMTP refused\"

     RuntimeError:
       SMTP refused
     # ./app/mailers/user_mailer.rb:24:in `welcome'

Finished in 0.45 seconds (files took 0.31 seconds to load)
9 examples, 3 failures

Failed examples:

rspec ./spec/api_spec.rb:12 # Api#get returns 200
rspec ./spec/api_spec.rb:26 # Api#post returns 200
rspec ./spec/mailers/user_mailer_spec.rb:10 # UserMailer#welcome sends email
";
        let s1 = parse("rspec", run1);
        assert_eq!(s1.kind, "tests");
        assert_eq!(s1.items.len(), 3);
        let r1 = s1.render(None, 1).unwrap();
        assert!(r1.contains("3 reported failing test(s)"), "{r1}");
        assert!(
            r1.contains("2 test(s): ./spec/api_spec.rb:12 Api#get returns 200 Failure/Error: expect(status).to eq(200) expected: 200 got: 500 [stdout:5-12]"),
            "{r1}"
        );
        assert!(
            r1.contains("  ./spec/api_spec.rb:26 Api#post returns 200 [stdout:14]"),
            "{r1}"
        );
        assert!(
            r1.contains("1 test(s): ./spec/mailers/user_mailer_spec.rb:10 UserMailer#welcome sends email Failure/Error: raise RuntimeError, \"SMTP refused\" RuntimeError: SMTP refused [stdout:23-28]"),
            "{r1}"
        );
        assert!(r1.contains("9 examples, 3 failures"), "{r1}");
        assert!(r1.len() < run1.len(), "{r1}");

        // Rerun after fixing the two Api specs shows exact `Compared with run-1:` diff.
        let run2 = "\
..F......

Failures:

  1) UserMailer#welcome sends email
     Failure/Error: raise RuntimeError, \"SMTP refused\"

     RuntimeError:
       SMTP refused
     # ./app/mailers/user_mailer.rb:24:in `welcome'

Finished in 0.41 seconds (files took 0.30 seconds to load)
9 examples, 1 failure

Failed examples:

rspec ./spec/mailers/user_mailer_spec.rb:10 # UserMailer#welcome sends email
";
        let s2 = parse("rspec", run2);
        let delta = s2.render(Some(("run-1", &s1)), 1).unwrap();
        assert!(delta.contains("Compared with run-1:"), "{delta}");
        assert!(
            delta.contains("- ./spec/api_spec.rb:12 Api#get returns 200"),
            "{delta}"
        );
        assert!(
            delta.contains("- ./spec/api_spec.rb:26 Api#post returns 200"),
            "{delta}"
        );
        assert!(
            !delta.contains("+ ./spec/mailers/user_mailer_spec.rb:10"),
            "{delta}"
        );
        assert!(delta.contains("9 examples, 1 failure"), "{delta}");

        // Crash with no parsed examples returns None so error stays verbatim.
        let crashed = parse("rspec", "LoadError: cannot load such file -- missing\n");
        assert!(crashed.render(None, 1).is_none());
    }

    #[test]
    fn phpunit_paratest_and_pest_parse_pass_fail_and_rerun_diffs() {
        let args = |line: &str| line.split(' ').map(OsString::from).collect::<Vec<_>>();
        assert_eq!(family(&args("vendor/bin/phpunit")), "phpunit");
        assert_eq!(
            family(&args("./vendor/bin/paratest --processes=4")),
            "phpunit"
        );
        assert_eq!(family(&args("./vendor/bin/pest")), "phpunit");
        assert_eq!(family(&args("php artisan test")), "phpunit");
        assert_eq!(family(&args("phpunit --log-junit out.xml")), "other");
        assert_eq!(family(&args("phpunit --teamcity")), "other");

        // 1. Passing PHPUnit run with lots of progress dots.
        let mut ok_php = String::from("PHPUnit 11.4.3 by Sebastian Bergmann and contributors.\n\n");
        for i in 1..=20 {
            ok_php.push_str(&format!(
                "............................................................... {:>4} / 1260 ({:>3}%)\n",
                i * 63,
                i * 5
            ));
        }
        ok_php
            .push_str("\nTime: 00:02.110, Memory: 32.00 MB\n\nOK (1260 tests, 3410 assertions)\n");
        let ok_summary = parse("phpunit", &ok_php);
        let ok_rendered = ok_summary.render(None, 0).unwrap();
        assert!(
            ok_rendered.contains("0 reported failing test(s)\nOK (1260 tests, 3410 assertions)\n"),
            "{ok_rendered}"
        );
        assert!(ok_rendered.len() * 15 < ok_php.len(), "{ok_rendered}");

        // 2. Failing PHPUnit run with both error and failure sections + rerun diff.
        let php_fail = "\
PHPUnit 11.4.3 by Sebastian Bergmann and contributors.

Runtime:       PHP 8.3.12

..F..E...                                                           9 / 9 (100%)

Time: 00:00.142, Memory: 18.00 MB

There was 1 error:

1) Tests\\Unit\\OrderTest::testAppliesTax
RuntimeException: Tax rate missing

/app/src/Order.php:42
/app/tests/Unit/OrderTest.php:27

--

There was 1 failure:

1) Tests\\Unit\\CartTest::testComputesTotal
Failed asserting that 100 matches expected 110.

/app/tests/Unit/CartTest.php:19

ERRORS!
Tests: 9, Assertions: 14, Errors: 1, Failures: 1.
";
        let s1 = parse("phpunit", php_fail);
        assert_eq!(s1.items.len(), 2);
        let r1 = s1.render(None, 2).unwrap();
        assert!(r1.contains("2 reported failing test(s)"), "{r1}");
        assert!(
            r1.contains("Tests\\Unit\\OrderTest::testAppliesTax RuntimeException: Tax rate missing [stdout:11-15]"),
            "{r1}"
        );
        assert!(
            r1.contains("Tests\\Unit\\CartTest::testComputesTotal Failed asserting that 100 matches expected 110. [stdout:21-24]"),
            "{r1}"
        );
        assert!(
            r1.contains("ERRORS! Tests: 9, Assertions: 14, Errors: 1, Failures: 1."),
            "{r1}"
        );

        // Rerun after fixing OrderTest shows removal of OrderTest in `Compared with run-1:`.
        let php_fail2 = "\
PHPUnit 11.4.3 by Sebastian Bergmann and contributors.

There was 1 failure:

1) Tests\\Unit\\CartTest::testComputesTotal
Failed asserting that 100 matches expected 110.

/app/tests/Unit/CartTest.php:19

FAILURES!
Tests: 9, Assertions: 14, Failures: 1.
";
        let s2 = parse("phpunit", php_fail2);
        let delta = s2.render(Some(("run-1", &s1)), 1).unwrap();
        assert!(delta.contains("Compared with run-1:"), "{delta}");
        assert!(
            delta.contains("- Tests\\Unit\\OrderTest::testAppliesTax"),
            "{delta}"
        );
        assert!(
            !delta.contains("+ Tests\\Unit\\CartTest::testComputesTotal"),
            "{delta}"
        );
        assert!(
            delta.contains("FAILURES! Tests: 9, Assertions: 14, Failures: 1."),
            "{delta}"
        );

        // 3. Pest output with ANSI colors and snippet lines.
        let pest_raw = "\
   \x1b[32mPASS\x1b[0m  Tests\\Unit\\OrderTest
  ✓ calculates subtotal                                        0.01s

   \x1b[31mFAIL\x1b[0m  Tests\\Unit\\CartTest
  ⨯ computes total                                             0.03s
  ────────────────────────────────────────────────────────────────────
   \x1b[31mFAILED\x1b[0m  Tests\\Unit\\CartTest > computes total
  Failed asserting that 100 is identical to 110.

  at tests/Unit/CartTest.php:19
     18▕     expect($cart->total())->toBe(110);
  ➜  19▕     expect($cart->grandTotal())->toBe(110);

  Tests:    1 failed, 1 passed (4 assertions)
  Duration: 0.18s
";
        let pest_summary = parse("phpunit", pest_raw);
        let pest_rendered = pest_summary.render(None, 1).unwrap();
        assert!(
            pest_rendered.contains("1 reported failing test(s)"),
            "{pest_rendered}"
        );
        assert!(
            pest_rendered.contains("Tests\\Unit\\CartTest > computes total Failed asserting that 100 is identical to 110. [stdout:7-12]"),
            "{pest_rendered}"
        );
        assert!(
            pest_rendered.contains("Tests: 1 failed, 1 passed (4 assertions)"),
            "{pest_rendered}"
        );
    }

    #[test]
    fn whitespace_reindent_hunks_fold_safely_and_never_fold_semantic_edits() {
        // 1. Large pure-reindent hunk in Rust folds to 1 line while real logic hunk stays verbatim.
        let mut patch = String::from(concat!(
            "diff --git a/src/service.rs b/src/service.rs\n",
            "index 1111111..2222222 100644\n",
            "--- a/src/service.rs\n",
            "+++ b/src/service.rs\n",
            "@@ -10,42 +10,43 @@ fn reindented() {\n",
            "     // header\n",
        ));
        for i in 0..40 {
            patch.push_str(&format!("-  let v_{i} = compute(a,   b, {i});\n"));
        }
        for i in 0..40 {
            patch.push_str(&format!("+    let v_{i} = compute(a, b, {i});\n"));
        }
        patch.push_str("+\n"); // pure blank-line insertion inside non-indent-significant file
        patch.push_str("     // footer\n");
        patch.push_str(concat!(
            "@@ -100,5 +101,5 @@ fn real_logic() {\n",
            "     let a = 1;\n",
            "-    let b = a + 2;\n",
            "+    let b = a * 2;\n",
            "     b\n",
            " }\n",
        ));
        let summary = parse("git diff", &patch);
        let rendered = summary.render(None, 0).unwrap();
        assert!(
            rendered.contains(
                "@@ -10,42 +10,43 @@ fn reindented() { (whitespace/indent only, -40 +41 lines) [stdout:5-88]\n"
            ),
            "{rendered}"
        );
        assert!(
            rendered.contains("-    let b = a + 2;\n+    let b = a * 2;\n"),
            "{rendered}"
        );
        assert!(
            !rendered.contains("let v_0"),
            "folded reindent lines should not appear inline:\n{rendered}"
        );
        assert!(
            rendered.len() * 6 < patch.len(),
            "expected >83% reduction: {} vs {}\n{rendered}",
            rendered.len(),
            patch.len()
        );

        // 2. Zero-semantic-loss guards: MUST NOT fold non-whitespace change, string-literal
        //    whitespace change, moved statement across context, or EOF newline change.
        let semantic_cases = [
            (
                "string literal whitespace",
                concat!(
                    "diff --git a/src/msg.rs b/src/msg.rs\n",
                    "--- a/src/msg.rs\n+++ b/src/msg.rs\n",
                    "@@ -1,3 +1,3 @@\n",
                    " fn msg() {\n",
                    "-    let s = \"hello  world\";\n",
                    "+    let s = \"hello world\";\n",
                    " }\n",
                ),
                "-    let s = \"hello  world\";\n+    let s = \"hello world\";\n",
            ),
            (
                "moved line across context",
                concat!(
                    "diff --git a/src/flow.rs b/src/flow.rs\n",
                    "--- a/src/flow.rs\n+++ b/src/flow.rs\n",
                    "@@ -1,4 +1,4 @@\n",
                    "-    return early();\n",
                    "     side_effect();\n",
                    "+    return early();\n",
                    "     done();\n",
                ),
                "-    return early();\n",
            ),
            (
                "missing eof newline",
                concat!(
                    "diff --git a/src/eof.rs b/src/eof.rs\n",
                    "--- a/src/eof.rs\n+++ b/src/eof.rs\n",
                    "@@ -1,2 +1,2 @@\n",
                    " line1\n",
                    "-line2\n",
                    "\\ No newline at end of file\n",
                    "+line2\n",
                ),
                "\\ No newline at end of file\n",
            ),
        ];
        for (label, diff, expected) in semantic_cases {
            let s = parse("git diff", diff);
            let r = s.render(None, 0).unwrap();
            assert!(
                !r.contains("(whitespace/indent only"),
                "{label} MUST NOT fold:\n{r}"
            );
            assert!(r.contains(expected), "{label}:\n{r}");
        }

        // 3. Indentation-significant files (.py, .yml, .yaml, .mk, Makefile, .haml, .pug, .nim, .hs):
        //    NEVER fold leading-indent changes, ONLY fold trailing-whitespace-only changes.
        for (path, old_line, new_line) in [
            ("app/main.py", "  return x", "    return x"),
            ("deploy/ci.yml", "  run: test", "    run: test"),
            ("k8s/spec.yaml", "  replicas: 2", "    replicas: 2"),
            ("build/rules.mk", "\tcc main.c", "    cc main.c"),
            ("Makefile", "\t@echo hi", "  @echo hi"),
            ("views/index.haml", "  %p hi", "    %p hi"),
            ("views/home.pug", "  p hi", "    p hi"),
            ("src/calc.nim", "  echo x", "    echo x"),
            ("src/Lib.hs", "  where x = 1", "    where x = 1"),
        ] {
            let diff = format!(
                "diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -1,3 +1,3 @@\n ctx\n-{old_line}\n+{new_line}\n end\n"
            );
            let s = parse("git diff", &diff);
            let r = s.render(None, 0).unwrap();
            assert!(
                !r.contains("(whitespace/indent only"),
                "leading indent in {path} MUST NOT fold:\n{r}"
            );
            assert!(
                r.contains(&format!("-{old_line}\n+{new_line}\n")),
                "{path}:\n{r}"
            );
        }

        // Trailing-whitespace-only in Python/YAML IS safely folded!
        let py_trailing = concat!(
            "diff --git a/app/main.py b/app/main.py\n",
            "--- a/app/main.py\n+++ b/app/main.py\n",
            "@@ -1,5 +1,5 @@\n",
            " def run():\n",
            "-    x = 1   \n",
            "-    return x\t \n",
            "+    x = 1\n",
            "+    return x\n",
            " # end\n",
        );
        let py_sum = parse("git diff", py_trailing);
        let py_ren = py_sum.render(None, 0).unwrap();
        assert!(
            py_ren
                .contains("@@ -1,5 +1,5 @@ (whitespace/indent only, -2 +2 lines) [stdout:4-10]\n"),
            "{py_ren}"
        );
    }

    #[test]
    fn pure_renames_fold_to_one_line_while_edited_or_chmod_renames_stay_lossless() {
        let diff = concat!(
            "diff --git a/src/legacy/auth.rs b/src/core/auth.rs\n",
            "similarity index 100%\n",
            "rename from src/legacy/auth.rs\n",
            "rename to src/core/auth.rs\n",
            "diff --git a/src/legacy/util.rs b/src/core/util.rs\n",
            "similarity index 88%\n",
            "rename from src/legacy/util.rs\n",
            "rename to src/core/util.rs\n",
            "index 1111111..2222222 100644\n",
            "--- a/src/legacy/util.rs\n",
            "+++ b/src/core/util.rs\n",
            "@@ -1,3 +1,3 @@\n",
            " pub fn id() -> u32 {\n",
            "-    1\n",
            "+    2\n",
            " }\n",
            "diff --git a/bin/old.sh b/bin/new.sh\n",
            "old mode 100644\n",
            "new mode 100755\n",
            "similarity index 100%\n",
            "rename from bin/old.sh\n",
            "rename to bin/new.sh\n",
        );
        let summary = parse("git diff", diff);
        let compact = summary.render(None, 0).unwrap();
        assert!(
            compact.contains("rename src/legacy/auth.rs -> src/core/auth.rs (100%) [stdout:1-4]\n"),
            "{compact}"
        );
        assert!(
            compact.contains("=== src/core/util.rs (+1 -1) [stdout:5-16]\n")
                && compact.contains("rename from src/legacy/util.rs\nrename to src/core/util.rs\n")
                && compact.contains("-    1\n+    2\n"),
            "rename with content edits must preserve hunks:\n{compact}"
        );
        assert!(
            compact.contains("old mode 100644\nnew mode 100755\n")
                && compact.contains("rename from bin/old.sh\nrename to bin/new.sh\n"),
            "rename with mode change must preserve mode metadata:\n{compact}"
        );

        // Tier 2 hunk index ALSO uses the 1-line pure rename format!
        let tier2 = summary.render_diff_with(10, "", |_, _, _, _| None);
        assert!(
            tier2.contains("rename src/legacy/auth.rs -> src/core/auth.rs (100%) [stdout:1-4]\n"),
            "{tier2}"
        );
    }

    #[test]
    fn expanded_generated_paths_and_large_svgs_fold_while_small_svgs_stay_inline() {
        let mut diff = String::new();
        // Large exported SVG (>100 changed lines) folds to 1 line.
        diff.push_str(concat!(
            "diff --git a/docs/architecture.svg b/docs/architecture.svg\n",
            "index 111..222 100644\n--- a/docs/architecture.svg\n+++ b/docs/architecture.svg\n",
            "@@ -1,2 +1,122 @@\n",
            "-<rect id=\"old\"/>\n",
        ));
        for i in 0..120 {
            diff.push_str(&format!(
                "+<path id=\"p{i:03}\" d=\"M{i} 10 L{i} 90 C10 20 30 40 50 60\"/>\n"
            ));
        }
        // Small hand-edited SVG (<=100 changed lines) stays inline!
        diff.push_str(concat!(
            "diff --git a/assets/icon.svg b/assets/icon.svg\n",
            "index 333..444 100644\n--- a/assets/icon.svg\n+++ b/assets/icon.svg\n",
            "@@ -1,3 +1,3 @@\n",
            " <svg>\n",
            "-  <circle r=\"4\"/>\n",
            "+  <circle r=\"6\"/>\n",
            " </svg>\n",
        ));
        // Generated gRPC stub (`_pb2_grpc.py`, >25 lines) folds to 1 line.
        diff.push_str(concat!(
            "diff --git a/proto/api_pb2_grpc.py b/proto/api_pb2_grpc.py\n",
            "index 555..666 100644\n--- a/proto/api_pb2_grpc.py\n+++ b/proto/api_pb2_grpc.py\n",
            "@@ -1,1 +1,31 @@\n",
            " class ApiServicer(object):\n",
        ));
        for i in 0..30 {
            diff.push_str(&format!("+    # generated stub line {i:02}\n"));
        }
        // Real code file stays verbatim in Tier 1!
        diff.push_str(concat!(
            "diff --git a/src/main.rs b/src/main.rs\n",
            "index 777..888 100644\n--- a/src/main.rs\n+++ b/src/main.rs\n",
            "@@ -1,3 +1,3 @@\n",
            " fn main() {\n",
            "-    old();\n",
            "+    new();\n",
            " }\n",
        ));
        let summary = parse("git diff", &diff);
        let rendered = summary.render(None, 0).unwrap();
        assert!(
            rendered.contains("=== docs/architecture.svg (generated, +120 -1) [stdout:1-126]\n"),
            "{rendered}"
        );
        assert!(
            rendered.contains("=== proto/api_pb2_grpc.py (generated, +30 -0) [stdout:136-171]\n"),
            "{rendered}"
        );
        assert!(
            rendered.contains("=== assets/icon.svg (+1 -1) [stdout:127-135]\n")
                && rendered.contains("-  <circle r=\"4\"/>\n+  <circle r=\"6\"/>\n"),
            "small SVG must not fold:\n{rendered}"
        );
        assert!(
            rendered.contains("=== src/main.rs (+1 -1) [stdout:172-180]\n")
                && rendered.contains("-    old();\n+    new();\n"),
            "{rendered}"
        );
        assert!(
            rendered.len() * 10 < diff.len(),
            "expected >90% reduction: {} vs {}\n{rendered}",
            rendered.len(),
            diff.len()
        );
    }

    #[test]
    fn rich_terraform_and_opentofu_plan_preserves_forces_replacement_attrs_outputs_and_diagnostics()
    {
        let args = |line: &str| line.split(' ').map(OsString::from).collect::<Vec<_>>();
        assert_eq!(family(&args("terraform plan")), "terraform plan");
        assert_eq!(
            family(&args("tofu plan -var-file=prod.tfvars")),
            "terraform plan"
        );
        assert_eq!(family(&args("terraform plan -json")), "other");

        let mut raw = String::new();
        for i in 0..40 {
            raw.push_str(&format!(
                "aws_subnet.priv[{i}]: Refreshing state... [id=subnet-{i:04}]\n"
            ));
        }
        raw.push_str("data.aws_ami.ubuntu: Reading...\n");
        raw.push_str("data.aws_ami.ubuntu: Read complete after 1s [id=ami-0999]\n\n");
        raw.push_str(concat!(
            "Terraform will perform the following actions:\n\n",
            "  # aws_instance.web must be replaced\n",
            "-/+ resource \"aws_instance\" \"web\" {\n",
            "      ~ ami           = \"ami-old\" -> \"ami-new\" # forces replacement\n",
            "      ~ subnet_id     = \"subnet-1\" -> \"subnet-2\" # forces replacement\n",
            "      ~ root_block_device {\n",
            "          ~ volume_type = \"gp2\" -> \"gp3\" # forces replacement\n",
            "        }\n",
            "      ~ instance_type = \"t3.micro\" -> \"t3.small\"\n",
            "    }\n\n",
            "  # aws_launch_template.edge must be replaced\n",
            "+/- resource \"aws_launch_template\" \"edge\" {\n",
            "      ~ name = \"edge-v1\" -> \"edge-v2\" # forces replacement\n",
            "    }\n\n",
            "  # aws_security_group.api will be updated in-place\n",
            "  ~ resource \"aws_security_group\" \"api\" {\n",
            "        id          = \"sg-12345\"\n",
            "      ~ description = \"old\" -> \"new\"\n",
            "      ~ tags        = {\n",
            "          ~ \"Env\" = \"staging\" -> \"prod\"\n",
            "          + \"Team\" = \"core\"\n",
            "        }\n",
            "      + ingress {\n",
            "          + from_port = 443\n",
            "          + to_port   = 443\n",
            "        }\n",
            "      - egress {\n",
            "          - from_port = 80\n",
            "        }\n",
            "      ~ revoke_rules_on_delete = false -> true\n",
            "      ~ name_prefix            = \"a-\" -> \"b-\"\n",
            "    }\n\n",
            "  # aws_s3_bucket.old will be destroyed\n",
            "  - resource \"aws_s3_bucket\" \"old\" {\n",
            "      - bucket = \"legacy-bucket\" -> null\n",
            "    }\n\n",
            "  # data.aws_caller_identity.current will be read during apply\n",
            " <= data \"aws_caller_identity\" \"current\" {\n",
            "      + account_id = (known after apply)\n",
            "    }\n\n",
            "Plan: 2 to add, 1 to change, 3 to destroy.\n\n",
            "Changes to Outputs:\n",
            "  + endpoint = \"https://api.example.com\"\n",
            "  ~ url      = \"http://old\" -> \"https://new\"\n",
            "  - old_arn  = \"arn:aws:s3:::legacy-bucket\" -> null\n\n",
            "Warning: Value for undeclared variable \"legacy_flag\"\n",
        ));

        let stderr = concat!(
            "╷\n",
            "│ Warning: Argument is deprecated\n",
            "│\n",
            "│   with aws_s3_bucket.old,\n",
            "│   on main.tf line 42, in resource \"aws_s3_bucket\" \"old\":\n",
            "│   42:   acl = \"private\"\n",
            "╵\n",
        );

        let mut parser = Parser::new("terraform plan", None);
        for (i, line) in raw.split_inclusive('\n').enumerate() {
            parser.observe(line, i + 1);
        }
        for (i, line) in stderr.split_inclusive('\n').enumerate() {
            parser.observe_stderr(line, i + 1);
        }
        let summary = parser.finish();
        let rendered = summary.render(None, 0).unwrap();

        assert!(
            rendered.contains("Refreshed/read 42 resource(s) [stdout:1-42]\n"),
            "{rendered}"
        );
        assert!(rendered.contains("5 resource change(s)\n"), "{rendered}");
        assert!(
            rendered.contains(
                "-/+ aws_instance.web must be replaced (replace: ami, subnet_id, root_block_device.volume_type) [stdout:"
            ),
            "{rendered}"
        );
        assert!(
            rendered
                .contains("+/- aws_launch_template.edge must be replaced (replace: name) [stdout:"),
            "{rendered}"
        );
        // Up to 5 top-level changed attributes on `~` update (nested `"Env"`/`"Team"` excluded!), +1 more for the 6th.
        assert!(
            rendered.contains(
                "~ aws_security_group.api will be updated in-place (description, tags, ingress, egress, revoke_rules_on_delete, +1 more) [stdout:"
            ),
            "{rendered}"
        );
        assert!(
            rendered.contains("- aws_s3_bucket.old will be destroyed [stdout:"),
            "{rendered}"
        );
        assert!(
            rendered
                .contains("<= data.aws_caller_identity.current will be read during apply [stdout:"),
            "{rendered}"
        );
        assert!(
            rendered.contains("Changes to Outputs:\n")
                && rendered.contains("  + endpoint = \"https://api.example.com\" [stdout:")
                && rendered.contains("  ~ url      = \"http://old\" -> \"https://new\" [stdout:")
                && rendered
                    .contains("  - old_arn  = \"arn:aws:s3:::legacy-bucket\" -> null [stdout:"),
            "{rendered}"
        );
        assert!(
            rendered.contains("Warning: Value for undeclared variable \"legacy_flag\" [stdout:"),
            "{rendered}"
        );
        assert!(
            rendered.contains(
                "Warning: Argument is deprecated (with aws_s3_bucket.old, on main.tf line 42, in resource \"aws_s3_bucket\" \"old\") [stderr:1-7]"
            ),
            "{rendered}"
        );
        assert!(
            rendered.contains("Plan: 2 to add, 1 to change, 3 to destroy.\n"),
            "{rendered}"
        );
        assert!(
            rendered.len() * 3 < raw.len(),
            "expected strong plan compaction: {} vs {}\n{rendered}",
            rendered.len(),
            raw.len()
        );
    }

    #[test]
    fn terragrunt_plan_and_run_all_plan_use_rich_terraform_plan_summary() {
        let args = |line: &str| line.split(' ').map(OsString::from).collect::<Vec<_>>();
        for routed in [
            "terragrunt plan",
            "terragrunt plan -out=tfplan",
            "terragrunt run-all plan",
            "terragrunt run-all plan --terragrunt-non-interactive",
            "/usr/local/bin/terragrunt run-all plan --terragrunt-working-dir env/prod",
        ] {
            assert_eq!(family(&args(routed)), "terraform plan", "{routed}");
        }
        for skipped in [
            "terragrunt plan -json",
            "terragrunt plan --json",
            "terragrunt run-all plan -json",
            "terragrunt run-all plan --json",
            "terragrunt run-all plan -- -json",
            "terragrunt plan -h",
            "terragrunt plan --help",
            "terragrunt plan -version",
            "terragrunt plan --version",
            "terragrunt plan show",
            "terragrunt run-all plan show",
            "terragrunt show tfplan",
            "terragrunt apply",
            "terragrunt run-all apply",
            "terragrunt destroy",
        ] {
            assert_eq!(family(&args(skipped)), "other", "{skipped}");
        }

        let fam = family(&args(
            "terragrunt run-all plan --terragrunt-non-interactive",
        ));
        let mut raw = String::new();
        for i in 0..24 {
            raw.push_str(&format!(
                "module.vpc.aws_subnet.private[{i}]: Refreshing state... [id=subnet-{i:04}]\n"
            ));
        }
        raw.push_str(concat!(
            "  # aws_instance.api must be replaced\n",
            "-/+ resource \"aws_instance\" \"api\" {\n",
            "      ~ ami           = \"ami-01\" -> \"ami-02\" # forces replacement\n",
            "      ~ instance_type = \"t3.small\" -> \"t3.medium\"\n",
            "    }\n\n",
            "  # aws_s3_bucket.logs will be updated in-place\n",
            "  ~ resource \"aws_s3_bucket\" \"logs\" {\n",
            "      ~ tags = { \"Env\" = \"stage\" -> \"prod\" }\n",
            "    }\n\n",
            "Plan: 1 to add, 1 to change, 1 to destroy.\n",
            "Changes to Outputs:\n",
            "  ~ api_url = \"https://stage.example.com\" -> \"https://prod.example.com\"\n",
            "Plan: 0 to add, 0 to change, 0 to destroy.\n",
        ));
        let stderr = concat!(
            "╷\n",
            "│ Warning: Deprecated attribute\n",
            "│   on main.tf line 18, in resource \"aws_s3_bucket\" \"logs\":\n",
            "╵\n",
        );

        let mut parser = Parser::new(&fam, None);
        for (i, line) in raw.split_inclusive('\n').enumerate() {
            parser.observe(line, i + 1);
        }
        for (i, line) in stderr.split_inclusive('\n').enumerate() {
            parser.observe_stderr(line, i + 1);
        }
        let summary = parser.finish();
        let rendered = summary.render(None, 0).unwrap();
        assert!(
            rendered.contains("Refreshed/read 24 resource(s) [stdout:1-24]\n"),
            "{rendered}"
        );
        assert!(
            rendered.contains("-/+ aws_instance.api must be replaced (replace: ami) [stdout:"),
            "{rendered}"
        );
        assert!(
            rendered.contains("~ aws_s3_bucket.logs will be updated in-place (tags) [stdout:"),
            "{rendered}"
        );
        assert!(
            rendered.contains("Changes to Outputs:\n") && rendered.contains("api_url"),
            "{rendered}"
        );
        assert!(
            rendered.contains("Warning: Deprecated attribute (on main.tf line 18"),
            "{rendered}"
        );
        assert!(
            rendered.contains("Plan: 1 to add, 1 to change, 1 to destroy.\n"),
            "{rendered}"
        );
    }

    #[test]
    fn pulumi_preview_tree_diff_outputs_diagnostics_and_reruns() {
        let args = |line: &str| line.split(' ').map(OsString::from).collect::<Vec<_>>();
        assert_eq!(family(&args("pulumi preview")), "pulumi preview");
        assert_eq!(
            family(&args("pulumi preview --stack prod --diff")),
            "pulumi preview"
        );
        assert_eq!(family(&args("pulumi up --dry-run")), "pulumi preview");
        assert_eq!(
            family(&args("pulumi up --stack dev --dry-run=true")),
            "pulumi preview"
        );
        assert_eq!(family(&args("pulumi up")), "other");
        assert_eq!(family(&args("pulumi preview --json")), "other");
        assert_eq!(family(&args("pulumi preview -j")), "other");
        assert_eq!(family(&args("pulumi up --dry-run --json")), "other");

        // 1. Standard tree view with 80 unchanged resources + creates/updates/replaces/deletes.
        let mut tree = String::from(concat!(
            "Previewing update (prod)\n\n",
            "View in Browser (Ctrl+O): https://app.pulumi.com/org/app/prod/previews/12345\n\n",
            "     Type                         Name               Plan                Info\n",
            "     pulumi:pulumi:Stack          my-app-prod\n",
            " +   ├─ aws:ec2:Vpc               main-vpc           create\n",
            " ~   ├─ aws:s3:Bucket             assets-bucket      update              [diff: ~tags,+versioning]\n",
            " +-  ├─ aws:ec2:Instance          web-server         replace             [diff: ~ami]\n",
            " ++  ├─ aws:ec2:Instance          api-server         create-replacement\n",
            " --  ├─ aws:ec2:Instance          api-server-old     delete-original\n",
            " -   ├─ aws:rds:Instance          legacy-db          delete\n",
        ));
        for i in 0..80 {
            let connector = if i == 79 { "└─" } else { "├─" };
            tree.push_str(&format!(
                "     {connector} aws:iam:RolePolicy         worker-policy-{i:02}\n"
            ));
        }
        tree.push_str(concat!(
            "\nOutputs:\n",
            "  + vpcId       : \"vpc-0123456\"\n",
            "  ~ bucketArn   : \"arn:aws:s3:::old\" => \"arn:aws:s3:::new\"\n",
            "  - legacyDbUrl : \"postgres://old\"\n\n",
            "Diagnostics:\n",
            "  aws:ec2:Instance (web-server):\n",
            "    warning: ami-123 is deprecated\n\n",
            "Resources:\n",
            "    + 1 to create\n",
            "    ~ 1 to update\n",
            "    - 1 to delete\n",
            "    +-1 to replace\n",
            "    4 changes. 81 unchanged\n",
        ));

        let s1 = parse("pulumi preview", &tree);
        assert_eq!(s1.kind, "plan");
        assert_eq!(s1.items.len(), 6);
        let r1 = s1.render(None, 0).unwrap();
        assert!(r1.contains("Previewing update (prod)\n"), "{r1}");
        assert!(r1.contains("6 resource change(s)\n"), "{r1}");
        assert!(
            r1.contains("+ aws:ec2:Vpc main-vpc create [stdout:7-7]\n"),
            "{r1}"
        );
        assert!(
            r1.contains(
                "~ aws:s3:Bucket assets-bucket update [diff: ~tags,+versioning] [stdout:8-8]\n"
            ),
            "{r1}"
        );
        assert!(
            r1.contains("+- aws:ec2:Instance web-server replace [diff: ~ami] [stdout:9-9]\n"),
            "{r1}"
        );
        assert!(
            r1.contains("++ aws:ec2:Instance api-server create-replacement [stdout:10-10]\n"),
            "{r1}"
        );
        assert!(
            r1.contains("-- aws:ec2:Instance api-server-old delete-original [stdout:11-11]\n"),
            "{r1}"
        );
        assert!(
            r1.contains("- aws:rds:Instance legacy-db delete [stdout:12-12]\n"),
            "{r1}"
        );
        assert!(r1.contains("81 unchanged [stdout:6-92]\n"), "{r1}");
        assert!(!r1.contains("worker-policy-40"), "{r1}");
        assert!(
            r1.contains("Outputs:\n")
                && r1.contains("  + vpcId       : \"vpc-0123456\" [stdout:")
                && r1.contains(
                    "  ~ bucketArn   : \"arn:aws:s3:::old\" => \"arn:aws:s3:::new\" [stdout:"
                )
                && r1.contains("  - legacyDbUrl : \"postgres://old\" [stdout:"),
            "{r1}"
        );
        assert!(
            r1.contains(
                "Diagnostics:\n  aws:ec2:Instance (web-server): warning: ami-123 is deprecated [stdout:"
            ),
            "{r1}"
        );
        assert!(
            r1.contains(
                "Resources: + 1 to create, ~ 1 to update, - 1 to delete, +-1 to replace; 4 changes. 81 unchanged\n"
            ),
            "{r1}"
        );
        assert!(
            r1.len() * 5 < tree.len(),
            "expected >80% reduction: {} vs {}\n{r1}",
            r1.len(),
            tree.len()
        );

        // Rerun comparison: web-server replacement fixed & new cloudfront added.
        let tree2 = tree
            .replace(
                " +-  ├─ aws:ec2:Instance          web-server         replace             [diff: ~ami]\n",
                " +   ├─ aws:cloudfront:Distribution cdn              create\n",
            );
        let s2 = parse("pulumi preview", &tree2);
        let delta = s2.render(Some(("run-1", &s1)), 0).unwrap();
        assert!(delta.contains("Compared with run-1:\n"), "{delta}");
        assert!(
            delta.contains("+ + aws:cloudfront:Distribution cdn create [stdout:"),
            "{delta}"
        );
        assert!(
            delta.contains("- +- aws:ec2:Instance web-server replace [diff: ~ami] [prior stdout:"),
            "{delta}"
        );
        assert!(!delta.contains("main-vpc"), "{delta}");

        // 2. `pulumi preview --diff` detailed view extracts changed field names & collapses `(same)`.
        let diff_out = concat!(
            "Previewing update (staging):\n",
            "  pulumi:pulumi:Stack: (same)\n",
            "    [urn=urn:pulumi:staging::my-app::pulumi:pulumi:Stack::my-app-staging]\n",
            "    + aws:ec2/vpc:Vpc: (create)\n",
            "        [urn=urn:pulumi:staging::my-app::aws:ec2/vpc:Vpc::main-vpc]\n",
            "        cidrBlock: \"10.0.0.0/16\"\n",
            "    ~ aws:s3/bucket:Bucket: (update)\n",
            "        [id=assets-bucket-123]\n",
            "        [urn=urn:pulumi:staging::my-app::aws:s3/bucket:Bucket::assets-bucket]\n",
            "      ~ tags: {\n",
            "          + env: \"staging\"\n",
            "        }\n",
            "      + versioning: {\n",
            "            enabled: true\n",
            "        }\n",
            "    +-aws:ec2/instance:Instance: (replace)\n",
            "        [id=i-0123456]\n",
            "        [urn=urn:pulumi:staging::my-app::aws:ec2/instance:Instance::web-server]\n",
            "      ~ ami: \"ami-old\" => \"ami-new\"\n",
            "      ~ instanceType: \"t3.micro\" => \"t3.small\"\n",
            "    aws:iam/role:Role: (same)\n",
            "        [id=app-role-111]\n",
            "        [urn=urn:pulumi:staging::my-app::aws:iam/role:Role::app-role]\n",
            "    --outputs:--\n",
            "      + vpcId: output<string>\n",
            "Resources:\n",
            "    + 1 to create\n",
            "    ~ 1 to update\n",
            "    +-1 to replace\n",
            "    3 changes. 2 unchanged\n",
        );
        let mut p = Parser::new("pulumi preview", None);
        for (i, line) in diff_out.split_inclusive('\n').enumerate() {
            p.observe(line, i + 1);
        }
        p.observe_stderr("warning: stack config key 'oldKey' is unused\n", 1);
        let ds = p.finish();
        let dr = ds.render(None, 0).unwrap();
        assert!(dr.contains("Previewing update (staging)\n"), "{dr}");
        assert!(
            dr.contains("+ aws:ec2/vpc:Vpc main-vpc create [stdout:4-6]\n"),
            "{dr}"
        );
        assert!(
            dr.contains(
                "~ aws:s3/bucket:Bucket assets-bucket update (tags, versioning) [stdout:7-15]\n"
            ),
            "{dr}"
        );
        assert!(
            dr.contains(
                "+- aws:ec2/instance:Instance web-server replace (ami, instanceType) [stdout:16-20]\n"
            ),
            "{dr}"
        );
        assert!(dr.contains("2 unchanged [stdout:2-23]\n"), "{dr}");
        assert!(
            dr.contains("Outputs:\n  + vpcId: output<string> [stdout:25]\n"),
            "{dr}"
        );
        assert!(
            dr.contains("warning: stack config key 'oldKey' is unused [stderr:1]\n"),
            "{dr}"
        );

        // Failing preview with no resource changes returns None so error stays verbatim.
        let crashed = parse("pulumi preview", "error: no stack selected\n");
        assert!(crashed.render(None, 255).is_none());
    }

    #[test]
    fn xcodebuild_failing_build_preserves_all_errors_and_collapses_noise() {
        let mut stdout = String::from(concat!(
            "Command line invocation:\n",
            "    /Applications/Xcode.app/Contents/Developer/usr/bin/xcodebuild -scheme MyApp -destination \"platform=iOS Simulator,name=iPhone 16\" build\n",
            "\n",
            "note: Using new build system\n",
            "note: Planning\n",
            "note: Build preparation complete\n",
            "note: Building targets in dependency order\n",
        ));
        for i in 1..=80 {
            let _ = writeln!(
                stdout,
                "CompileSwift normal arm64 /Users/dev/App/Sources/Module{i}.swift (in target 'MyApp' from project 'MyApp')"
            );
            let _ = writeln!(
                stdout,
                "    cd /Users/dev/App && /Applications/Xcode.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/bin/swift-frontend -c /Users/dev/App/Sources/Module{i}.swift -target arm64-apple-ios17.0-simulator"
            );
            let _ = writeln!(
                stdout,
                "SwiftEmitModule normal arm64 Emitting\\ module\\ for\\ Module{i} (in target 'MyApp' from project 'MyApp')"
            );
        }
        stdout.push_str(concat!(
            "ProcessInfoPlistFile /Users/dev/DerivedData/Build/Products/Debug/MyApp.app/Info.plist /Users/dev/App/Info.plist (in target 'MyApp' from project 'MyApp')\n",
            "CopySwiftLibs /Users/dev/DerivedData/Build/Products/Debug/MyApp.app (in target 'MyApp' from project 'MyApp')\n",
            "Ld /Users/dev/DerivedData/Build/Products/Debug/MyApp.app/MyApp normal (in target 'MyApp' from project 'MyApp')\n",
            "/Users/dev/App/Sources/Auth.swift:42:10: error: cannot find 'tokenStore' in scope\n",
            "let token = tokenStore.read()\n",
            "            ^~~~~~~~~~\n",
            "/Users/dev/App/Sources/Bridge.h:3:10: fatal error: 'MissingSDK.h' file not found\n",
            "#include \"MissingSDK.h\"\n",
            "         ^~~~~~~~~~~~~~\n",
            "/Users/dev/App/Sources/View.swift:12:5: warning: initialization of immutable value 'unused' was never used\n",
            "Undefined symbols for architecture arm64:\n",
            "  \"_OBJC_CLASS_$_KeychainHelper\", referenced from:\n",
            "      objc-class-ref in Auth.o\n",
            "ld: symbol(s) not found for architecture arm64\n",
            "clang: error: linker command failed with exit code 1 (use -v to see invocation)\n",
            "The following build commands failed:\n",
            "\tSwiftCompile normal arm64 Compiling\\ Auth.swift /Users/dev/App/Sources/Auth.swift (in target 'MyApp' from project 'MyApp')\n",
            "\tLd /Users/dev/DerivedData/Build/Products/Debug/MyApp.app/MyApp normal (in target 'MyApp' from project 'MyApp')\n",
            "(2 failures)\n",
            "\n",
            "** BUILD FAILED **\n",
        ));
        let stderr = "\x1b[31mld: error: Undefined symbol: _legacy_init\x1b[0m\n";
        let stdout_lines: Vec<&str> = stdout.lines().collect();

        let mut p = Parser::new("xcodebuild", None);
        for (i, line) in stdout.split_inclusive('\n').enumerate() {
            p.observe(line, i + 1);
        }
        for (i, line) in stderr.split_inclusive('\n').enumerate() {
            p.observe_stderr(line, i + 1);
        }
        let summary = p.finish();
        let report = summary
            .render(None, 65)
            .expect("failing xcodebuild summary");
        let raw_bytes = stdout.len() + stderr.len();
        let pct = (raw_bytes.saturating_sub(report.len()) as f64 / raw_bytes as f64) * 100.0;
        println!(
            "xcodebuild failing: {} B -> {} B (-{pct:.1}%)",
            raw_bytes,
            report.len()
        );

        // 100% of compiler, fatal, and linker errors preserved with exact line pointers.
        assert_eq!(summary.items.len(), 6, "items: {:?}", summary.items);
        let auth_line = stdout_lines
            .iter()
            .position(|l| l.contains("Auth.swift:42:10: error:"))
            .unwrap()
            + 1;
        let bridge_line = stdout_lines
            .iter()
            .position(|l| l.contains("Bridge.h:3:10: fatal error:"))
            .unwrap()
            + 1;
        let undef_line = stdout_lines
            .iter()
            .position(|l| l.starts_with("Undefined symbols for architecture arm64:"))
            .unwrap()
            + 1;
        let ld_sym_line = undef_line + 3;
        let clang_line = undef_line + 4;
        let failed_cmds_start = clang_line + 1;
        let failed_cmds_end = failed_cmds_start + 3;
        let banner_line = stdout_lines.len();

        assert!(
            report.contains(&format!(
                "/Users/dev/App/Sources/Auth.swift:42:10 error: cannot find 'tokenStore' in scope [stdout:{auth_line}-{}]",
                auth_line + 2
            )),
            "{report}"
        );
        assert!(
            report.contains(&format!(
                "/Users/dev/App/Sources/Bridge.h:3:10 fatal error: 'MissingSDK.h' file not found [stdout:{bridge_line}-{}]",
                bridge_line + 2
            )),
            "{report}"
        );
        assert!(
            report.contains(&format!(
                "Undefined symbols for architecture arm64: \"_OBJC_CLASS_$_KeychainHelper\", referenced from: objc-class-ref in Auth.o [stdout:{undef_line}-{}]",
                undef_line + 2
            )),
            "{report}"
        );
        assert!(
            report.contains(&format!(
                "ld: symbol(s) not found for architecture arm64 [stdout:{ld_sym_line}-{ld_sym_line}]"
            )),
            "{report}"
        );
        assert!(
            report.contains(&format!(
                "clang: error: linker command failed with exit code 1 (use -v to see invocation) [stdout:{clang_line}-{clang_line}]"
            )),
            "{report}"
        );
        assert!(
            report.contains("ld: error: Undefined symbol: _legacy_init [stderr:1-1]"),
            "{report}"
        );
        assert!(
            report.contains(&format!(
                "The following build commands failed: [stdout:{failed_cmds_start}-{failed_cmds_end}]"
            )),
            "{report}"
        );
        assert!(
            report.contains("SwiftCompile normal arm64 Compiling\\ Auth.swift"),
            "{report}"
        );
        assert!(
            report.contains(&format!(
                "** BUILD FAILED ** [stdout:{banner_line}-{banner_line}]"
            )),
            "{report}"
        );
        // Noisy CompileSwift/SwiftEmitModule/CopySwiftLibs/ProcessInfoPlistFile lines collapsed.
        assert!(!report.contains("Module1.swift"), "{report}");
        assert!(!report.contains("CopySwiftLibs"), "{report}");
        assert!(!report.contains("ProcessInfoPlistFile"), "{report}");
        assert!(!report.contains("note: Using new build system"), "{report}");
        assert!(
            report.len() * 10 < raw_bytes,
            "expected >90% reduction: {} vs {}\n{report}",
            report.len(),
            raw_bytes
        );

        // Fail-closed: nonzero exit with zero parsed errors and zero failed commands returns None.
        let unexplained = parse(
            "xcodebuild",
            "note: Using new build system\n** BUILD FAILED **\n",
        );
        assert!(unexplained.render(None, 65).is_none());
    }

    #[test]
    fn xcodebuild_passing_build_collapses_cleanly_with_byte_reduction() {
        let argv =
            |s: &str| -> Vec<OsString> { s.split_whitespace().map(OsString::from).collect() };
        assert_eq!(
            family(&argv("xcodebuild -scheme MyApp build")),
            "xcodebuild"
        );
        assert_eq!(
            family(&argv("xcodebuild -workspace App.xcworkspace test")),
            "xcodebuild"
        );
        assert_eq!(
            family(&argv("xcodebuild -project App.xcodeproj archive")),
            "xcodebuild"
        );
        assert_eq!(family(&argv("xcodebuild -list -json")), "other");
        assert_eq!(
            family(&argv("xcodebuild -showBuildSettings -scheme MyApp")),
            "other"
        );
        assert_eq!(family(&argv("xcodebuild -version")), "other");

        let mut stdout = String::from(concat!(
            "Command line invocation:\n",
            "    /Applications/Xcode.app/Contents/Developer/usr/bin/xcodebuild -scheme MyApp build\n",
            "note: Using new build system\n",
            "note: Planning\n",
            "note: Build preparation complete\n",
        ));
        for i in 1..=120 {
            let _ = writeln!(
                stdout,
                "SwiftCompile normal arm64 Compiling\\ File{i}.swift /Users/dev/App/Sources/File{i}.swift (in target 'MyApp' from project 'MyApp')"
            );
            let _ = writeln!(
                stdout,
                "SwiftEmitModule normal arm64 Emitting\\ module\\ for\\ File{i} (in target 'MyApp' from project 'MyApp')"
            );
        }
        stdout.push_str(concat!(
            "ProcessInfoPlistFile /Users/dev/DerivedData/MyApp.app/Info.plist /Users/dev/App/Info.plist\n",
            "Ld /Users/dev/DerivedData/MyApp.app/MyApp normal\n",
            "CopySwiftLibs /Users/dev/DerivedData/MyApp.app\n",
            "** BUILD SUCCEEDED **\n",
        ));
        let total_lines = stdout.lines().count();
        let summary = parse("xcodebuild", &stdout);
        let report = summary.render(None, 0).expect("passing xcodebuild summary");
        let pct = (stdout.len().saturating_sub(report.len()) as f64 / stdout.len() as f64) * 100.0;
        println!(
            "xcodebuild passing: {} B -> {} B (-{pct:.1}%)",
            stdout.len(),
            report.len()
        );

        assert!(
            report.contains(&format!(
                "** BUILD SUCCEEDED ** [stdout:{total_lines}-{total_lines}]\n"
            )),
            "{report}"
        );
        assert!(
            report.contains(&format!(
                "Collapsed {} build line(s) [stdout:1-{}]\n",
                total_lines - 1,
                total_lines - 1
            )),
            "{report}"
        );
        assert!(
            report.len() * 50 < stdout.len(),
            "expected >98% reduction on clean build: {} vs {}\n{report}",
            report.len(),
            stdout.len()
        );
        // Zero-alloc ANSI fast path sanity check.
        assert!(matches!(
            strip_ansi_cow("** BUILD SUCCEEDED **"),
            std::borrow::Cow::Borrowed("** BUILD SUCCEEDED **")
        ));
        // Clean output without a `** ... SUCCEEDED **` banner fails closed.
        let truncated = parse(
            "xcodebuild",
            "note: Using new build system\nCompileSwift normal arm64 a.swift\n",
        );
        assert!(truncated.render(None, 0).is_none());
    }

    #[test]
    fn xcodebuild_linker_blocks_duplicate_symbols_and_codesign_paths() {
        let log = concat!(
            "Undefined symbols for architecture arm64:\n",
            "  \"_sym_one\", referenced from:\n",
            "      _callA in A.o\n",
            "      _callB in B.o\n",
            "      _callC in C.o\n",
            "      _callD in D.o\n",
            "      _callE in E.o\n",
            "  \"_sym_two\", referenced from:\n",
            "      _callF in F.o\n",
            "  \"_sym_three\", referenced from:\n",
            "      _callG in G.o\n",
            "  \"_sym_four\", referenced from:\n",
            "      _callH in H.o\n",
            "ld: duplicate symbols\n",
            "  _sharedHelper in Foo.o\n",
            "  _sharedHelper in Bar.o\n",
            "/Users/dev/DerivedData/Build/Products/Debug/MyApp.app: errSecInternalComponent\n",
            "/Users/dev/DerivedData/Build/Products/Debug/MyApp.app: resource fork, Finder information, or similar detritus not allowed\n",
            "/Users/dev/DerivedData/Build/Products/Debug/MyApp.app/Contents/MacOS/MyApp: code object is not signed at all\n",
            "/Users/dev/App/Localizable.xcstrings: error: invalid catalog format\n",
            "** BUILD FAILED **\n",
        );
        let summary = parse("xcodebuild", log);
        let report = summary.render(None, 65).expect("xcodebuild failure report");

        // All 4 distinct undefined symbols are preserved despite 5 `referenced from:` lines on `_sym_one`,
        // and the omitted indented lines are explicitly reported.
        assert!(
            report.contains("\"_sym_one\", referenced from:"),
            "{report}"
        );
        assert!(
            report.contains("\"_sym_two\", referenced from:"),
            "{report}"
        );
        assert!(
            report.contains("\"_sym_three\", referenced from:"),
            "{report}"
        );
        assert!(
            report.contains("\"_sym_four\", referenced from:"),
            "{report}"
        );
        assert!(report.contains("(+4 more line(s))"), "{report}");
        assert!(report.contains("[stdout:1-13]"), "{report}");

        // `ld: duplicate symbols` (without trailing colon) attaches its indented symbol block.
        assert!(
            report.contains(
                "ld: duplicate symbols _sharedHelper in Foo.o _sharedHelper in Bar.o [stdout:14-16]"
            ),
            "{report}"
        );

        // Bundle/path-prefixed codesign errors and extended Apple resource paths are pinned.
        assert!(
            report.contains(
                "/Users/dev/DerivedData/Build/Products/Debug/MyApp.app: errSecInternalComponent [stdout:17-17]"
            ),
            "{report}"
        );
        assert!(
            report.contains(
                "resource fork, Finder information, or similar detritus not allowed [stdout:18-18]"
            ),
            "{report}"
        );
        assert!(
            report.contains("code object is not signed at all [stdout:19-19]"),
            "{report}"
        );
        assert!(
            report.contains(
                "/Users/dev/App/Localizable.xcstrings error: invalid catalog format [stdout:20-20]"
            ),
            "{report}"
        );
    }

    #[test]
    fn xcodebuild_swift_fatal_error_testing_failed_multiline_error_and_dry_run_exclusion() {
        let argv =
            |s: &str| -> Vec<OsString> { s.split_whitespace().map(OsString::from).collect() };
        assert_eq!(
            family(&argv("xcodebuild -scheme MyApp -dry-run build")),
            "other"
        );
        assert_eq!(family(&argv("xcodebuild -scheme MyApp -n build")), "other");
        assert_eq!(
            family(&argv(
                "xcodebuild -scheme MyApp -showBuildTimingSummary build"
            )),
            "other"
        );

        let log = concat!(
            "MyApp/Auth.swift:12: Fatal error: Unexpectedly found nil while unwrapping an Optional value\n",
            "xcodebuild: error: Unable to find a destination matching the provided destination specifier:\n",
            "\t\t{ platform:iOS Simulator, OS:18.0, name:iPhone 16 Pro }\n",
            "\n",
            "\tThe requested device could not be found because no available devices matched the request.\n",
            "Testing failed:\n",
            "\tMyAppTests-Runner.app (12345) encountered an error (Early unexpected exit)\n",
            "\tTest target MyAppTests encountered an error (Early unexpected exit)\n",
            "\n",
            "** TEST FAILED **\n",
        );
        let summary = parse("xcodebuild", log);
        let report = summary.render(None, 65).expect("xcodebuild test failure");
        assert!(
            report.contains(
                "MyApp/Auth.swift:12 Fatal error: Unexpectedly found nil while unwrapping an Optional value [stdout:1-1]"
            ),
            "{report}"
        );
        assert!(
            report.contains(
                "xcodebuild: error: Unable to find a destination matching the provided destination specifier: { platform:iOS Simulator, OS:18.0, name:iPhone 16 Pro } The requested device could not be found because no available devices matched the request. [stdout:2-5]"
            ),
            "{report}"
        );
        assert!(report.contains("Testing failed: [stdout:6-8]"), "{report}");
        assert!(
            report.contains(
                "  MyAppTests-Runner.app (12345) encountered an error (Early unexpected exit)"
            ),
            "{report}"
        );
        assert!(
            report.contains("** TEST FAILED ** [stdout:10-10]"),
            "{report}"
        );

        // Runner crash with zero parsed `items` still renders `Testing failed:` (does not fail closed).
        let crash_only = concat!(
            "Testing failed:\n",
            "\tMyAppTests-Runner.app (999) encountered an error (Early unexpected exit)\n",
            "** TEST FAILED **\n",
        );
        let crash_summary = parse("xcodebuild", crash_only);
        let crash_report = crash_summary
            .render(None, 65)
            .expect("runner crash summary");
        assert!(
            crash_report.contains("Testing failed: [stdout:1-2]"),
            "{crash_report}"
        );
        assert!(
            crash_report.contains("Early unexpected exit"),
            "{crash_report}"
        );
    }

    #[test]
    fn xcodebuild_full_path_ld_blank_testing_failed_and_located_note_codesign() {
        let log = concat!(
            "/Applications/Xcode.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/bin/ld: Undefined symbols:\n",
            "  _missing_helper, referenced from:\n",
            "      _main in App.o\n",
            "/Applications/Xcode.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/bin/ld: Duplicate symbols for architecture arm64:\n",
            "  _dup_sym in Foo.o\n",
            "  _dup_sym in Bar.o\n",
            "/Users/dev/App/Foo.swift:12:5: note: see ': errSecInternalComponent' for details\n",
            "/Users/dev/App/Foo.swift:14:5: error: signing check failed\n",
            "/Users/dev/App/Foo.swift:15:5: note: expected ': code object is not signed' hint\n",
            "Testing failed:\n",
            "\tTargetA:\n",
            "\t\tTargetA crashed\n",
            "\n",
            "\tTargetB:\n",
            "\t\tTargetB crashed\n",
            "\n",
            "** TEST FAILED **\n",
        );
        let summary = parse("xcodebuild", log);
        let report = summary.render(None, 65).expect("xcodebuild q11 report");

        // Full-path `.../ld: Undefined symbols:` & `Duplicate symbols` preserve indented symbols.
        assert!(
            report.contains(
                "ld: Undefined symbols: _missing_helper, referenced from: _main in App.o [stdout:1-3]"
            ),
            "{report}"
        );
        assert!(
            report.contains(
                "ld: Duplicate symbols for architecture arm64: _dup_sym in Foo.o _dup_sym in Bar.o [stdout:4-6]"
            ),
            "{report}"
        );
        // Located compiler `note:` mentioning codesign markers is NOT falsely promoted to an error.
        assert_eq!(summary.items.len(), 3, "items: {:?}", summary.items);
        assert!(
            !report.contains("errSecInternalComponent"),
            "located note should not be promoted:\n{report}"
        );
        assert!(
            report
                .contains("/Users/dev/App/Foo.swift:14:5 error: signing check failed [stdout:8-9]"),
            "{report}"
        );
        // `Testing failed:` survives interior blank lines and omits trailing blank line before banner.
        assert!(
            report.contains("Testing failed: [stdout:10-15]"),
            "{report}"
        );
        assert!(report.contains("  TargetA:"), "{report}");
        assert!(report.contains("  TargetA crashed"), "{report}");
        assert!(report.contains("  TargetB:"), "{report}");
        assert!(report.contains("  TargetB crashed"), "{report}");
        assert!(
            report.contains("** TEST FAILED ** [stdout:17-17]"),
            "{report}"
        );
    }

    #[test]
    fn empty_items_test_rerun_omits_indexed_items_unchanged_and_diff_honors_budget() {
        let passing = parse(
            "cargo test",
            "running 2 tests\ntest a ... ok\ntest b ... ok\ntest result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n",
        );
        let prior_compile_err = Summary {
            kind: "tests".to_owned(),
            ..Summary::default()
        };
        let rendered = passing
            .render(Some(("run-prev", &prior_compile_err)), 0)
            .expect("passing summary");
        assert!(
            !rendered.contains("Indexed items unchanged"),
            "empty-items test rerun should not say Indexed items unchanged:\n{rendered}"
        );
        assert!(!rendered.contains("Compared with run-prev:"), "{rendered}");

        // Diff compact tier scales with `diff_budget` (respecting `--max-bytes` and adaptive budget).
        let mut big_show = String::from(
            "commit abcdef1234567890abcdef1234567890abcdef12\nAuthor: Dev <d@example.com>\nDate: Mon Jan 1 00:00:00 2026 +0000\n\n    demo\n\ndiff --git a/src/lib.rs b/src/lib.rs\nindex 1111111..2222222 100644\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,4 +1,90 @@\n",
        );
        for i in 0..85 {
            big_show.push_str(&format!(
                "+pub fn helper_{i:02}(value: usize) -> usize {{ value + {i} }}\n"
            ));
        }
        let show_summary = parse("git show", &big_show);
        let tight = show_summary
            .render_with_budget(None, 0, 4096)
            .expect("tight diff");
        let wide = show_summary
            .render_with_budget(None, 0, 8192)
            .expect("wide diff");
        assert!(
            !tight.contains("+pub fn helper_84("),
            "4096 budget should fall back to hunk index:\n{tight}"
        );
        assert!(
            wide.contains("+pub fn helper_84("),
            "8192 budget should keep compact diff inline:\n{wide}"
        );
    }

    #[test]
    fn bazel_minitest_zig_and_mocha_families_parser_and_rerun_diffs() {
        let args = |s: &str| -> Vec<OsString> { s.split(' ').map(OsString::from).collect() };

        // 1. Family classification & machine-format bypasses.
        assert_eq!(family(&args("bazel test //...")), "bazel test");
        assert_eq!(
            family(&args("bazel test --test_output=errors //pkg:all")),
            "bazel test"
        );
        assert_eq!(family(&args("bazel --batch test //...")), "bazel test");
        assert_eq!(
            family(&args("bazel test --test_output=streamed //...")),
            "other"
        );
        assert_eq!(family(&args("bazel build //...")), "other");

        assert_eq!(family(&args("rails test")), "minitest");
        assert_eq!(
            family(&args("bin/rails test -v test/order_test.rb")),
            "minitest"
        );
        assert_eq!(family(&args("bundle exec rails test")), "minitest");
        assert_eq!(family(&args("rake test")), "minitest");
        assert_eq!(family(&args("bundle exec rake test")), "minitest");
        assert_eq!(family(&args("ruby -Itest test/order_test.rb")), "minitest");
        assert_eq!(family(&args("rails test --help")), "other");

        assert_eq!(family(&args("zig test src/tax.zig")), "zig test");
        assert_eq!(family(&args("zig build test")), "zig test");
        assert_eq!(family(&args("zig build test --summary all")), "zig test");
        assert_eq!(family(&args("zig build")), "other");
        assert_eq!(family(&args("zig test --listen=- src/tax.zig")), "other");

        assert_eq!(family(&args("mocha")), "mocha");
        assert_eq!(family(&args("npx mocha test/")), "mocha");
        assert_eq!(family(&args("pnpm exec mocha -R spec test/")), "mocha");
        assert_eq!(family(&args("yarn mocha --reporter=dot test/")), "mocha");
        assert_eq!(family(&args("./node_modules/.bin/mocha test/")), "mocha");
        assert_eq!(family(&args("mocha -R json")), "other");
        assert_eq!(family(&args("mocha --reporter=xunit")), "other");
        assert_eq!(family(&args("mocha --watch")), "other");

        // 2. Parser + rerun diff across failing -> fixed runs for Mocha.
        let mocha_fail = "\
  OrderService
    ✓ computes subtotal (4ms)
    1) applies VAT to EU orders

  1 passing (12ms)
  1 failing

  1) OrderService
       applies VAT to EU orders:
     AssertionError: expected 100 to equal 120
      at Context.<anonymous> (test/orders.test.js:42:14)
";
        let mocha_pass = "\
  OrderService
    ✓ computes subtotal (4ms)
    ✓ applies VAT to EU orders (2ms)

  2 passing (10ms)
";
        let s1 = parse("mocha", mocha_fail);
        assert_eq!(s1.kind, "tests");
        assert_eq!(s1.items.len(), 1);
        let r1 = s1.render(None, 1).expect("mocha failure summary");
        assert!(
            r1.contains("OrderService > applies VAT to EU orders"),
            "{r1}"
        );
        assert!(r1.contains("test/orders.test.js:42:14"), "{r1}");

        let s2 = parse("mocha", mocha_pass);
        let r2 = s2
            .render(Some(("run-prev", &s1)), 0)
            .expect("mocha rerun diff");
        assert!(r2.contains("Compared with run-prev:"), "{r2}");
        assert!(
            r2.contains("- OrderService > applies VAT to EU orders"),
            "{r2}"
        );
        assert!(r2.contains("2 passing (10ms)"), "{r2}");

        // 3. Stderr-driven Zig test through Parser (`observe_stderr`).
        let mut zig_parser = Parser::new("zig test", None);
        let zig_err = "\
1/2 test.ok...OK
2/2 test.calculate_vat...FAIL (TestExpectedEqual)
/workspace/src/tax.zig:42:5: 0x104a2b3c in calculateVat (test)
    return error.TestExpectedEqual;
1 passed; 0 skipped; 1 failed.
";
        for (idx, line) in zig_err.lines().enumerate() {
            zig_parser.observe_stderr(line, idx + 1);
        }
        let zig_summary = zig_parser.finish();
        assert_eq!(zig_summary.kind, "tests");
        assert_eq!(zig_summary.items.len(), 1);
        assert!(zig_summary.items[0].stderr);
        let zig_rendered = zig_summary.render(None, 1).expect("zig summary");
        assert!(
            zig_rendered.contains("test.calculate_vat"),
            "{zig_rendered}"
        );
        assert!(zig_rendered.contains("[stderr:2-4]"), "{zig_rendered}");
    }

    #[test]
    fn wave27_security_linters_and_cloud_views_report_compactor_labels_and_route_cleanly() {
        let args = |s: &str| -> Vec<OsString> { s.split(' ').map(OsString::from).collect() };

        // 1. Display-oriented security linters and cloud views return exact labels.
        for (words, expected) in [
            (&["oxlint"][..], "lint"),
            (&["oxlint", "src/"][..], "lint"),
            (&["npx", "oxlint", "src/"][..], "lint"),
            (&["trivy", "fs", "."][..], "lint"),
            (&["trivy", "config", "."][..], "lint"),
            (
                &["trivy", "repo", "https://github.com/org/repo"][..],
                "lint",
            ),
            (&["checkov", "-d", "."][..], "lint"),
            (&["checkov", "-d", ".", "-o", "cli"][..], "lint"),
            (&["detekt"][..], "lint"),
            (&["detekt", "--input", "src/"][..], "lint"),
            (&["gitleaks", "detect"][..], "lint"),
            (&["gitleaks", "detect", "-v"][..], "lint"),
            (&["gitleaks", "protect", "--staged"][..], "lint"),
            (&["terraform", "validate"][..], "terraform validate"),
            (
                &["terraform", "-chdir=infra", "validate"][..],
                "terraform validate",
            ),
            (&["tofu", "validate"][..], "tofu validate"),
            (&["terragrunt", "validate"][..], "terragrunt validate"),
            (
                &["kubectl", "rollout", "history", "deploy/api"][..],
                "kubectl rollout history",
            ),
            (
                &["kubectl", "-n", "prod", "rollout", "history", "deploy/api"][..],
                "kubectl rollout history",
            ),
            (
                &["oc", "rollout", "history", "deploy/api"][..],
                "kubectl rollout history",
            ),
            (
                &["aws", "ec2", "describe-instances", "--output", "text"][..],
                "aws ec2 describe-instances",
            ),
            (
                &[
                    "aws",
                    "--region",
                    "us-east-1",
                    "ec2",
                    "describe-instances",
                    "--output",
                    "table",
                ][..],
                "aws ec2 describe-instances",
            ),
            (&["gcloud", "sql", "instances", "list"][..], "gcloud list"),
            (&["gcloud", "redis", "instances", "list"][..], "gcloud list"),
            (&["az", "aks", "nodepool", "list"][..], "az list"),
            (
                &["az", "aks", "nodepool", "list", "-o", "table"][..],
                "az list",
            ),
        ] {
            assert_eq!(compactor_label(words), Some(expected), "{words:?}");
        }

        // 2. Machine-format and non-display flags fail closed (`None`).
        for rejected in [
            &["oxlint", "--format", "json"][..],
            &["oxlint", "-f", "json"][..],
            &["trivy", "fs", "-f", "json", "."][..],
            &["trivy", "fs", "--format=sarif", "."][..],
            &["trivy", "config", "-o", "out.txt", "."][..],
            &["checkov", "-o", "json"][..],
            &["checkov", "-d", ".", "--output=sarif"][..],
            &["detekt", "--report", "sarif:out.sarif"][..],
            &["detekt", "--auto-correct"][..],
            &["gitleaks", "detect", "-f", "json"][..],
            &["gitleaks", "detect", "-f", "sarif"][..],
            &["gitleaks", "protect", "--report-format=json"][..],
            &["terraform", "validate", "-json"][..],
            &["terraform", "validate", "--json"][..],
            &["tofu", "validate", "-json"][..],
            &[
                "kubectl",
                "rollout",
                "history",
                "deploy/api",
                "--revision=2",
            ][..],
            &["kubectl", "rollout", "history", "deploy/api", "-o", "yaml"][..],
            &["oc", "rollout", "history", "deploy/api", "--revision=2"][..],
            &["aws", "ec2", "describe-instances", "--output", "json"][..],
            &["aws", "ec2", "describe-instances", "-o", "yaml"][..],
            &[
                "aws",
                "ec2",
                "describe-instances",
                "--query",
                "Reservations",
            ][..],
            &["gcloud", "sql", "instances", "list", "--format", "json"][..],
            &["az", "aks", "nodepool", "list", "-o", "json"][..],
        ] {
            assert_eq!(compactor_label(rejected), None, "{rejected:?}");
        }

        // 3. `summary::family` keeps cloud-view commands out of `Parser`'s
        //    plan/diff/test summary kinds so `capture` routes them cleanly
        //    through `justless_views::cloud_views::format`.
        for cmd in [
            "terraform validate",
            "tofu validate",
            "terragrunt validate",
            "kubectl rollout history deploy/api",
            "oc rollout history deploy/api",
            "aws ec2 describe-instances --output text",
            "gcloud sql instances list",
            "az aks nodepool list",
        ] {
            let fam = family(&args(cmd));
            assert_eq!(fam, "other", "{cmd}");
            let parser = Parser::new(&fam, None);
            assert!(
                parser.finish().kind.is_empty(),
                "{cmd} must leave summary.kind empty so capture routes through cloud_views"
            );
        }
    }

    #[test]
    fn semantic_diff_handles_binary_mode_renames_vendored_minified_and_prioritizes_logic_over_lockfile()
     {
        // Build a multi-file `git diff` where noise comes FIRST in raw order:
        // 1. Large `Cargo.lock` (>5 KB of hunks, exceeding 4096-byte budget if kept inline!)
        // 2. Large vendored file `vendor/github.com/pkg/big.go` (>25 lines)
        // 3. Single-line minified bundle `web/dist/app.min.js` (only 7 lines, 1400 bytes!)
        // 4. Real logic edit `src/checkout.rs`
        // 5. Modified binary file `assets/banner.png`
        // 6. Mode-only change `scripts/migrate.sh` (100644 -> 100755)
        // 7. Empty-file pure rename without `similarity index 100%`
        // 8. Mode + rename `bin/old.sh -> bin/new.sh`
        let mut diff = String::new();
        diff.push_str(concat!(
            "diff --git a/Cargo.lock b/Cargo.lock\n",
            "index 1111111..2222222 100644\n",
            "--- a/Cargo.lock\n",
            "+++ b/Cargo.lock\n",
            "@@ -1,2 +1,120 @@\n",
            " version = 4\n",
        ));
        for i in 0..118 {
            let _ = writeln!(
                diff,
                "+name = \"dep-crate-{i:03}-with-long-lockfile-padding-entry\""
            );
        }
        diff.push_str(concat!(
            "diff --git a/vendor/github.com/pkg/big.go b/vendor/github.com/pkg/big.go\n",
            "index 1111111..2222222 100644\n",
            "--- a/vendor/github.com/pkg/big.go\n",
            "+++ b/vendor/github.com/pkg/big.go\n",
            "@@ -1,1 +1,35 @@\n",
            " package pkg\n",
        ));
        for i in 0..34 {
            let _ = writeln!(diff, "+var vendored_{i:02} = {i}");
        }
        let min_old = "a=1;".repeat(160);
        let min_new = "a=2;".repeat(160);
        let _ = write!(
            diff,
            "diff --git a/web/dist/app.min.js b/web/dist/app.min.js\n\
             index 1111111..2222222 100644\n\
             --- a/web/dist/app.min.js\n\
             +++ b/web/dist/app.min.js\n\
             @@ -1 +1 @@\n\
             -{min_old}\n\
             +{min_new}\n"
        );
        diff.push_str(concat!(
            "diff --git a/src/checkout.rs b/src/checkout.rs\n",
            "index 3333333..4444444 100644\n",
            "--- a/src/checkout.rs\n",
            "+++ b/src/checkout.rs\n",
            "@@ -10,5 +10,5 @@ pub fn total(sub: u64, tax: u64) -> u64 {\n",
            "     let a = sub;\n",
            "-    a - tax\n",
            "+    a + tax\n",
            " }\n",
            "diff --git a/assets/banner.png b/assets/banner.png\n",
            "index 5555555..6666666 100644\n",
            "Binary files a/assets/banner.png and b/assets/banner.png differ\n",
            "diff --git a/scripts/migrate.sh b/scripts/migrate.sh\n",
            "old mode 100644\n",
            "new mode 100755\n",
            "diff --git a/docs/empty_old.txt b/docs/empty_new.txt\n",
            "rename from docs/empty_old.txt\n",
            "rename to docs/empty_new.txt\n",
            "diff --git a/bin/old.sh b/bin/new.sh\n",
            "old mode 100644\n",
            "new mode 100755\n",
            "similarity index 100%\n",
            "rename from bin/old.sh\n",
            "rename to bin/new.sh\n",
        ));

        let summary = parse("git diff", &diff);
        // Tier 1 (budget 4096): real logic edit stays 100% inline AND outranks lockfile/vendored/minified!
        let compact = summary.render_with_budget(None, 0, 4096).unwrap();
        assert!(compact.len() <= 4096, "len = {}", compact.len());
        assert!(
            compact.contains("-    a - tax\n+    a + tax\n"),
            "{compact}"
        );
        assert!(
            compact.contains("=== vendor/github.com/pkg/big.go (vendored, +34 -0) [stdout:"),
            "{compact}"
        );
        assert!(
            compact.contains("=== web/dist/app.min.js (generated, +1 -1) [stdout:"),
            "{compact}"
        );
        assert!(
            compact.contains("Binary files a/assets/banner.png and b/assets/banner.png differ\n"),
            "{compact}"
        );
        assert!(
            compact.contains("old mode 100644\nnew mode 100755\n"),
            "{compact}"
        );
        assert!(
            compact.contains("rename docs/empty_old.txt -> docs/empty_new.txt (100%) [stdout:"),
            "{compact}"
        );
        // Logic hunk MUST appear BEFORE Cargo.lock, vendored, and minified noise!
        let pos_logic = compact.find("=== src/checkout.rs").unwrap();
        let pos_lock = compact.find("Cargo.lock").unwrap();
        let pos_vendor = compact.find("vendor/github.com/pkg/big.go").unwrap();
        let pos_min = compact.find("web/dist/app.min.js").unwrap();
        assert!(
            pos_logic < pos_lock && pos_logic < pos_vendor && pos_logic < pos_min,
            "logic hunks must outrank lockfile/vendored/minified noise:\n{compact}"
        );

        // Tier 2 (tight budget hunk index): binary, mode-only, and mode+rename stay descriptive!
        let tier2 = summary.render_diff_with(10, "", |_, _, _, _| None);
        assert!(
            tier2.contains(
                "assets/banner.png Binary files a/assets/banner.png and b/assets/banner.png differ [stdout:"
            ),
            "{tier2}"
        );
        assert!(
            tier2.contains("scripts/migrate.sh old mode 100644 -> new mode 100755 [stdout:"),
            "{tier2}"
        );
        assert!(
            tier2.contains(
                "bin/new.sh old mode 100644 -> new mode 100755, rename from bin/old.sh [stdout:"
            ),
            "{tier2}"
        );
        assert!(
            tier2.find("src/checkout.rs").unwrap() < tier2.find("Cargo.lock").unwrap(),
            "Tier 2 must also rank logic before lockfile:\n{tier2}"
        );

        // `git show --binary` (`GIT binary patch`) parses cleanly without discarding.
        let show_bin = concat!(
            "commit abcdef1234567890abcdef1234567890abcdef12\n",
            "Author: Dev <dev@example.com>\n",
            "Date:   Mon Jan 1 00:00:00 2026 +0000\n",
            "\n",
            "    chore: update logo binary\n",
            "\n",
            "diff --git a/assets/logo.png b/assets/logo.png\n",
            "index 1111111..2222222 100644\n",
            "GIT binary patch\n",
            "literal 4\n",
            "LcmZQzU|<0R00031\n",
            "\n",
            "literal 0\n",
            "HcmV?d00001\n",
        );
        let bin_summary = parse("git show", show_bin);
        assert_eq!(bin_summary.items.len(), 2);
        let bin_tier2 = bin_summary.render_diff_with(10, "", |_, _, _, _| None);
        assert!(
            bin_tier2.contains("assets/logo.png GIT binary patch [stdout:7-14]"),
            "{bin_tier2}"
        );
    }

    #[test]
    fn iac_plans_pin_destructive_actions_before_updates_and_creates_and_fold_refreshes() {
        // Raw plan emits creates and updates FIRST, followed by replaces and destroys LAST
        // (including a `for_each` key with a space and a deposed resource destroy).
        let mut tf = String::new();
        for i in 0..15 {
            let _ = writeln!(
                tf,
                "aws_subnet.priv[{i}]: Refreshing state... [id=subnet-{i:04}]"
            );
        }
        tf.push_str("data.aws_ami.ubuntu: Reading...\n");
        tf.push_str("data.aws_ami.ubuntu: Still reading... [10s elapsed]\n");
        tf.push_str("data.aws_ami.ubuntu: Read complete after 12s [id=ami-9999]\n\n");
        tf.push_str(concat!(
            "Terraform will perform the following actions:\n\n",
            "  # aws_iam_role.worker will be created\n",
            "  + resource \"aws_iam_role\" \"worker\" {\n",
            "      + name = \"worker\"\n",
            "    }\n\n",
            "  # aws_security_group.api will be updated in-place\n",
            "  ~ resource \"aws_security_group\" \"api\" {\n",
            "      ~ description = \"old\" -> \"new\"\n",
            "    }\n\n",
            "  # data.aws_caller_identity.current will be read during apply\n",
            " <= data \"aws_caller_identity\" \"current\" {\n",
            "      + account_id = (known after apply)\n",
            "    }\n\n",
            "  # aws_instance.web must be replaced\n",
            "-/+ resource \"aws_instance\" \"web\" {\n",
            "      ~ ami = \"ami-1\" -> \"ami-2\" # forces replacement\n",
            "    }\n\n",
            "  # aws_iam_policy.rules[\"read only\"] will be destroyed\n",
            "  - resource \"aws_iam_policy\" \"rules\" {\n",
            "      - name = \"read only\" -> null\n",
            "    }\n\n",
            "  # aws_instance.web (deposed object 12345678) will be destroyed\n",
            "  - resource \"aws_instance\" \"web\" {\n",
            "      - id = \"i-old\" -> null\n",
            "    }\n\n",
            "Plan: 2 to add, 1 to change, 3 to destroy.\n",
        ));
        let summary = parse("terraform plan", &tf);
        assert_eq!(summary.items.len(), 6, "{:?}", summary.items);
        let rendered = summary.render(None, 0).unwrap();

        assert!(
            rendered.contains("Refreshed/read 18 resource(s) [stdout:1-18]\n"),
            "{rendered}"
        );
        let tf_lines: Vec<&str> = tf.lines().collect();
        let line_of = |needle: &str| {
            tf_lines
                .iter()
                .position(|l| l.contains(needle))
                .unwrap_or_else(|| panic!("missing line {needle}"))
                + 1
        };
        let d1 = line_of("aws_iam_policy.rules[\"read only\"] will be destroyed");
        let d2 = line_of("aws_instance.web (deposed object 12345678) will be destroyed");
        let rep = line_of("aws_instance.web must be replaced");
        let upd = line_of("aws_security_group.api will be updated in-place");
        let add = line_of("aws_iam_role.worker will be created");
        let rd = line_of("data.aws_caller_identity.current will be read during apply");

        let pos_destroy_1 = rendered
            .find(&format!(
                "- aws_iam_policy.rules[\"read only\"] will be destroyed [stdout:{d1}-{}]",
                d1 + 3
            ))
            .unwrap_or_else(|| panic!("missing for_each destroy:\n{rendered}"));
        let pos_destroy_2 = rendered
            .find(&format!(
                "- aws_instance.web (deposed object 12345678) will be destroyed [stdout:{d2}-{}]",
                d2 + 3
            ))
            .unwrap_or_else(|| panic!("missing deposed destroy:\n{rendered}"));
        let pos_replace = rendered
            .find(&format!(
                "-/+ aws_instance.web must be replaced (replace: ami) [stdout:{rep}-{}]",
                rep + 3
            ))
            .unwrap_or_else(|| panic!("missing replace:\n{rendered}"));
        let pos_update = rendered
            .find(&format!(
                "~ aws_security_group.api will be updated in-place (description) [stdout:{upd}-{}]",
                upd + 3
            ))
            .unwrap_or_else(|| panic!("missing update:\n{rendered}"));
        let pos_create = rendered
            .find(&format!(
                "+ aws_iam_role.worker will be created [stdout:{add}-{}]",
                add + 3
            ))
            .unwrap_or_else(|| panic!("missing create:\n{rendered}"));
        let pos_read = rendered
            .find(&format!(
                "<= data.aws_caller_identity.current will be read during apply [stdout:{rd}-{}]",
                rd + 3
            ))
            .unwrap_or_else(|| panic!("missing read:\n{rendered}"));

        assert!(
            pos_destroy_1 < pos_destroy_2
                && pos_destroy_2 < pos_replace
                && pos_replace < pos_update
                && pos_update < pos_create
                && pos_create < pos_read,
            "destructive actions MUST be pinned before update and create:\n{rendered}"
        );

        // Pulumi preview also pins deletes & replaces ahead of updates & creates.
        let pulumi_raw = concat!(
            "Previewing update (prod)\n\n",
            "     Type                Name       Plan     Info\n",
            " +   ├─ aws:ec2:Vpc      main-vpc   create\n",
            " ~   ├─ aws:s3:Bucket    assets     update   [diff: ~tags]\n",
            " +-  ├─ aws:ec2:Instance web        replace  [diff: ~ami]\n",
            " -   └─ aws:rds:Instance legacy-db  delete\n\n",
            "Resources:\n",
            "    + 1 to create\n",
            "    ~ 1 to update\n",
            "    - 1 to delete\n",
            "    +-1 to replace\n",
            "    4 changes\n",
        );
        let p_rendered = parse("pulumi preview", pulumi_raw).render(None, 0).unwrap();
        let p_del = p_rendered.find("- aws:rds:Instance legacy-db").unwrap();
        let p_rep = p_rendered.find("+- aws:ec2:Instance web").unwrap();
        let p_upd = p_rendered.find("~ aws:s3:Bucket assets").unwrap();
        let p_add = p_rendered.find("+ aws:ec2:Vpc main-vpc").unwrap();
        assert!(
            p_del < p_rep && p_rep < p_upd && p_upd < p_add,
            "Pulumi destructive actions must precede update/create:\n{p_rendered}"
        );
    }

    #[test]
    fn rspec_pending_vs_failures_multiline_and_load_or_syntax_errors() {
        // 1. Pending examples are NOT reported as failures; multiline `Failure/Error:`
        //    preserves the actual expectation error; trailing profile/seed lines do not
        //    bleed into the failure range.
        let rspec_mixed = "\
*F..

Pending: (Failures listed here are expected and do not affect your suite's status)

  1) Billing#refund handles partial refunds
     # Not yet implemented
     Failure/Error: expect(refund).to eq(50)
       expected: 50
            got: 0
     # ./spec/billing_spec.rb:18

Failures:

  1) Order#charge rejects expired card
     Failure/Error:
       expect {
         order.charge(card)
       }.to raise_error(PaymentError)

       expected PaymentError, got #<RuntimeError: card expired>
     # ./spec/order_spec.rb:42:in `block (3 levels) in <top (required)>'

Top 2 slowest examples (0.40 seconds, 90.0% of total time):
  Order#charge rejects expired card
    0.35 seconds ./spec/order_spec.rb:38

Finished in 0.45 seconds (files took 0.30 seconds to load)
4 examples, 1 failure, 1 pending

Failed examples:

rspec ./spec/order_spec.rb:42 # Order#charge rejects expired card

Randomized with seed 54321
";
        let s1 = parse("rspec", rspec_mixed);
        assert_eq!(s1.items.len(), 1, "{:?}", s1.items);
        let r1 = s1.render(None, 1).unwrap();
        assert!(r1.contains("1 reported failing test(s)"), "{r1}");
        assert!(
            !r1.contains("Billing#refund"),
            "Pending example must not appear as failure:\n{r1}"
        );
        assert!(
            r1.contains("./spec/order_spec.rb:42 Order#charge rejects expired card"),
            "{r1}"
        );
        assert!(
            r1.contains("expected PaymentError, got #<RuntimeError: card expired>"),
            "multiline Failure/Error must retain assertion message:\n{r1}"
        );
        assert!(
            r1.contains("[stdout:14-21]"),
            "Top slowest examples must not bleed into failure range:\n{r1}"
        );
        assert!(r1.contains("4 examples, 1 failure, 1 pending"), "{r1}");

        // 2. RSpec SyntaxError / LoadError before examples run (`An error occurred while loading`
        //    and `An error occurred in a before(:suite) hook`) are pinned with exact ranges.
        let rspec_load_err = "\
An error occurred while loading ./spec/bad_syntax_spec.rb.
Failure/Error:
  __send__(method, file)

SyntaxError:
  /repo/spec/bad_syntax_spec.rb:8: syntax error, unexpected `end', expecting end-of-input
# ./spec/bad_syntax_spec.rb:8

An error occurred in a `before(:suite)` hook.
Failure/Error: require \"missing_adapter\"
LoadError:
  cannot load such file -- missing_adapter
# ./spec/spec_helper.rb:12:in `require'
No examples found.

Finished in 0.00014 seconds (files took 0.12 seconds to load)
0 examples, 0 failures, 2 errors occurred outside of examples
";
        let s2 = parse("rspec", rspec_load_err);
        assert_eq!(s2.items.len(), 2, "{:?}", s2.items);
        let r2 = s2.render(None, 1).unwrap();
        assert!(
            r2.contains("An error occurred while loading ./spec/bad_syntax_spec.rb"),
            "{r2}"
        );
        assert!(
            r2.contains("SyntaxError: /repo/spec/bad_syntax_spec.rb:8: syntax error"),
            "{r2}"
        );
        assert!(r2.contains("[stdout:1-7]"), "{r2}");
        assert!(
            r2.contains("An error occurred in a `before(:suite)` hook"),
            "{r2}"
        );
        assert!(
            r2.contains("LoadError: cannot load such file -- missing_adapter"),
            "{r2}"
        );
        assert!(
            r2.contains("[stdout:9-13]"),
            "No examples found. must not bleed into LoadError range:\n{r2}"
        );
        assert!(
            r2.contains("0 examples, 0 failures, 2 errors occurred outside of examples"),
            "{r2}"
        );
    }

    #[test]
    fn phpunit_and_pest_pin_errors_failures_risky_and_array_diffs() {
        // 1. PHPUnit run combining error, array-diff failure, and risky test.
        let php_all = "\
PHPUnit 11.4.3 by Sebastian Bergmann and contributors.

..E.F.R..                                                           9 / 9 (100%)

Time: 00:00.180, Memory: 20.00 MB

There was 1 error:

1) Tests\\Unit\\BillingTest::testChargesCard
RuntimeException: Gateway unreachable

/app/tests/Unit/BillingTest.php:22

--

There was 1 failure:

1) Tests\\Unit\\CartTest::testComputesBreakdown
Failed asserting that two arrays are identical.
--- Expected
+++ Actual
@@ @@
-    'total' => 110,
+    'total' => 100,

/app/tests/Unit/CartTest.php:31

--

There was 1 risky test:

1) Tests\\Unit\\PaymentTest::testProcessesRefund
This test did not perform any assertions

/app/tests/Unit/PaymentTest.php:48

ERRORS!
Tests: 9, Assertions: 12, Errors: 1, Failures: 1, Risky: 1.
";
        let s1 = parse("phpunit", php_all);
        assert_eq!(s1.items.len(), 3, "{:?}", s1.items);
        let r1 = s1.render(None, 2).unwrap();
        assert!(r1.contains("3 reported failing test(s)"), "{r1}");
        assert!(
            r1.contains("Tests\\Unit\\BillingTest::testChargesCard RuntimeException: Gateway unreachable [stdout:9-12]"),
            "{r1}"
        );
        assert!(
            r1.contains("Tests\\Unit\\CartTest::testComputesBreakdown Failed asserting that two arrays are identical. -    'total' => 110, +    'total' => 100, [stdout:18-26]"),
            "array diff lines must survive past --- Expected / +++ Actual:\n{r1}"
        );
        assert!(
            r1.contains("Tests\\Unit\\PaymentTest::testProcessesRefund [risky] This test did not perform any assertions [stdout:32-35]"),
            "{r1}"
        );
        assert!(
            r1.contains("ERRORS! Tests: 9, Assertions: 12, Errors: 1, Failures: 1, Risky: 1."),
            "{r1}"
        );

        // 2. PHPUnit `--fail-on-risky` (`RISKY!` banner + exit 1) pins the risky test.
        let php_risky = "\
PHPUnit 11.4.3 by Sebastian Bergmann and contributors.

..R..                                                               5 / 5 (100%)

There was 1 risky test:

1) Tests\\Unit\\AuditTest::testLogsEvent
This test did not perform any assertions

/app/tests/Unit/AuditTest.php:17

RISKY!
Tests: 5, Assertions: 8, Risky: 1.
";
        let r_risky = parse("phpunit", php_risky).render(None, 1).unwrap();
        assert!(
            r_risky.contains("Tests\\Unit\\AuditTest::testLogsEvent [risky] This test did not perform any assertions [stdout:7-10]"),
            "{r_risky}"
        );
        assert!(
            r_risky.contains("RISKY! Tests: 5, Assertions: 8, Risky: 1."),
            "{r_risky}"
        );

        // 3. Pest `WARN` risky test + `FAIL` fallback when no `FAILED  ` detail block appears.
        let pest_risky = "\
   PASS  Tests\\Unit\\OrderTest
  ✓ computes subtotal                                        0.01s

   WARN  Tests\\Unit\\PaymentTest
  ! processes refund → This test did not perform any assertions  0.01s

  Tests:    1 risky, 1 passed (2 assertions)
  Duration: 0.11s
";
        let pr = parse("phpunit", pest_risky).render(None, 1).unwrap();
        assert!(
            pr.contains(
                "Tests\\Unit\\PaymentTest > processes refund [risky] This test did not perform any assertions [stdout:5-5]"
            ),
            "{pr}"
        );
        assert!(
            pr.contains("Tests: 1 risky, 1 passed (2 assertions)"),
            "{pr}"
        );

        let pest_fail_fallback = "\
   FAIL  Tests\\Unit\\BrokenTest
  ⨯ parses config → syntax error, unexpected token \"}\"       0.02s

  Tests:    1 failed (0 assertions)
  Duration: 0.08s
";
        let pf = parse("phpunit", pest_fail_fallback)
            .render(None, 1)
            .unwrap();
        assert!(
            pf.contains(
                "Tests\\Unit\\BrokenTest > parses config syntax error, unexpected token \"}\" [stdout:2-2]"
            ),
            "{pf}"
        );
    }

    #[test]
    fn wave31_8_cloud_views_compactor_labels_and_crisp_rerun_deltas() {
        // 1. Wave 31-8 `helm history`, `helm status`, `gcloud run/container`,
        //    and `az webapp/containerapp` labels + fail-closed machine flags.
        for (words, expected) in [
            (&["helm", "history", "web"][..], "helm history"),
            (&["helm", "-n", "prod", "hist", "web"][..], "helm history"),
            (&["helm", "status", "web"][..], "helm status"),
            (
                &["helm", "-n", "prod", "status", "web", "--show-resources"][..],
                "helm status",
            ),
            (&["gcloud", "run", "services", "list"][..], "gcloud list"),
            (
                &["gcloud", "container", "clusters", "list"][..],
                "gcloud list",
            ),
            (&["az", "webapp", "list", "-o", "table"][..], "az list"),
            (
                &["az", "containerapp", "list", "-o", "table"][..],
                "az list",
            ),
        ] {
            assert_eq!(compactor_label(words), Some(expected), "{words:?}");
        }
        for rejected in [
            &["helm", "history", "web", "-o", "json"][..],
            &["helm", "history", "web", "--output=yaml"][..],
            &["helm", "history", "web", "--json"][..],
            &["helm", "history", "web", "--yaml"][..],
            &["helm", "history", "web", "--debug"][..],
            &["helm", "status", "web", "-o", "json"][..],
            &["helm", "status", "web", "--output", "yaml"][..],
            &["helm", "status", "web", "--debug"][..],
            &["gcloud", "run", "services", "list", "--format", "json"][..],
            &["gcloud", "container", "clusters", "list", "--format=yaml"][..],
            &["az", "webapp", "list", "-o", "json"][..],
            &["az", "webapp", "list", "-o", "tsv"][..],
            &["az", "containerapp", "list", "--query", "[].name"][..],
        ] {
            assert_eq!(compactor_label(rejected), None, "{rejected:?}");
        }

        // 2. Test rerun deltas: partial fix keeps exact new-run line pointers for
        //    still-failing tests, full recovery marks `nonzero -> 0` resolution,
        //    and `0 -> nonzero` regression surfaces `+` new failures with pointers.
        let r1 = Summary {
            kind: "tests".into(),
            items: vec![
                Item::new("tests::alpha", "expected 1, got 2", 10),
                Item::new("tests::beta", "panic at src/b.rs:5", 22),
            ],
            outcomes: vec!["test result: FAILED. 3 passed; 2 failed; 0 ignored".into()],
            ..Summary::default()
        };
        let r2 = Summary {
            kind: "tests".into(),
            items: vec![
                Item::new("tests::beta", "panic at src/b.rs:5", 14),
                Item::new("tests::gamma", "timeout at src/g.rs:9", 30),
            ],
            outcomes: vec!["test result: FAILED. 3 passed; 2 failed; 0 ignored".into()],
            ..Summary::default()
        };
        let delta_partial = r2.render(Some(("run-1", &r1)), 101).unwrap();
        assert!(
            delta_partial.contains("Compared with run-1:\n"),
            "{delta_partial}"
        );
        assert!(
            delta_partial.contains("+ tests::gamma timeout at src/g.rs:9 [stdout:30-30]\n"),
            "{delta_partial}"
        );
        assert!(
            delta_partial.contains("- tests::alpha expected 1, got 2 [prior stdout:10-10]\n"),
            "{delta_partial}"
        );
        assert!(
            delta_partial.contains("Still failing: 1 unchanged [stdout:14]\n"),
            "must preserve exact new-run line pointer for still-failing test:\n{delta_partial}"
        );

        let r3_pass = Summary {
            kind: "tests".into(),
            items: Vec::new(),
            outcomes: vec!["test result: ok. 5 passed; 0 failed; 0 ignored".into()],
            ..Summary::default()
        };
        let delta_pass = r3_pass.render(Some(("run-2", &r2)), 0).unwrap();
        assert!(
            delta_pass.contains("All 2 prior failure(s) resolved.\n"),
            "{delta_pass}"
        );
        assert!(delta_pass.contains("- tests::beta "), "{delta_pass}");
        assert!(delta_pass.contains("- tests::gamma "), "{delta_pass}");

        let r4_regress = Summary {
            kind: "tests".into(),
            items: vec![Item::new("tests::delta", "assert_eq failed", 18)],
            outcomes: vec!["test result: FAILED. 4 passed; 1 failed; 0 ignored".into()],
            ..Summary::default()
        };
        let delta_regress = r4_regress.render(Some(("run-3", &r3_pass)), 101).unwrap();
        assert!(
            delta_regress.contains("+ tests::delta assert_eq failed [stdout:18-18]\n"),
            "{delta_regress}"
        );

        // 3. Audit summary headline & delta (`audit_delta`).
        let audit1 = Summary {
            kind: "audit".into(),
            items: vec![
                Item::new("[CRITICAL] cryptography (GHSA-1)", "auth bypass", 8),
                Item::new("[LOW] pkg-a (PYSEC-1)", "minor warning", 12),
            ],
            outcomes: vec!["pip-audit: 2 advisories (1 critical, 1 low)".into()],
            ..Summary::default()
        };
        assert_eq!(
            audit1.headline().as_deref(),
            Some("pip-audit: 2 advisories (1 critical, 1 low)")
        );
        let audit2 = Summary {
            kind: "audit".into(),
            items: vec![
                Item::new("[HIGH] urllib3 (CVE-2025-9999)", "header injection", 5),
                Item::new("[LOW] pkg-a (PYSEC-1)", "minor warning", 10),
            ],
            outcomes: vec!["pip-audit: 2 advisories (1 high, 1 low)".into()],
            ..Summary::default()
        };
        let adelta = audit2.audit_delta("run-a1", &audit1).unwrap();
        assert!(
            adelta.contains("+ [HIGH] urllib3 (CVE-2025-9999) header injection [stdout:5-5]\n"),
            "{adelta}"
        );
        assert!(
            adelta.contains("- [CRITICAL] cryptography (GHSA-1) auth bypass [prior stdout:8-8]\n"),
            "{adelta}"
        );
    }
}
