//! `justless filters`: inspect (`list`), validate (`check`) and dry-run (`test`)
//! user-global, project-local and built-in command output filters.
//!
//! Strictly local and read-only: never makes network calls, never creates
//! `.justless/` and never writes run records or recall logs.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use anyhow::{Context, Result, bail, ensure};
use clap::{Arg, ArgMatches, Command};
use regex::Regex;
use serde::{Deserialize, Serialize};

use justless_core::redact;
use justless_core::text::{
    human_bytes, open_regular, read_regular_capped, read_regular_to_string_nofollow, rounded,
    signed_bytes, signed_percent,
};
use justless_core::view_util::strip_ansi_cow;
use justless_core::workspace::{
    DedupeMode, OutcomeRule, Rule, Settings, Workspace, user_filters_path,
};
use justless_shell::filters::{
    LineFilter, Profile, Selection, diagnostic, log_dedup_key, unwrap_tool,
};
use justless_shell::known;
use justless_shell::wrappers::hook_effective_slice;
use justless_state::capture;

/// Maximum TOML configuration file size read by `filters list`/`check`/`test`.
const MAX_CONFIG_BYTES: u64 = 4 * 1024 * 1024;

/// Maximum input bytes read by `filters test` (from stdin, `--input` or `--run`).
const MAX_TEST_INPUT_BYTES: u64 = 16 * 1024 * 1024;

/// Minimum preview byte budget accepted by `filters test --budget`.
const MIN_TEST_BUDGET: usize = 64;

const PRECEDENCE_NOTE: &str = "project overrides user on equal command length; longest command prefix wins; custom rules override built-in progress rules";

/// Built-in progress-filtered commands in `justless_shell::known` that are not
/// auto-routed by `known::ROUTED`.
const EXTRA_PROGRESS_PROBES: &[&[&str]] = &[
    &["git", "push"],
    &["git", "pull"],
    &["git", "fetch"],
    &["git", "clone"],
];

pub fn command() -> Command<'static> {
    Command::new("filters")
        .about("List, validate, and dry-run custom and built-in output filters")
        .arg(
            Arg::new("json")
                .long("json")
                .help("Print a JSON report (when listing without a subcommand)"),
        )
        .subcommand(
            Command::new("list")
                .about("List configured user-global and project [[filters]] rules and built-in progress filters")
                .arg(Arg::new("json").long("json").help("Print a JSON report")),
        )
        .subcommand(
            Command::new("check")
                .about("Validate user-global and project filter configuration files")
                .arg(Arg::new("json").long("json").help("Print a JSON report")),
        )
        .subcommand(
            Command::new("test")
                .about("Dry-run output filtering against sample input or a captured run without writing state")
                .arg(
                    Arg::new("run")
                        .long("run")
                        .takes_value(true)
                        .value_name("RUN_ID")
                        .conflicts_with("input")
                        .help("Read input from an archived run instead of stdin"),
                )
                .arg(
                    Arg::new("input")
                        .long("input")
                        .takes_value(true)
                        .value_name("FILE")
                        .allow_invalid_utf8(true)
                        .conflicts_with("run")
                        .help("Read input from a regular file instead of stdin"),
                )
                .arg(
                    Arg::new("status")
                        .long("status")
                        .takes_value(true)
                        .value_name("N")
                        .allow_hyphen_values(true)
                        .help("Simulated exit status (defaults to the run's exit status with --run, or 0)"),
                )
                .arg(
                    Arg::new("stream")
                        .long("stream")
                        .takes_value(true)
                        .possible_values(["stdout", "stderr"])
                        .default_value("stdout")
                        .help("Archived stream to read with --run"),
                )
                .arg(
                    Arg::new("budget")
                        .long("budget")
                        .takes_value(true)
                        .value_name("BYTES")
                        .help("Preview byte budget (defaults to workspace max_output_bytes, 4096)"),
                )
                .arg(Arg::new("json").long("json").help("Print a JSON report"))
                .arg(
                    Arg::new("command")
                        .required_unless_present("run")
                        .multiple_values(true)
                        .allow_invalid_utf8(true)
                        .last(true)
                        .value_name("CMD [ARGS]"),
                ),
        )
}

pub fn run(workspace: &Workspace, matches: &ArgMatches) -> Result<()> {
    let user_path = user_filters_path();
    let mut stdin = io::stdin().lock();
    let mut stdout = io::stdout().lock();
    run_with(
        workspace,
        matches,
        user_path.as_deref(),
        &mut stdin,
        &mut stdout,
    )
}

fn run_with(
    workspace: &Workspace,
    matches: &ArgMatches,
    user_path: Option<&Path>,
    stdin: &mut impl Read,
    stdout: &mut impl Write,
) -> Result<()> {
    let top_json = matches.is_present("json");
    match matches.subcommand() {
        None => run_list(workspace, user_path, top_json, stdout),
        Some(("list", sub)) => run_list(
            workspace,
            user_path,
            top_json || sub.is_present("json"),
            stdout,
        ),
        Some(("check", sub)) => run_check(
            workspace,
            user_path,
            top_json || sub.is_present("json"),
            stdout,
        ),
        Some(("test", sub)) => run_test(
            workspace,
            user_path,
            sub,
            top_json || sub.is_present("json"),
            stdin,
            stdout,
        ),
        Some((other, _)) => bail!("unknown filters subcommand: {other}"),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum FilterSource {
    User,
    Project,
}

impl FilterSource {
    fn label(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Project => "project",
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct GlobalFiltersFile {
    filters: Vec<Rule>,
}

struct LoadedFile {
    source: FilterSource,
    path: PathBuf,
    exists: bool,
    rules: Vec<Rule>,
    parse_error: Option<String>,
    max_output_bytes: Option<usize>,
}

struct TaggedRule {
    source: FilterSource,
    index: usize,
    rule: Rule,
}

#[derive(Debug, Serialize)]
struct RuleSummary {
    source: FilterSource,
    index: usize,
    command: Vec<String>,
    active_fields: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    omit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    keep: Option<String>,
    #[serde(skip_serializing_if = "is_zero")]
    replace_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_line_bytes: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    on_empty: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dedupe: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    head: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tail: Option<usize>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    strip_empty: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    on_success_fields: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    on_failure_fields: Vec<String>,
    shadowed_by_project: bool,
    valid: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Debug, Serialize)]
struct ListReport {
    user_filters_path: Option<String>,
    project_config_path: String,
    precedence: &'static str,
    custom_rule_count: usize,
    user_rule_count: usize,
    project_rule_count: usize,
    builtin_progress_count: usize,
    builtin_routed_count: usize,
    rules: Vec<RuleSummary>,
}

#[derive(Debug, Serialize)]
struct CheckedFile {
    source: FilterSource,
    path: String,
    exists: bool,
    rule_count: usize,
    valid: bool,
}

#[derive(Debug, Serialize)]
struct CheckError {
    source: FilterSource,
    path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    rule_index: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    command: Option<Vec<String>>,
    message: String,
}

#[derive(Debug, Serialize)]
struct CheckReport {
    valid: bool,
    checked_files: Vec<CheckedFile>,
    rule_count: usize,
    errors: Vec<CheckError>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
enum MatchedKind {
    #[serde(rename = "custom")]
    Custom,
    #[serde(rename = "built-in")]
    BuiltIn,
    #[serde(rename = "none")]
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum StatusBranch {
    OnSuccess,
    OnFailure,
    Base,
}

impl StatusBranch {
    fn label(self) -> &'static str {
        match self {
            Self::OnSuccess => "on_success",
            Self::OnFailure => "on_failure",
            Self::Base => "base",
        }
    }
}

#[derive(Debug, Serialize)]
struct TestReport {
    command: Vec<String>,
    matched_kind: MatchedKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    matched_source: Option<FilterSource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    matched_rule_index: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    matched_command: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    profile: Option<&'static str>,
    status: i32,
    status_branch: StatusBranch,
    budget_bytes: usize,
    input_source: String,
    filter_applied: bool,
    whole: bool,
    on_empty_suppressed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    raw_bytes: usize,
    filtered_bytes: usize,
    saved_bytes: i64,
    saved_percent: f64,
    retained: usize,
    omitted: usize,
    duplicate: usize,
    transformed: usize,
    preview: String,
}

fn is_zero(value: &usize) -> bool {
    *value == 0
}

fn dedupe_mode_name(mode: DedupeMode) -> &'static str {
    match mode {
        DedupeMode::Off => "off",
        DedupeMode::Exact => "exact",
        DedupeMode::Normalized => "normalized",
    }
}

fn load_filter_file(source: FilterSource, path: &Path) -> LoadedFile {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return LoadedFile {
                source,
                path: path.to_path_buf(),
                exists: false,
                rules: Vec::new(),
                parse_error: None,
                max_output_bytes: None,
            };
        }
        Err(error) => {
            return LoadedFile {
                source,
                path: path.to_path_buf(),
                exists: true,
                rules: Vec::new(),
                parse_error: Some(format!("read {} metadata: {error}", path.display())),
                max_output_bytes: None,
            };
        }
    };
    if !metadata.is_file() {
        return LoadedFile {
            source,
            path: path.to_path_buf(),
            exists: true,
            rules: Vec::new(),
            parse_error: Some(format!("{} must be a regular file", path.display())),
            max_output_bytes: None,
        };
    }
    if metadata.len() > MAX_CONFIG_BYTES {
        return LoadedFile {
            source,
            path: path.to_path_buf(),
            exists: true,
            rules: Vec::new(),
            parse_error: Some(format!(
                "{} exceeds {} config limit",
                path.display(),
                human_bytes(MAX_CONFIG_BYTES)
            )),
            max_output_bytes: None,
        };
    }
    let text = match read_regular_to_string_nofollow(path) {
        Ok(text) => text,
        Err(error) => {
            return LoadedFile {
                source,
                path: path.to_path_buf(),
                exists: true,
                rules: Vec::new(),
                parse_error: Some(format!("read {}: {error}", path.display())),
                max_output_bytes: None,
            };
        }
    };
    match source {
        FilterSource::User => match toml_edit::de::from_str::<GlobalFiltersFile>(&text) {
            Ok(parsed) => LoadedFile {
                source,
                path: path.to_path_buf(),
                exists: true,
                rules: parsed.filters,
                parse_error: None,
                max_output_bytes: None,
            },
            Err(error) => LoadedFile {
                source,
                path: path.to_path_buf(),
                exists: true,
                rules: Vec::new(),
                parse_error: Some(format!("{error}")),
                max_output_bytes: None,
            },
        },
        FilterSource::Project => match toml_edit::de::from_str::<Settings>(&text) {
            Ok(settings) => LoadedFile {
                source,
                path: path.to_path_buf(),
                exists: true,
                rules: settings.filters,
                parse_error: None,
                max_output_bytes: Some(settings.max_output_bytes),
            },
            Err(error) => LoadedFile {
                source,
                path: path.to_path_buf(),
                exists: true,
                rules: Vec::new(),
                parse_error: Some(format!("{error}")),
                max_output_bytes: None,
            },
        },
    }
}

/// Discover every distinct built-in progress filter prefix exposed by
/// `justless_shell::known::progress`.
fn builtin_progress_commands() -> Vec<Vec<String>> {
    let mut seen = BTreeSet::new();
    for &(cmd, _) in known::ROUTED {
        if let Some(pattern) = known::progress(cmd) {
            let canonical: &[&str] = if cmd.len() > 1 && known::progress(&cmd[..1]) == Some(pattern)
            {
                &cmd[..1]
            } else {
                cmd
            };
            seen.insert(
                canonical
                    .iter()
                    .map(|word| (*word).to_owned())
                    .collect::<Vec<_>>(),
            );
        }
    }
    for &cmd in EXTRA_PROGRESS_PROBES {
        if known::progress(cmd).is_some() {
            seen.insert(
                cmd.iter()
                    .map(|word| (*word).to_owned())
                    .collect::<Vec<_>>(),
            );
        }
    }
    seen.into_iter().collect()
}

fn active_fields(rule: &Rule) -> Vec<String> {
    let mut fields = Vec::new();
    if rule.omit.is_some() {
        fields.push("omit".into());
    }
    if rule.keep.is_some() {
        fields.push("keep".into());
    }
    if !rule.replace.is_empty() {
        fields.push("replace".into());
    }
    if rule.max_line_bytes.is_some() {
        fields.push("max_line_bytes".into());
    }
    if rule.on_empty.is_some() {
        fields.push("on_empty".into());
    }
    if rule.dedupe.is_some_and(|mode| mode != DedupeMode::Off) {
        fields.push("dedupe".into());
    }
    if rule.head.is_some() {
        fields.push("head".into());
    }
    if rule.tail.is_some() {
        fields.push("tail".into());
    }
    if rule.strip_empty {
        fields.push("strip_empty".into());
    }
    if rule.on_success.is_some() {
        fields.push("on_success".into());
    }
    if rule.on_failure.is_some() {
        fields.push("on_failure".into());
    }
    fields
}

fn outcome_active_fields(outcome: &OutcomeRule) -> Vec<String> {
    let mut fields = Vec::new();
    if outcome.omit.is_some() {
        fields.push("omit".into());
    }
    if outcome.keep.is_some() {
        fields.push("keep".into());
    }
    if outcome.replace.is_some() {
        fields.push("replace".into());
    }
    if outcome.max_line_bytes.is_some() {
        fields.push("max_line_bytes".into());
    }
    if outcome.on_empty.is_some() {
        fields.push("on_empty".into());
    }
    if outcome.dedupe.is_some() {
        fields.push("dedupe".into());
    }
    if outcome.head.is_some() {
        fields.push("head".into());
    }
    if outcome.tail.is_some() {
        fields.push("tail".into());
    }
    if outcome.strip_empty.is_some() {
        fields.push("strip_empty".into());
    }
    fields
}

fn format_command(words: &[String]) -> String {
    if words.is_empty() {
        return "(empty)".into();
    }
    words
        .iter()
        .map(|word| shlex::try_quote(word).map_or_else(|_| word.clone(), Cow::into_owned))
        .collect::<Vec<_>>()
        .join(" ")
}

fn format_rule_fields(summary: &RuleSummary) -> String {
    if summary.active_fields.is_empty() {
        return "(none)".into();
    }
    let mut parts = Vec::with_capacity(summary.active_fields.len());
    for field in &summary.active_fields {
        match field.as_str() {
            "replace" => parts.push(format!("replace({})", summary.replace_count)),
            "max_line_bytes" => {
                if let Some(limit) = summary.max_line_bytes {
                    parts.push(format!("max_line_bytes={limit}"));
                } else {
                    parts.push(field.clone());
                }
            }
            "dedupe" => {
                if let Some(mode) = summary.dedupe {
                    parts.push(format!("dedupe={mode}"));
                } else {
                    parts.push(field.clone());
                }
            }
            "head" => {
                if let Some(lines) = summary.head {
                    parts.push(format!("head={lines}"));
                } else {
                    parts.push(field.clone());
                }
            }
            "tail" => {
                if let Some(lines) = summary.tail {
                    parts.push(format!("tail={lines}"));
                } else {
                    parts.push(field.clone());
                }
            }
            "on_success" => {
                if summary.on_success_fields.is_empty() {
                    parts.push("on_success".into());
                } else {
                    parts.push(format!(
                        "on_success({})",
                        summary.on_success_fields.join(", ")
                    ));
                }
            }
            "on_failure" => {
                if summary.on_failure_fields.is_empty() {
                    parts.push("on_failure".into());
                } else {
                    parts.push(format!(
                        "on_failure({})",
                        summary.on_failure_fields.join(", ")
                    ));
                }
            }
            _ => parts.push(field.clone()),
        }
    }
    parts.join(", ")
}

fn build_list_report(workspace: &Workspace, user_path: Option<&Path>) -> Result<ListReport> {
    let user_file = user_path.map(|path| load_filter_file(FilterSource::User, path));
    let project_path = workspace.root.join(".justless.toml");
    let project_file = load_filter_file(FilterSource::Project, &project_path);

    if let Some(file) = &user_file
        && let Some(error) = &file.parse_error
    {
        bail!(
            "failed to parse user filters at {}: {error} (run `justless filters check` for details)",
            file.path.display()
        );
    }
    if let Some(error) = &project_file.parse_error {
        bail!(
            "failed to parse project config at {}: {error} (run `justless filters check` for details)",
            project_file.path.display()
        );
    }

    let project_commands: BTreeSet<&[String]> = project_file
        .rules
        .iter()
        .map(|rule| rule.command.as_slice())
        .collect();

    let mut rules = Vec::new();
    let user_rule_count = user_file.as_ref().map_or(0, |file| file.rules.len());
    let project_rule_count = project_file.rules.len();

    let summarize = |source: FilterSource, index: usize, rule: &Rule, shadowed: bool| {
        let compile_err = rule.compile().err().map(|error| format!("{error:#}"));
        RuleSummary {
            source,
            index,
            command: rule.command.clone(),
            active_fields: active_fields(rule),
            omit: rule.omit.clone(),
            keep: rule.keep.clone(),
            replace_count: rule.replace.len(),
            max_line_bytes: rule.max_line_bytes,
            on_empty: rule.on_empty.clone(),
            dedupe: rule
                .dedupe
                .filter(|mode| *mode != DedupeMode::Off)
                .map(dedupe_mode_name),
            head: rule.head,
            tail: rule.tail,
            strip_empty: rule.strip_empty,
            on_success_fields: rule
                .on_success
                .as_ref()
                .map(outcome_active_fields)
                .unwrap_or_default(),
            on_failure_fields: rule
                .on_failure
                .as_ref()
                .map(outcome_active_fields)
                .unwrap_or_default(),
            shadowed_by_project: shadowed,
            valid: compile_err.is_none(),
            error: compile_err,
        }
    };

    if let Some(file) = &user_file {
        for (index, rule) in file.rules.iter().enumerate() {
            let shadowed = project_commands.contains(rule.command.as_slice());
            rules.push(summarize(FilterSource::User, index, rule, shadowed));
        }
    }
    for (index, rule) in project_file.rules.iter().enumerate() {
        rules.push(summarize(FilterSource::Project, index, rule, false));
    }

    let builtin_progress_count = builtin_progress_commands().len();

    Ok(ListReport {
        user_filters_path: user_path.map(|path| path.display().to_string()),
        project_config_path: project_path.display().to_string(),
        precedence: PRECEDENCE_NOTE,
        custom_rule_count: user_rule_count + project_rule_count,
        user_rule_count,
        project_rule_count,
        builtin_progress_count,
        builtin_routed_count: known::ROUTED.len(),
        rules,
    })
}

fn render_list_text(report: &ListReport) -> String {
    let mut out = String::new();
    if report.rules.is_empty() {
        let _ = writeln!(out, "Custom filters: 0 configured");
    } else {
        let _ = writeln!(
            out,
            "Custom filters: {} configured ({} user, {} project)",
            report.custom_rule_count, report.user_rule_count, report.project_rule_count
        );
        for rule in &report.rules {
            let badge = format!("[{} #{}]", rule.source.label(), rule.index + 1);
            let cmd = format_command(&rule.command);
            let fields = format_rule_fields(rule);
            let _ = write!(out, "  {badge:<12} {cmd}  —  {fields}");
            if rule.shadowed_by_project {
                out.push_str("  [overridden by project]");
            }
            if let Some(error) = &rule.error {
                let _ = write!(out, "  [invalid: {error}]");
            }
            out.push('\n');
        }
    }
    let _ = writeln!(out, "Sources:");
    match &report.user_filters_path {
        Some(path) => {
            let _ = writeln!(
                out,
                "  user:    {path} ({} {})",
                report.user_rule_count,
                if report.user_rule_count == 1 {
                    "rule"
                } else {
                    "rules"
                }
            );
        }
        None => {
            let _ = writeln!(out, "  user:    (unavailable; HOME/XDG_CONFIG_HOME unset)");
        }
    }
    let _ = writeln!(
        out,
        "  project: {} ({} {})",
        report.project_config_path,
        report.project_rule_count,
        if report.project_rule_count == 1 {
            "rule"
        } else {
            "rules"
        }
    );
    let _ = writeln!(
        out,
        "Built-in progress filters: {} ({} routed commands in justless_shell::known)",
        report.builtin_progress_count, report.builtin_routed_count
    );
    let _ = writeln!(out, "Precedence: {}.", report.precedence);
    out
}

fn run_list(
    workspace: &Workspace,
    user_path: Option<&Path>,
    as_json: bool,
    stdout: &mut impl Write,
) -> Result<()> {
    let report = build_list_report(workspace, user_path)?;
    if as_json {
        writeln!(stdout, "{}", serde_json::to_string_pretty(&report)?)?;
    } else {
        write!(stdout, "{}", render_list_text(&report))?;
    }
    Ok(())
}

fn build_check_report(workspace: &Workspace, user_path: Option<&Path>) -> CheckReport {
    let mut files = Vec::new();
    if let Some(path) = user_path {
        files.push(load_filter_file(FilterSource::User, path));
    }
    files.push(load_filter_file(
        FilterSource::Project,
        &workspace.root.join(".justless.toml"),
    ));

    let mut checked_files = Vec::with_capacity(files.len());
    let mut errors = Vec::new();
    let mut total_rules = 0usize;

    for file in files {
        let path_str = file.path.display().to_string();
        if let Some(message) = file.parse_error {
            errors.push(CheckError {
                source: file.source,
                path: path_str.clone(),
                rule_index: None,
                command: None,
                message,
            });
            checked_files.push(CheckedFile {
                source: file.source,
                path: path_str,
                exists: file.exists,
                rule_count: 0,
                valid: false,
            });
            continue;
        }

        let rule_count = file.rules.len();
        total_rules += rule_count;
        let mut file_valid = true;
        for (index, rule) in file.rules.iter().enumerate() {
            if let Err(error) = rule.compile() {
                file_valid = false;
                errors.push(CheckError {
                    source: file.source,
                    path: path_str.clone(),
                    rule_index: Some(index),
                    command: (!rule.command.is_empty()).then(|| rule.command.clone()),
                    message: format!("{error:#}"),
                });
            }
        }
        checked_files.push(CheckedFile {
            source: file.source,
            path: path_str,
            exists: file.exists,
            rule_count,
            valid: file_valid,
        });
    }

    CheckReport {
        valid: errors.is_empty(),
        checked_files,
        rule_count: total_rules,
        errors,
    }
}

fn render_check_text(report: &CheckReport) -> String {
    let mut out = String::new();
    for file in &report.checked_files {
        let status = if !file.exists {
            "absent"
        } else if file.valid {
            "ok"
        } else {
            "invalid"
        };
        let _ = writeln!(
            out,
            "  [{:<7}] {:<7} {} ({} {})",
            file.source.label(),
            status,
            file.path,
            file.rule_count,
            if file.rule_count == 1 {
                "rule"
            } else {
                "rules"
            }
        );
    }
    if report.valid {
        let _ = writeln!(
            out,
            "Filter check passed: {} {} validated across {} {}.",
            report.rule_count,
            if report.rule_count == 1 {
                "rule"
            } else {
                "rules"
            },
            report.checked_files.len(),
            if report.checked_files.len() == 1 {
                "file"
            } else {
                "files"
            }
        );
    } else {
        let _ = writeln!(
            out,
            "Filter check failed with {} {}:",
            report.errors.len(),
            if report.errors.len() == 1 {
                "error"
            } else {
                "errors"
            }
        );
        for error in &report.errors {
            let _ = writeln!(out, "  - {}", format_check_error(error));
        }
    }
    out
}

fn format_check_error(error: &CheckError) -> String {
    match (error.rule_index, error.command.as_deref()) {
        (Some(index), Some(cmd)) => format!(
            "{} ({} rule #{} `{}`): {}",
            error.path,
            error.source.label(),
            index + 1,
            format_command(cmd),
            error.message
        ),
        (Some(index), None) => format!(
            "{} ({} rule #{}): {}",
            error.path,
            error.source.label(),
            index + 1,
            error.message
        ),
        (None, _) => format!(
            "{} ({}): {}",
            error.path,
            error.source.label(),
            error.message
        ),
    }
}

fn run_check(
    workspace: &Workspace,
    user_path: Option<&Path>,
    as_json: bool,
    stdout: &mut impl Write,
) -> Result<()> {
    let report = build_check_report(workspace, user_path);
    if as_json {
        writeln!(stdout, "{}", serde_json::to_string_pretty(&report)?)?;
    } else {
        write!(stdout, "{}", render_check_text(&report))?;
    }
    if !report.valid {
        let details = report
            .errors
            .iter()
            .map(format_check_error)
            .collect::<Vec<_>>()
            .join("; ");
        bail!(
            "filter configuration check failed ({} {}): {details}",
            report.errors.len(),
            if report.errors.len() == 1 {
                "error"
            } else {
                "errors"
            }
        );
    }
    Ok(())
}

/// Mirror `Selection::for_run`'s custom-rule precedence so `filters test` can
/// identify the exact user or project rule that matched.
fn match_custom_rule<'a>(args: &[OsString], rules: &'a [TaggedRule]) -> Option<&'a TaggedRule> {
    let raw: Vec<_> = args.iter().map(|arg| arg.to_str().unwrap_or("")).collect();
    let slice = hook_effective_slice(&raw).unwrap_or(&raw);
    fn normalize_first<'b>(input: &[&'b str]) -> Option<Vec<&'b str>> {
        match input.first() {
            Some(&first)
                if first == ".." || first.as_bytes().iter().any(|&b| b == b'/' || b == b'\\') =>
            {
                let mut v = input.to_vec();
                v[0] = Path::new(first)
                    .file_name()
                    .and_then(|part| part.to_str())
                    .unwrap_or("");
                Some(v)
            }
            _ => None,
        }
    }
    let normalized_vec = normalize_first(slice);
    let words: &[&str] = normalized_vec.as_deref().unwrap_or(slice);
    let unwrapped_raw = unwrap_tool(words);
    let unwrapped_vec = normalize_first(unwrapped_raw);
    let unwrapped: &[&str] = unwrapped_vec.as_deref().unwrap_or(unwrapped_raw);
    let matches_prefix = |haystack: &[&str], prefix: &[String]| {
        haystack.len() >= prefix.len()
            && haystack
                .iter()
                .zip(prefix)
                .all(|(word, expected)| *word == expected.as_str())
    };
    rules
        .iter()
        .filter_map(|tagged| {
            let prefix = &tagged.rule.command;
            if matches_prefix(words, prefix) {
                Some((tagged, prefix.len(), 1u8))
            } else if unwrapped != words && matches_prefix(unwrapped, prefix) {
                Some((tagged, prefix.len(), 0u8))
            } else {
                None
            }
        })
        .max_by_key(|&(_, len, direct)| (len, direct))
        .map(|(tagged, _, _)| tagged)
}

/// Normalized deduplication key matching `justless_shell::filters::LineFilter`.
fn normalized_dedup_key(line: &str) -> Cow<'_, str> {
    let base = log_dedup_key(line);
    static VOLATILE_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i-u)[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}|0x[0-9a-f]+|[0-9]+(?:\.[0-9]+)?",
        )
        .expect("normalized dedup regex")
    });
    VOLATILE_TOKEN.replace_all(base, "#")
}

/// Exact line-accounting mirror of `justless_shell::filters::LineFilter::observe`
/// so `filters test` can report exact omitted, duplicate, transformed and
/// retained line counts without modifying `justless_shell`.
#[derive(Default)]
struct LineAccounting {
    retained: usize,
    omitted: usize,
    duplicate: usize,
    transformed: usize,
    last: String,
    evidence_until: usize,
    invalid: bool,
}

impl LineAccounting {
    fn observe(&mut self, config: &Selection, text: &str, n: usize) {
        if self.invalid || !config.has_line_filter() {
            return;
        }
        if text.len() >= 256 * 1024 || text.contains(['\0', '\u{fffd}']) {
            self.invalid = true;
            return;
        }
        let line = text.trim();
        if config.strip_empty && line.is_empty() {
            self.omitted += 1;
            return;
        }
        let js = config.profile == Some(Profile::JsTests);
        let error = diagnostic(line);
        let context = n <= self.evidence_until;
        if error {
            self.evidence_until = n.saturating_add(4);
        }
        if !error && !context {
            let success = js
                && (line.starts_with("PASS ")
                    || line.starts_with("(pass) ")
                    || line.starts_with("✓ ")
                    || line.starts_with("✔ ")
                    || line.starts_with("√ ")
                    || line.starts_with("ok ")
                        && line[3..].starts_with(|c: char| c.is_ascii_digit()));
            let dropped_by_keep = config.keep.as_ref().is_some_and(|r| !r.is_match(line));
            if success || dropped_by_keep || config.omit.as_ref().is_some_and(|r| r.is_match(line))
            {
                self.omitted += 1;
                self.last.clear();
                return;
            }
        }
        let mut owned: Cow<'_, str> = Cow::Borrowed(text);
        let mut replaced_changed = false;
        if !config.replace.is_empty() {
            let has_nl = owned.ends_with('\n');
            let body = owned.strip_suffix('\n').unwrap_or(&owned);
            let mut current: Cow<'_, str> = Cow::Borrowed(body);
            for (re, with) in &config.replace {
                if let Cow::Owned(replaced) = re.replace_all(&current, with.as_str()) {
                    current = Cow::Owned(replaced);
                    replaced_changed = true;
                }
            }
            if replaced_changed {
                let mut rebuilt = current.into_owned();
                if has_nl {
                    rebuilt.push('\n');
                }
                owned = Cow::Owned(rebuilt);
            }
        }
        let dedup_key: Option<Cow<'_, str>> = match config.dedupe {
            DedupeMode::Normalized => Some(normalized_dedup_key(owned.trim())),
            DedupeMode::Exact => Some(Cow::Borrowed(owned.trim())),
            DedupeMode::Off if config.profile == Some(Profile::Logs) => {
                Some(Cow::Borrowed(log_dedup_key(owned.trim())))
            }
            DedupeMode::Off => None,
        };
        if let Some(key) = dedup_key {
            if !error && !context && !key.is_empty() && key.as_ref() == self.last {
                self.duplicate += 1;
                return;
            }
            self.last.clear();
            self.last.push_str(key.as_ref());
        }
        if replaced_changed {
            self.transformed += 1;
        }
        if let Some(max_line) = config.max_line_bytes {
            let body = owned.strip_suffix('\n').unwrap_or(&owned);
            if body.len() > max_line {
                self.transformed += 1;
            }
        }
        self.retained += 1;
    }
}

fn read_bounded(mut reader: impl Read, cap: u64, label: &str) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader
        .by_ref()
        .take(cap.saturating_add(1))
        .read_to_end(&mut bytes)
        .with_context(|| format!("read {label}"))?;
    ensure!(
        bytes.len() as u64 <= cap,
        "{label} exceeds {} limit",
        human_bytes(cap)
    );
    Ok(bytes)
}

fn run_test(
    workspace: &Workspace,
    user_path: Option<&Path>,
    sub: &ArgMatches,
    as_json: bool,
    stdin: &mut impl Read,
    stdout: &mut impl Write,
) -> Result<()> {
    let user_file = user_path.map(|path| load_filter_file(FilterSource::User, path));
    let project_path = workspace.root.join(".justless.toml");
    let project_file = load_filter_file(FilterSource::Project, &project_path);

    if let Some(file) = &user_file
        && let Some(error) = &file.parse_error
    {
        bail!("read {}: {error}", file.path.display());
    }
    if let Some(error) = &project_file.parse_error {
        bail!("read {}: {error}", project_file.path.display());
    }

    let mut tagged_rules = Vec::new();
    if let Some(file) = user_file {
        for (index, rule) in file.rules.into_iter().enumerate() {
            rule.compile().with_context(|| {
                format!(
                    "invalid user filter #{} in {}",
                    index + 1,
                    file.path.display()
                )
            })?;
            tagged_rules.push(TaggedRule {
                source: FilterSource::User,
                index,
                rule,
            });
        }
    }
    for (index, rule) in project_file.rules.into_iter().enumerate() {
        rule.compile().with_context(|| {
            format!(
                "invalid project filter #{} in {}",
                index + 1,
                project_file.path.display()
            )
        })?;
        tagged_rules.push(TaggedRule {
            source: FilterSource::Project,
            index,
            rule,
        });
    }
    let merged_rules: Vec<Rule> = tagged_rules
        .iter()
        .map(|tagged| tagged.rule.clone())
        .collect();

    let default_budget = project_file
        .max_output_bytes
        .unwrap_or_else(|| Settings::default().max_output_bytes);
    let budget = if sub.is_present("budget") {
        let value = sub.value_of_t::<usize>("budget")?;
        ensure!(
            value >= MIN_TEST_BUDGET,
            "--budget expects a number of at least {MIN_TEST_BUDGET}"
        );
        value
    } else {
        default_budget
    };

    let explicit_status = if sub.is_present("status") {
        Some(sub.value_of_t::<i32>("status")?)
    } else {
        None
    };

    let explicit_command: Option<Vec<OsString>> = sub
        .values_of_os("command")
        .map(|values| values.map(OsString::from).collect());

    let (raw_input, status, command_args, input_source) = if let Some(run_id) = sub.value_of("run")
    {
        let stream_name = sub.value_of("stream").unwrap_or("stdout");
        let (owner, directory, run) = capture::locate_run(workspace, run_id)?;
        let stream_path = directory.join(stream_name);
        let file = open_regular(&stream_path)
            .with_context(|| format!("open archived {stream_name} stream for {run_id}"))?;
        let target_ws = owner.as_ref().unwrap_or(workspace);
        let redactor = redact::for_workspace(target_ws);
        let reader = redact::Reader::new(file, redactor);
        let bytes = read_bounded(
            reader,
            MAX_TEST_INPUT_BYTES,
            &format!("archived {stream_name} stream for {run_id}"),
        )?;
        let command = match explicit_command {
            Some(args) => args,
            None => {
                ensure!(
                    !run.argv.is_empty(),
                    "run {run_id} has no recorded argv; pass -- CMD..."
                );
                run.argv.into_iter().map(OsString::from).collect()
            }
        };
        let status = explicit_status.unwrap_or(run.status);
        (
            bytes,
            status,
            command,
            format!("run:{run_id}:{stream_name}"),
        )
    } else if let Some(input_os) = sub.value_of_os("input") {
        let path = Path::new(input_os);
        let bytes = read_regular_capped(path, MAX_TEST_INPUT_BYTES)
            .with_context(|| format!("read {}", path.display()))?;
        let command = explicit_command.context("missing command after --")?;
        let status = explicit_status.unwrap_or(0);
        (bytes, status, command, format!("file:{}", path.display()))
    } else {
        let bytes = read_bounded(stdin, MAX_TEST_INPUT_BYTES, "stdin")?;
        let command = explicit_command.context("missing command after --")?;
        let status = explicit_status.unwrap_or(0);
        (bytes, status, command, "stdin".to_owned())
    };

    let matched_custom = match_custom_rule(&command_args, &tagged_rules);
    let selection = Selection::for_run(&command_args, &merged_rules)?;
    let effective = selection.for_status(status);

    let status_branch = if selection.custom {
        if status == 0 && selection.on_success.is_some() {
            StatusBranch::OnSuccess
        } else if status != 0 && selection.on_failure.is_some() {
            StatusBranch::OnFailure
        } else {
            StatusBranch::Base
        }
    } else {
        StatusBranch::Base
    };

    let matched_kind = if selection.custom {
        MatchedKind::Custom
    } else if selection.built_in
        || matches!(selection.profile, Some(Profile::JsTests | Profile::Logs))
    {
        MatchedKind::BuiltIn
    } else {
        MatchedKind::None
    };

    let mut filter = LineFilter::new(&effective, budget);
    let mut stats = LineAccounting::default();
    for (idx, raw_line) in raw_input.split_inclusive(|&byte| byte == b'\n').enumerate() {
        let line_no = idx + 1;
        let text = String::from_utf8_lossy(raw_line);
        let clean = strip_ansi_cow(&text);
        filter.observe(&clean, line_no);
        stats.observe(&effective, &clean, line_no);
    }

    let raw_bytes = raw_input.len();
    let result = filter.finish(status);
    let on_empty_suppressed = selection.custom
        && status != 0
        && stats.retained == 0
        && stats.omitted > 0
        && selection.on_empty.is_some()
        && !effective.on_empty_on_failure
        && result.is_none();

    let (filter_applied, whole, filtered_bytes, preview, reason) = match result {
        Some((bytes, whole)) => {
            let len = bytes.len();
            let text = String::from_utf8_lossy(&bytes).into_owned();
            (true, whole, len, text, None)
        }
        None => {
            let reason = if !effective.has_line_filter() {
                "no active line filter for this command"
            } else if stats.invalid {
                "input contains binary data or a line >= 256 KiB"
            } else if stats.retained == 0 && stats.omitted > 0 && status != 0 {
                "all lines filtered on nonzero exit; original output kept to avoid masking failure"
            } else {
                "no lines were omitted, deduplicated, transformed, or windowed"
            };
            (
                false,
                true,
                raw_bytes,
                String::from_utf8_lossy(&raw_input).into_owned(),
                Some(reason.to_owned()),
            )
        }
    };

    let saved_bytes = raw_bytes as i64 - filtered_bytes as i64;
    let saved_percent = rounded(signed_percent(saved_bytes, raw_bytes as u64));

    let report = TestReport {
        command: command_args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect(),
        matched_kind,
        matched_source: matched_custom.map(|tagged| tagged.source),
        matched_rule_index: matched_custom.map(|tagged| tagged.index),
        matched_command: matched_custom.map(|tagged| tagged.rule.command.clone()),
        profile: selection.profile.map(Profile::label),
        status,
        status_branch,
        budget_bytes: budget,
        input_source,
        filter_applied,
        whole,
        on_empty_suppressed,
        reason,
        raw_bytes,
        filtered_bytes,
        saved_bytes,
        saved_percent,
        retained: stats.retained,
        omitted: stats.omitted,
        duplicate: stats.duplicate,
        transformed: stats.transformed,
        preview,
    };

    if as_json {
        writeln!(stdout, "{}", serde_json::to_string_pretty(&report)?)?;
    } else {
        write!(stdout, "{}", render_test_text(&report))?;
    }
    Ok(())
}

fn render_test_text(report: &TestReport) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "Command: {}", format_command(&report.command));
    match report.matched_kind {
        MatchedKind::Custom => {
            let source = report.matched_source.map_or("custom", FilterSource::label);
            let num = report.matched_rule_index.map_or(0, |index| index + 1);
            let matched = report
                .matched_command
                .as_deref()
                .map_or_else(|| "?".to_owned(), format_command);
            let _ = writeln!(out, "Match:   custom ({source} rule #{num}: {matched})");
        }
        MatchedKind::BuiltIn => {
            if let Some(profile) = report.profile {
                let _ = writeln!(out, "Match:   built-in (profile: {profile})");
            } else {
                let _ = writeln!(out, "Match:   built-in (progress filter)");
            }
        }
        MatchedKind::None => {
            if let Some(profile) = report.profile {
                let _ = writeln!(
                    out,
                    "Match:   none (no line filter; command profile: {profile})"
                );
            } else {
                let _ = writeln!(out, "Match:   none");
            }
        }
    }
    let _ = writeln!(
        out,
        "Branch:  {} (exit status {})",
        report.status_branch.label(),
        report.status
    );
    let _ = writeln!(
        out,
        "Input:   {} (budget {})",
        report.input_source,
        human_bytes(report.budget_bytes as u64)
    );
    let _ = write!(
        out,
        "Metrics: {} -> {} (saved {}, {:.1}%)",
        human_bytes(report.raw_bytes as u64),
        human_bytes(report.filtered_bytes as u64),
        signed_bytes(report.saved_bytes),
        report.saved_percent
    );
    if let Some(reason) = &report.reason {
        let _ = write!(out, " [not applied: {reason}]");
    }
    out.push('\n');
    let _ = writeln!(
        out,
        "Counts:  {} retained, {} omitted, {} duplicate, {} transformed",
        report.retained, report.omitted, report.duplicate, report.transformed
    );
    if report.filter_applied {
        let _ = writeln!(out, "Preview:");
    } else {
        let _ = writeln!(out, "Preview (unmodified):");
    }
    out.push_str(&report.preview);
    if !report.preview.is_empty() && !report.preview.ends_with('\n') {
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::io::Cursor;
    use std::sync::Mutex;

    /// Serialize tests that exercise `capture::record` / `redact::for_workspace`
    /// because `justless_core::redact` caches its active key path in a
    /// process-global `OnceLock`.
    static ARCHIVE_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn test_workspace(root: &Path) -> Workspace {
        Workspace {
            root: root.to_path_buf(),
            cwd: root.to_path_buf(),
            state: root.join(".justless"),
            origin: root.to_path_buf(),
        }
    }

    fn exec_cli(
        workspace: &Workspace,
        user_path: Option<&Path>,
        args: &[&str],
        stdin_bytes: &[u8],
    ) -> Result<String> {
        let mut argv = vec!["filters"];
        argv.extend_from_slice(args);
        let matches = command()
            .try_get_matches_from(argv)
            .context("parse filters CLI args")?;
        let mut stdin = Cursor::new(stdin_bytes);
        let mut stdout = Vec::new();
        run_with(workspace, &matches, user_path, &mut stdin, &mut stdout)?;
        Ok(String::from_utf8(stdout).expect("utf-8 output"))
    }

    fn snapshot_tree(dir: &Path) -> Vec<(PathBuf, u64)> {
        fn walk(base: &Path, current: &Path, out: &mut Vec<(PathBuf, u64)>) {
            let Ok(entries) = fs::read_dir(current) else {
                return;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let rel = path.strip_prefix(base).unwrap().to_path_buf();
                let meta = fs::symlink_metadata(&path).unwrap();
                if meta.is_dir() {
                    out.push((rel, 0));
                    walk(base, &path, out);
                } else {
                    out.push((rel, meta.len()));
                }
            }
        }
        let mut out = Vec::new();
        walk(dir, dir, &mut out);
        out.sort();
        out
    }

    #[test]
    fn list_empty_reports_zero_custom_rules_precedence_and_builtin_progress_count() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let ws = test_workspace(&root);
        let missing_user = root.join("nonexistent-user-filters.toml");

        // Default invocation without subcommand lists rules.
        let text = exec_cli(&ws, Some(&missing_user), &[], b"").unwrap();
        assert!(text.contains("Custom filters: 0 configured"), "{text}");
        assert!(text.contains("Built-in progress filters: 50"), "{text}");
        assert!(
            text.contains("project overrides user on equal command length"),
            "{text}"
        );
        assert!(text.contains("longest command prefix wins"), "{text}");
        assert!(
            text.contains("custom rules override built-in progress rules"),
            "{text}"
        );

        let json_raw = exec_cli(&ws, Some(&missing_user), &["list", "--json"], b"").unwrap();
        let json: Value = serde_json::from_str(&json_raw).unwrap();
        assert_eq!(json["custom_rule_count"], 0);
        assert_eq!(json["user_rule_count"], 0);
        assert_eq!(json["project_rule_count"], 0);
        assert_eq!(json["builtin_progress_count"], 50);
        assert_eq!(json["builtin_routed_count"], known::ROUTED.len());
        assert_eq!(json["rules"].as_array().unwrap().len(), 0);
        assert!(!root.join(".justless").exists());
    }

    #[test]
    fn list_shows_user_and_project_rules_active_fields_and_override_status() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let project = base.join("repo");
        fs::create_dir_all(&project).unwrap();
        let user_filters = base.join("user-filters.toml");

        fs::write(
            &user_filters,
            r#"
[[filters]]
command = ["mytool"]
omit = "^DEBUG "
on_empty = "all clear"

[[filters]]
command = ["global-only"]
dedupe = "exact"
max_line_bytes = 120
"#,
        )
        .unwrap();

        fs::write(
            project.join(".justless.toml"),
            r#"
[[filters]]
command = ["mytool"]
omit = "^TRACE "
keep = "^(INFO|WARN|ERROR)"
strip_empty = true
head = 5
tail = 3
replace = [{ pattern = "^INFO: ", with = "" }]

[filters.on_success]
dedupe = "normalized"
on_empty = "ok"

[filters.on_failure]
dedupe = "off"
tail = 20
"#,
        )
        .unwrap();

        let ws = test_workspace(&project);
        let text = exec_cli(&ws, Some(&user_filters), &["list"], b"").unwrap();
        assert!(
            text.contains("Custom filters: 3 configured (2 user, 1 project)"),
            "{text}"
        );
        assert!(text.contains("[user #1]"), "{text}");
        assert!(text.contains("[overridden by project]"), "{text}");
        assert!(text.contains("[user #2]"), "{text}");
        assert!(text.contains("dedupe=exact"), "{text}");
        assert!(text.contains("max_line_bytes=120"), "{text}");
        assert!(text.contains("[project #1]"), "{text}");
        assert!(text.contains("strip_empty"), "{text}");
        assert!(text.contains("on_success(on_empty, dedupe)"), "{text}");
        assert!(text.contains("on_failure(dedupe, tail)"), "{text}");

        let json_raw = exec_cli(&ws, Some(&user_filters), &["list", "--json"], b"").unwrap();
        let json: Value = serde_json::from_str(&json_raw).unwrap();
        assert_eq!(json["custom_rule_count"], 3);
        assert_eq!(json["user_rule_count"], 2);
        assert_eq!(json["project_rule_count"], 1);
        let rules = json["rules"].as_array().unwrap();
        assert_eq!(rules.len(), 3);
        assert_eq!(rules[0]["source"], "user");
        assert_eq!(rules[0]["command"], serde_json::json!(["mytool"]));
        assert_eq!(rules[0]["shadowed_by_project"], true);
        assert_eq!(
            rules[0]["active_fields"],
            serde_json::json!(["omit", "on_empty"])
        );
        assert_eq!(rules[1]["source"], "user");
        assert_eq!(rules[1]["shadowed_by_project"], false);
        assert_eq!(rules[1]["dedupe"], "exact");
        assert_eq!(rules[2]["source"], "project");
        assert_eq!(
            rules[2]["active_fields"],
            serde_json::json!([
                "omit",
                "keep",
                "replace",
                "head",
                "tail",
                "strip_empty",
                "on_success",
                "on_failure"
            ])
        );
        assert!(!project.join(".justless").exists());
    }

    #[test]
    fn check_passes_on_valid_exit_aware_rules_and_reports_exact_errors_on_invalid_configs() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let project = base.join("repo");
        fs::create_dir_all(&project).unwrap();
        let user_filters = base.join("filters.toml");

        fs::write(
            &user_filters,
            r#"
[[filters]]
command = ["mytool"]
omit = "^TRACE "
strip_empty = true
dedupe = "normalized"
head = 4
tail = 2
on_empty = "clean"

[filters.on_success]
dedupe = "normalized"
head = 2

[filters.on_failure]
dedupe = "off"
tail = 10
on_empty = "failed with trace only"
"#,
        )
        .unwrap();
        fs::write(
            project.join(".justless.toml"),
            r#"
[[filters]]
command = ["mytool", "build"]
keep = "^(WARN|ERROR|Summary)"
max_line_bytes = 80
"#,
        )
        .unwrap();

        let ws = test_workspace(&project);
        let ok_text = exec_cli(&ws, Some(&user_filters), &["check"], b"").unwrap();
        assert!(
            ok_text.contains("Filter check passed: 2 rules validated"),
            "{ok_text}"
        );

        let ok_json_raw = exec_cli(&ws, Some(&user_filters), &["check", "--json"], b"").unwrap();
        let ok_json: Value = serde_json::from_str(&ok_json_raw).unwrap();
        assert_eq!(ok_json["valid"], true);
        assert_eq!(ok_json["rule_count"], 2);
        assert_eq!(ok_json["checked_files"].as_array().unwrap().len(), 2);
        assert_eq!(ok_json["errors"].as_array().unwrap().len(), 0);

        // Invalid regex in user filters + invalid max_line_bytes & empty-matching regex in project.
        fs::write(
            &user_filters,
            r#"
[[filters]]
command = ["bad-regex"]
omit = "[unclosed"
"#,
        )
        .unwrap();
        fs::write(
            project.join(".justless.toml"),
            r#"
[[filters]]
command = ["too-short"]
max_line_bytes = 8

[[filters]]
command = ["empty-match"]
[filters.on_failure]
keep = ".*"
"#,
        )
        .unwrap();

        let matches = command()
            .try_get_matches_from(["filters", "check", "--json"])
            .unwrap();
        let mut stdout = Vec::new();
        let err = run_with(
            &ws,
            &matches,
            Some(&user_filters),
            &mut Cursor::new(b""),
            &mut stdout,
        )
        .unwrap_err();
        let err_msg = format!("{err:#}");
        assert!(err_msg.contains("bad-regex"), "{err_msg}");
        assert!(err_msg.contains("too-short"), "{err_msg}");
        assert!(err_msg.contains("empty-match"), "{err_msg}");

        let bad_json: Value = serde_json::from_slice(&stdout).unwrap();
        assert_eq!(bad_json["valid"], false);
        assert_eq!(bad_json["rule_count"], 3);
        let errors = bad_json["errors"].as_array().unwrap();
        assert_eq!(errors.len(), 3, "{bad_json}");
        assert_eq!(errors[0]["source"], "user");
        assert_eq!(errors[0]["rule_index"], 0);
        assert_eq!(errors[0]["command"], serde_json::json!(["bad-regex"]));
        assert!(
            errors[0]["message"]
                .as_str()
                .unwrap()
                .contains("invalid filters.omit regex"),
            "{}",
            errors[0]
        );
        assert_eq!(errors[1]["source"], "project");
        assert_eq!(errors[1]["rule_index"], 0);
        assert!(
            errors[1]["message"]
                .as_str()
                .unwrap()
                .contains("max_line_bytes must be at least 16"),
            "{}",
            errors[1]
        );
        assert_eq!(errors[2]["source"], "project");
        assert_eq!(errors[2]["rule_index"], 1);
        assert!(
            errors[2]["message"]
                .as_str()
                .unwrap()
                .contains("must not match empty text"),
            "{}",
            errors[2]
        );

        // Malformed TOML in project still checks user file independently without panicking.
        fs::write(project.join(".justless.toml"), "[[filters\ncommand = [").unwrap();
        let mut malformed_out = Vec::new();
        let malformed_err = run_with(
            &ws,
            &matches,
            Some(&user_filters),
            &mut Cursor::new(b""),
            &mut malformed_out,
        )
        .unwrap_err();
        assert!(
            format!("{malformed_err:#}").contains(".justless.toml"),
            "{malformed_err:#}"
        );
        let malformed_json: Value = serde_json::from_slice(&malformed_out).unwrap();
        assert_eq!(malformed_json["valid"], false);
        let malformed_errors = malformed_json["errors"].as_array().unwrap();
        assert_eq!(malformed_errors.len(), 2);
        assert_eq!(malformed_errors[0]["source"], "user");
        assert_eq!(malformed_errors[1]["source"], "project");
        assert!(malformed_errors[1]["rule_index"].is_null());
        assert!(!project.join(".justless").exists());
    }

    #[test]
    fn test_subcommand_dry_runs_input_file_stdin_and_builtin_without_creating_state() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let project = base.join("repo");
        fs::create_dir_all(&project).unwrap();
        let user_filters = base.join("filters.toml");

        fs::write(
            &user_filters,
            r#"
[[filters]]
command = ["mytool"]
omit = "^USER_NOISE "
"#,
        )
        .unwrap();
        fs::write(
            project.join(".justless.toml"),
            r#"
[[filters]]
command = ["mytool", "build"]
omit = "^DEBUG "
replace = [{ pattern = "^INFO: ", with = "" }]
dedupe = "exact"
max_line_bytes = 32
"#,
        )
        .unwrap();

        let sample_path = base.join("sample.log");
        let sample = concat!(
            "DEBUG skip 1\n",
            "DEBUG skip 2\n",
            "INFO: step alpha\n",
            "INFO: step alpha\n",
            "INFO: a very long message that exceeds thirty two bytes cleanly\n",
            "Summary: done\n",
        );
        fs::write(&sample_path, sample).unwrap();

        let ws = test_workspace(&project);
        let json_raw = exec_cli(
            &ws,
            Some(&user_filters),
            &[
                "test",
                "--input",
                sample_path.to_str().unwrap(),
                "--json",
                "--",
                "mytool",
                "build",
                "--release",
            ],
            b"",
        )
        .unwrap();
        let json: Value = serde_json::from_str(&json_raw).unwrap();
        assert_eq!(json["matched_kind"], "custom");
        assert_eq!(json["matched_source"], "project");
        assert_eq!(json["matched_rule_index"], 0);
        assert_eq!(
            json["matched_command"],
            serde_json::json!(["mytool", "build"])
        );
        assert_eq!(json["status"], 0);
        assert_eq!(json["status_branch"], "base");
        assert_eq!(json["filter_applied"], true);
        assert_eq!(json["raw_bytes"], sample.len());
        assert_eq!(json["omitted"], 2);
        assert_eq!(json["duplicate"], 1);
        assert_eq!(json["transformed"], 3); // 2 INFO: replacements + 1 max_line_bytes truncation
        assert_eq!(json["retained"], 3);
        let preview = json["preview"].as_str().unwrap();
        assert!(
            preview.starts_with("[3 retained lines, 2 filtered, 1 repeats]\n"),
            "{preview}"
        );
        assert_eq!(json["filtered_bytes"], preview.len());
        assert_eq!(
            json["saved_bytes"],
            sample.len() as i64 - preview.len() as i64
        );

        // Built-in progress filter via stdin works with no matching custom rule.
        let pip_in = concat!(
            "Collecting requests\n",
            "Downloading requests-2.32.3-py3-none-any.whl\n",
            "Successfully installed requests-2.32.3\n",
        );
        let builtin_json_raw = exec_cli(
            &ws,
            Some(&user_filters),
            &["test", "--json", "--", "pip", "install", "requests"],
            pip_in.as_bytes(),
        )
        .unwrap();
        let builtin_json: Value = serde_json::from_str(&builtin_json_raw).unwrap();
        assert_eq!(builtin_json["matched_kind"], "built-in");
        assert_eq!(builtin_json["status_branch"], "base");
        assert_eq!(builtin_json["filter_applied"], true);
        assert_eq!(builtin_json["omitted"], 2);
        assert_eq!(builtin_json["retained"], 1);
        assert!(
            builtin_json["preview"]
                .as_str()
                .unwrap()
                .contains("Successfully installed requests-2.32.3")
        );

        // Refusing a non-regular file (directory) via --input.
        let dir_err = exec_cli(
            &ws,
            Some(&user_filters),
            &["test", "--input", project.to_str().unwrap(), "--", "mytool"],
            b"",
        )
        .unwrap_err();
        assert!(
            format!("{dir_err:#}").contains("not a regular file"),
            "{dir_err:#}"
        );

        // Zero side effects: .justless/ must not exist.
        assert!(!project.join(".justless").exists());
    }

    #[test]
    fn test_subcommand_against_archived_run_verifies_exit_branches_on_empty_suppression_and_readonly()
     {
        let _guard = ARCHIVE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let project = base.join("repo");
        fs::create_dir_all(&project).unwrap();
        let missing_user = base.join("missing-user.toml");

        // Record real archived runs before configuring custom filters so the
        // archived stdout holds the raw command output.
        let ws = test_workspace(&project);
        let mixed_output = concat!(
            "TRACE boot\n",
            "\n",
            "2026-11-25T10:00:01Z INFO synced item 1 in 10ms\n",
            "2026-11-25T10:00:02Z INFO synced item 2 in 12ms\n",
            "2026-11-25T10:00:03Z INFO synced item 3 in 14ms\n",
            "INFO step alpha\n",
            "INFO step beta\n",
            "INFO step gamma\n",
            "fatal crash\n",
        );
        let cmd: Vec<OsString> = ["mytool", "run"].iter().map(OsString::from).collect();
        let ok_rec = capture::record(
            &ws,
            &cmd,
            mixed_output.as_bytes(),
            0,
            4096,
            "test-session",
            &capture::Origin {
                command: "mytool run".into(),
                label: "mytool run".into(),
                note: "test fixture".into(),
                outline: None,
            },
        )
        .unwrap();
        let fail_rec = capture::record(
            &ws,
            &cmd,
            b"TRACE only noise 1\nTRACE only noise 2\n",
            1,
            4096,
            "test-session",
            &capture::Origin {
                command: "mytool run".into(),
                label: "mytool run".into(),
                note: "test fixture".into(),
                outline: None,
            },
        )
        .unwrap();

        // Also populate stderr on ok_rec to verify `--stream stderr`.
        fs::write(
            ws.state.join("runs").join(&ok_rec.run.id).join("stderr"),
            b"TRACE stderr noise\nerror: stderr detail\n",
        )
        .unwrap();

        // Configure exit-code-aware filter in `.justless.toml`.
        fs::write(
            project.join(".justless.toml"),
            r#"
[[filters]]
command = ["mytool"]
omit = "^TRACE "
strip_empty = true
on_empty = "all green"

[filters.on_success]
dedupe = "normalized"
head = 2

[filters.on_failure]
dedupe = "off"
tail = 2
"#,
        )
        .unwrap();

        let state_before = snapshot_tree(&ws.state);

        // 1. Exit 0 defaults from ok_rec -> triggers `on_success` (normalized dedupe + head=2).
        let ok_json_raw = exec_cli(
            &ws,
            Some(&missing_user),
            &[
                "test",
                "--run",
                &ok_rec.run.id,
                "--json",
                "--",
                "mytool",
                "run",
            ],
            b"",
        )
        .unwrap();
        let ok_json: Value = serde_json::from_str(&ok_json_raw).unwrap();
        assert_eq!(ok_json["matched_kind"], "custom");
        assert_eq!(ok_json["status"], 0);
        assert_eq!(ok_json["status_branch"], "on_success");
        assert_eq!(ok_json["filter_applied"], true);
        assert_eq!(ok_json["omitted"], 2); // TRACE boot + blank line
        assert_eq!(ok_json["duplicate"], 2); // 2 normalized timestamp repeats
        let ok_preview = ok_json["preview"].as_str().unwrap();
        assert!(ok_preview.contains("synced item 1"), "{ok_preview}");
        assert!(ok_preview.contains("INFO step alpha"), "{ok_preview}");
        assert!(
            ok_preview.contains("[… 3 more lines omitted …]"),
            "{ok_preview}"
        );
        assert!(!ok_preview.contains("fatal crash"), "{ok_preview}");

        // 2. Explicit `--status 1` override on ok_rec -> triggers `on_failure` (dedupe=off + tail=2).
        let fail_override_raw = exec_cli(
            &ws,
            Some(&missing_user),
            &[
                "test",
                "--run",
                &ok_rec.run.id,
                "--status",
                "1",
                "--json",
                "--",
                "mytool",
                "run",
            ],
            b"",
        )
        .unwrap();
        let fail_override: Value = serde_json::from_str(&fail_override_raw).unwrap();
        assert_eq!(fail_override["status"], 1);
        assert_eq!(fail_override["status_branch"], "on_failure");
        assert_eq!(fail_override["duplicate"], 0);
        let fail_preview = fail_override["preview"].as_str().unwrap();
        assert!(
            fail_preview.contains("INFO step gamma\nfatal crash\n"),
            "{fail_preview}"
        );
        assert!(
            fail_preview.contains("[… 5 earlier lines omitted …]"),
            "{fail_preview}"
        );

        // 3. `fail_rec` (recorded status 1) where every line is filtered: base `on_empty` MUST
        //    be suppressed on exit 1, keeping the original output unmodified!
        let suppressed_raw = exec_cli(
            &ws,
            Some(&missing_user),
            &[
                "test",
                "--run",
                &fail_rec.run.id,
                "--json",
                "--",
                "mytool",
                "run",
            ],
            b"",
        )
        .unwrap();
        let suppressed: Value = serde_json::from_str(&suppressed_raw).unwrap();
        assert_eq!(suppressed["status"], 1);
        assert_eq!(suppressed["status_branch"], "on_failure");
        assert_eq!(suppressed["filter_applied"], false);
        assert_eq!(suppressed["on_empty_suppressed"], true);
        assert_eq!(suppressed["omitted"], 2);
        assert_eq!(suppressed["retained"], 0);
        assert_eq!(suppressed["saved_bytes"], 0);
        assert_eq!(suppressed["saved_percent"], 0.0);
        assert_eq!(
            suppressed["preview"],
            "TRACE only noise 1\nTRACE only noise 2\n"
        );

        // 4. Same `fail_rec` with `--status 0` override -> base `on_empty` ("all green\n") applies!
        let on_empty_ok_raw = exec_cli(
            &ws,
            Some(&missing_user),
            &[
                "test",
                "--run",
                &fail_rec.run.id,
                "--status",
                "0",
                "--json",
                "--",
                "mytool",
                "run",
            ],
            b"",
        )
        .unwrap();
        let on_empty_ok: Value = serde_json::from_str(&on_empty_ok_raw).unwrap();
        assert_eq!(on_empty_ok["status"], 0);
        assert_eq!(on_empty_ok["filter_applied"], true);
        assert_eq!(on_empty_ok["on_empty_suppressed"], false);
        assert_eq!(on_empty_ok["preview"], "all green\n");
        assert!(on_empty_ok["saved_bytes"].as_i64().unwrap() > 0);

        // 5. `--stream stderr` reads the archived stderr stream cleanly.
        let stderr_text = exec_cli(
            &ws,
            Some(&missing_user),
            &[
                "test",
                "--run",
                &ok_rec.run.id,
                "--stream",
                "stderr",
                "--",
                "mytool",
                "run",
            ],
            b"",
        )
        .unwrap();
        assert!(
            stderr_text.contains("error: stderr detail"),
            "{stderr_text}"
        );
        assert!(!stderr_text.contains("TRACE stderr noise"), "{stderr_text}");

        // `.justless/` state must be byte-for-byte untouched (zero side effects).
        assert_eq!(snapshot_tree(&ws.state), state_before);
    }

    #[test]
    fn test_subcommand_precedence_wrappers_ansi_profiles_budget_and_none() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let project = base.join("repo");
        fs::create_dir_all(&project).unwrap();
        let user_filters = base.join("filters.toml");

        fs::write(
            &user_filters,
            r#"
[[filters]]
command = ["mytool"]
omit = "^USER_OMIT "

[[filters]]
command = ["mytool", "deploy"]
omit = "^DEPLOY_PROGRESS "

[[filters]]
command = ["pip"]
omit = "^CUSTOM_PIP "
"#,
        )
        .unwrap();
        fs::write(
            project.join(".justless.toml"),
            r#"
[[filters]]
command = ["mytool"]
omit = "^PROJECT_OMIT "

[[filters]]
command = ["strictfail"]
omit = "^TRACE "
[filters.on_failure]
on_empty = "failed with trace only"
"#,
        )
        .unwrap();

        let ws = test_workspace(&project);

        // 1. Equal command length: project overrides user.
        let equal_raw = exec_cli(
            &ws,
            Some(&user_filters),
            &["test", "--json", "--", "uv", "run", "mytool", "check"],
            b"\x1b[33mPROJECT_OMIT hidden\x1b[0m\nUSER_OMIT kept\n",
        )
        .unwrap();
        let equal: Value = serde_json::from_str(&equal_raw).unwrap();
        assert_eq!(equal["matched_kind"], "custom");
        assert_eq!(equal["matched_source"], "project");
        assert_eq!(equal["matched_command"], serde_json::json!(["mytool"]));
        assert_eq!(equal["omitted"], 1);
        assert!(
            equal["preview"]
                .as_str()
                .unwrap()
                .contains("USER_OMIT kept")
        );
        assert!(!equal["preview"].as_str().unwrap().contains("PROJECT_OMIT"));

        // 2. Longer prefix in user beats shorter prefix in project.
        let longer_raw = exec_cli(
            &ws,
            Some(&user_filters),
            &["test", "--json", "--", "mytool", "deploy", "--prod"],
            b"DEPLOY_PROGRESS 10%\nDEPLOY_PROGRESS 50%\nDeployed!\n",
        )
        .unwrap();
        let longer: Value = serde_json::from_str(&longer_raw).unwrap();
        assert_eq!(longer["matched_kind"], "custom");
        assert_eq!(longer["matched_source"], "user");
        assert_eq!(
            longer["matched_command"],
            serde_json::json!(["mytool", "deploy"])
        );
        assert_eq!(longer["omitted"], 2);

        // 3. Custom rule overrides built-in progress rule for `pip install`.
        let override_builtin_raw = exec_cli(
            &ws,
            Some(&user_filters),
            &["test", "--json", "--", "pip", "install", "requests"],
            b"CUSTOM_PIP skip\nCollecting requests\n",
        )
        .unwrap();
        let override_builtin: Value = serde_json::from_str(&override_builtin_raw).unwrap();
        assert_eq!(override_builtin["matched_kind"], "custom");
        assert_eq!(override_builtin["matched_source"], "user");
        assert_eq!(override_builtin["omitted"], 1);
        assert!(
            override_builtin["preview"]
                .as_str()
                .unwrap()
                .contains("Collecting requests")
        );

        // 4. Explicit `on_failure.on_empty` IS emitted on exit 1.
        let fail_empty_raw = exec_cli(
            &ws,
            Some(&user_filters),
            &["test", "--status", "1", "--json", "--", "strictfail"],
            b"TRACE only\n",
        )
        .unwrap();
        let fail_empty: Value = serde_json::from_str(&fail_empty_raw).unwrap();
        assert_eq!(fail_empty["status_branch"], "on_failure");
        assert_eq!(fail_empty["filter_applied"], true);
        assert_eq!(fail_empty["on_empty_suppressed"], false);
        assert_eq!(fail_empty["preview"], "failed with trace only\n");

        // 5. Built-in profile (`docker logs`) deduplicates timestamped repeats.
        let logs_raw = exec_cli(
            &ws,
            Some(&user_filters),
            &["test", "--json", "--", "docker", "logs", "web"],
            concat!(
                "2026-11-25T10:00:01Z GET /health 200\n",
                "2026-11-25T10:00:02Z GET /health 200\n",
                "2026-11-25T10:00:03Z GET /health 200\n",
                "2026-11-25T10:00:04Z ready\n",
            )
            .as_bytes(),
        )
        .unwrap();
        let logs: Value = serde_json::from_str(&logs_raw).unwrap();
        assert_eq!(logs["matched_kind"], "built-in");
        assert_eq!(logs["profile"], "container logs");
        assert_eq!(logs["duplicate"], 2);
        assert_eq!(logs["retained"], 2);

        // 6. Unmatched command reports `matched_kind = "none"` and leaves output untouched.
        let none_raw = exec_cli(
            &ws,
            Some(&user_filters),
            &["test", "--budget", "128", "--json", "--", "echo", "hello"],
            b"hello world\n",
        )
        .unwrap();
        let none: Value = serde_json::from_str(&none_raw).unwrap();
        assert_eq!(none["matched_kind"], "none");
        assert_eq!(none["filter_applied"], false);
        assert_eq!(none["budget_bytes"], 128);
        assert_eq!(none["saved_bytes"], 0);
        assert_eq!(none["saved_percent"], 0.0);
        assert_eq!(none["preview"], "hello world\n");

        // 7. Budget below minimum is rejected cleanly.
        let bad_budget = exec_cli(
            &ws,
            Some(&user_filters),
            &["test", "--budget", "10", "--", "echo", "hello"],
            b"hello\n",
        )
        .unwrap_err();
        assert!(
            format!("{bad_budget:#}").contains("--budget"),
            "{bad_budget:#}"
        );

        // 8. Bounded reader rejects oversized input without OOM.
        let oversized = vec![b'a'; 65];
        let cap_err = read_bounded(Cursor::new(oversized), 64, "stdin").unwrap_err();
        assert!(format!("{cap_err:#}").contains("exceeds"), "{cap_err:#}");

        assert!(!project.join(".justless").exists());
    }

    #[test]
    fn test_subcommand_redacts_secrets_in_archived_runs_and_defaults_command_from_argv() {
        let _guard = ARCHIVE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let project = base.join("repo");
        fs::create_dir_all(&project).unwrap();
        let missing_user = base.join("missing.toml");
        let ws = test_workspace(&project);

        let token = format!("ghp_{}", "aB1cD2eF3gH4iJ5kL6mN7oP8qR9sT0uV1wX2");
        let output = format!("DEBUG noise\nauth token: {token}\n");
        let cmd: Vec<OsString> = ["mytool", "auth"].iter().map(OsString::from).collect();
        let recorded = capture::record(
            &ws,
            &cmd,
            output.as_bytes(),
            0,
            4096,
            "redact-session",
            &capture::Origin {
                command: "mytool auth".into(),
                label: "mytool auth".into(),
                note: "test fixture".into(),
                outline: None,
            },
        )
        .unwrap();

        fs::write(
            project.join(".justless.toml"),
            "[[filters]]\ncommand = [\"mytool\"]\nomit = \"^DEBUG \"\n",
        )
        .unwrap();

        let state_before = snapshot_tree(&ws.state);

        // Omit `-- CMD`: falls back to recorded `run.argv`.
        let json_raw = exec_cli(
            &ws,
            Some(&missing_user),
            &["test", "--run", &recorded.run.id, "--json"],
            b"",
        )
        .unwrap();
        let json: Value = serde_json::from_str(&json_raw).unwrap();
        assert_eq!(json["command"], serde_json::json!(["mytool", "auth"]));
        assert_eq!(json["omitted"], 1);
        let preview = json["preview"].as_str().unwrap();
        assert!(!preview.contains(&token), "secret leaked: {preview}");
        assert!(preview.contains("[redacted:"), "{preview}");

        assert_eq!(snapshot_tree(&ws.state), state_before);
    }

    #[cfg(unix)]
    #[test]
    fn check_rejects_symlinks_and_test_rejects_fifo_input() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let project = base.join("repo");
        fs::create_dir_all(&project).unwrap();

        let real_cfg = base.join("real.toml");
        fs::write(&real_cfg, "[[filters]]\ncommand = [\"a\"]\nomit = \"^x\"\n").unwrap();
        std::os::unix::fs::symlink(&real_cfg, project.join(".justless.toml")).unwrap();

        let ws = test_workspace(&project);
        let missing_user = base.join("missing.toml");
        let err = exec_cli(&ws, Some(&missing_user), &["check"], b"").unwrap_err();
        assert!(
            format!("{err:#}").contains("must be a regular file"),
            "{err:#}"
        );

        // Remove symlink config and test FIFO refusal on `--input`.
        fs::remove_file(project.join(".justless.toml")).unwrap();
        let fifo = base.join("input.fifo");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(status.success());
        let fifo_err = exec_cli(
            &ws,
            Some(&missing_user),
            &[
                "test",
                "--input",
                fifo.to_str().unwrap(),
                "--",
                "echo",
                "hi",
            ],
            b"",
        )
        .unwrap_err();
        assert!(
            format!("{fifo_err:#}").contains("not a regular file"),
            "{fifo_err:#}"
        );
        assert!(!project.join(".justless").exists());
    }
}
