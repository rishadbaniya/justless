//! `justless filters`: inspect (`list`, `show`), export (`eject`), validate
//! (`check`) and dry-run (`test`) user-global, project-local and built-in
//! command output filters.
//!
//! Strictly local and read-only: never makes network calls, never creates
//! `.justless/` and never writes configuration, run records or recall logs.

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
use justless_core::view_util::{program_name, strip_ansi_cow};
use justless_core::workspace::{
    DedupeMode, OutcomeRule, ReplaceRule, Rule, Settings, Workspace, user_filters_path,
};
use justless_reports::gitview;
use justless_reports::inventory::{self, ExtraInventory};
use justless_reports::lint;
use justless_reports::summary;
use justless_shell::filters::{
    LineFilter, Profile, Selection, diagnostic, json_output, legacy_hook, log_dedup_key, profile,
    unwrap_tool,
};
use justless_shell::known;
use justless_shell::search_cli;
use justless_shell::wrappers::{hook_effective, hook_effective_slice};
use justless_state::capture;

/// Maximum TOML configuration file size read by `filters` subcommands.
const MAX_CONFIG_BYTES: u64 = 4 * 1024 * 1024;

/// Maximum input bytes read by `filters test` (from stdin, `--input` or `--run`).
const MAX_TEST_INPUT_BYTES: u64 = 16 * 1024 * 1024;

/// Minimum preview byte budget accepted by `filters test --budget`.
const MIN_TEST_BUDGET: usize = 64;

const PRECEDENCE_NOTE: &str = "project overrides user on equal command length; longest command prefix wins; custom rules override built-in progress rules";

/// Built-in progress-filtered commands in `justless_shell::known` that are not
/// auto-routed by `known::ROUTED`.
const EXTRA_PROGRESS_PROBES: &[&[&str]] = &[
    &["cargo", "fetch"],
    &["cargo", "update"],
    &["pnpm", "update"],
    &["pnpm", "up"],
    &["uv", "pip", "sync"],
    &["go", "mod", "download"],
    &["go", "get"],
    &["rustup", "update"],
    &["git", "push"],
    &["git", "pull"],
    &["git", "fetch"],
    &["git", "clone"],
    &["oc", "rollout", "status"],
];

/// Machine-format, watch, or interactive flags that keep hooks from routing a
/// command (mirroring `justless_hooks::agents::supported_command`).
const HOOK_BLOCKED_FLAGS: &[&str] = &[
    "--watch",
    "--watchAll",
    "--pdb",
    "--trace",
    "--interactive",
    "--json",
    "-json",
    "--porcelain",
    "--message-format",
    "--pre",
    "--pre-glob",
    "--output",
    "--name-only",
    "--name-status",
    "--numstat",
    "--raw",
    "--files",
    "--files-with-matches",
    "--files-without-match",
    "-z",
    "--null",
    "-0",
    "--ext-diff",
    "--textconv",
];

/// Shell builtins and `justless` itself that hooks refuse to wrap via custom
/// rules or `route_commands` (mirroring `justless_hooks::rewrite::Routes`).
const DISALLOWED_ROUTE_PROGRAMS: &[&str] = &[
    "justless", "cd", "pushd", "popd", "export", "unset", "set", "source", ".", "eval", "exec",
    "exit", "return", "alias", "unalias", "hash", "builtin", "shift", "trap", "umask",
];

pub fn command() -> Command<'static> {
    Command::new("filters")
        .about("List, inspect, eject, validate, and dry-run custom and built-in output filters")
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
            Command::new("show")
                .about("Inspect the effective filter, shadowed rules, and hook routing for a command")
                .trailing_var_arg(true)
                .arg(Arg::new("json").long("json").help("Print a JSON report"))
                .arg(
                    Arg::new("command")
                        .required(true)
                        .multiple_values(true)
                        .allow_hyphen_values(true)
                        .allow_invalid_utf8(true)
                        .value_name("CMD [ARGS]"),
                ),
        )
        .subcommand(
            Command::new("eject")
                .about("Print a ready-to-paste [[filters]] TOML snippet for a command without modifying files")
                .trailing_var_arg(true)
                .arg(
                    Arg::new("command")
                        .required(true)
                        .multiple_values(true)
                        .allow_hyphen_values(true)
                        .allow_invalid_utf8(true)
                        .value_name("CMD [ARGS]"),
                ),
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
        Some(("show", sub)) => run_show(
            workspace,
            user_path,
            sub,
            top_json || sub.is_present("json"),
            stdout,
        ),
        Some(("eject", sub)) => run_eject(workspace, user_path, sub, stdout),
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
    exclude_commands: Vec<String>,
    route_commands: Vec<String>,
}

struct TaggedRule {
    source: FilterSource,
    path: PathBuf,
    index: usize,
    rule: Rule,
}

struct LoadedConfig {
    tagged_rules: Vec<TaggedRule>,
    default_budget: usize,
    exclude_commands: Vec<String>,
    route_commands: Vec<String>,
}

#[derive(Debug, Serialize)]
struct ReplaceSpec {
    pattern: String,
    with: String,
}

#[derive(Debug, Serialize)]
struct OutcomeSpec {
    #[serde(skip_serializing_if = "Option::is_none")]
    omit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    keep: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    replace: Option<Vec<ReplaceSpec>>,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    strip_empty: Option<bool>,
}

impl OutcomeSpec {
    fn from_outcome(outcome: &OutcomeRule) -> Self {
        Self {
            omit: outcome.omit.clone(),
            keep: outcome.keep.clone(),
            replace: outcome.replace.as_ref().map(|entries| {
                entries
                    .iter()
                    .map(|entry| ReplaceSpec {
                        pattern: entry.pattern.clone(),
                        with: entry.with.clone(),
                    })
                    .collect()
            }),
            max_line_bytes: outcome.max_line_bytes,
            on_empty: outcome.on_empty.clone(),
            dedupe: outcome.dedupe.map(dedupe_mode_name),
            head: outcome.head,
            tail: outcome.tail,
            strip_empty: outcome.strip_empty,
        }
    }
}

#[derive(Debug, Serialize)]
struct CustomRuleDetail {
    source: FilterSource,
    path: String,
    rule_index: usize,
    command: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    omit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    keep: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    replace: Vec<ReplaceSpec>,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    on_success: Option<OutcomeSpec>,
    #[serde(skip_serializing_if = "Option::is_none")]
    on_failure: Option<OutcomeSpec>,
}

impl CustomRuleDetail {
    fn from_tagged(tagged: &TaggedRule) -> Self {
        let rule = &tagged.rule;
        Self {
            source: tagged.source,
            path: tagged.path.display().to_string(),
            rule_index: tagged.index,
            command: rule.command.clone(),
            omit: rule.omit.clone(),
            keep: rule.keep.clone(),
            replace: rule
                .replace
                .iter()
                .map(|entry| ReplaceSpec {
                    pattern: entry.pattern.clone(),
                    with: entry.with.clone(),
                })
                .collect(),
            max_line_bytes: rule.max_line_bytes,
            on_empty: rule.on_empty.clone(),
            dedupe: rule
                .dedupe
                .filter(|mode| *mode != DedupeMode::Off)
                .map(dedupe_mode_name),
            head: rule.head,
            tail: rule.tail,
            strip_empty: rule.strip_empty,
            on_success: rule.on_success.as_ref().map(OutcomeSpec::from_outcome),
            on_failure: rule.on_failure.as_ref().map(OutcomeSpec::from_outcome),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum ShowMatchKind {
    CustomProject,
    CustomUser,
    BuiltinProgress,
    BuiltinProfile,
    None,
}

#[derive(Debug, Serialize)]
struct BuiltinProgressDetail {
    command: Vec<String>,
    omit: String,
}

#[derive(Debug, Serialize)]
struct ShadowedRule {
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<FilterSource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rule_index: Option<usize>,
    command: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    omit: Option<String>,
    reason: &'static str,
}

#[derive(Debug, Serialize)]
struct ShowReport {
    command: Vec<String>,
    match_kind: ShowMatchKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    custom_rule: Option<CustomRuleDetail>,
    #[serde(skip_serializing_if = "Option::is_none")]
    builtin_progress: Option<BuiltinProgressDetail>,
    #[serde(skip_serializing_if = "Option::is_none")]
    profile: Option<String>,
    shadowed: Vec<ShadowedRule>,
    routed_by_hooks: bool,
    known_routes: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    hook_route_reason: Option<String>,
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
    let empty_with = |exists: bool, parse_error: Option<String>| LoadedFile {
        source,
        path: path.to_path_buf(),
        exists,
        rules: Vec::new(),
        parse_error,
        max_output_bytes: None,
        exclude_commands: Vec::new(),
        route_commands: Vec::new(),
    };
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return empty_with(false, None),
        Err(error) => {
            return empty_with(
                true,
                Some(format!("read {} metadata: {error}", path.display())),
            );
        }
    };
    if !metadata.is_file() {
        return empty_with(
            true,
            Some(format!("{} must be a regular file", path.display())),
        );
    }
    if metadata.len() > MAX_CONFIG_BYTES {
        return empty_with(
            true,
            Some(format!(
                "{} exceeds {} config limit",
                path.display(),
                human_bytes(MAX_CONFIG_BYTES)
            )),
        );
    }
    let text = match read_regular_to_string_nofollow(path) {
        Ok(text) => text,
        Err(error) => {
            return empty_with(true, Some(format!("read {}: {error}", path.display())));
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
                exclude_commands: Vec::new(),
                route_commands: Vec::new(),
            },
            Err(error) => empty_with(true, Some(format!("{error}"))),
        },
        FilterSource::Project => match toml_edit::de::from_str::<Settings>(&text) {
            Ok(settings) => LoadedFile {
                source,
                path: path.to_path_buf(),
                exists: true,
                rules: settings.filters,
                parse_error: None,
                max_output_bytes: Some(settings.max_output_bytes),
                exclude_commands: settings.exclude_commands,
                route_commands: settings.route_commands,
            },
            Err(error) => empty_with(true, Some(format!("{error}"))),
        },
    }
}

fn load_validated_config(workspace: &Workspace, user_path: Option<&Path>) -> Result<LoadedConfig> {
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
        let path = file.path;
        for (index, rule) in file.rules.into_iter().enumerate() {
            rule.compile().with_context(|| {
                format!("invalid user filter #{} in {}", index + 1, path.display())
            })?;
            tagged_rules.push(TaggedRule {
                source: FilterSource::User,
                path: path.clone(),
                index,
                rule,
            });
        }
    }
    let project_file_path = project_file.path;
    for (index, rule) in project_file.rules.into_iter().enumerate() {
        rule.compile().with_context(|| {
            format!(
                "invalid project filter #{} in {}",
                index + 1,
                project_file_path.display()
            )
        })?;
        tagged_rules.push(TaggedRule {
            source: FilterSource::Project,
            path: project_file_path.clone(),
            index,
            rule,
        });
    }

    let default_budget = project_file
        .max_output_bytes
        .unwrap_or_else(|| Settings::default().max_output_bytes);

    Ok(LoadedConfig {
        tagged_rules,
        default_budget,
        exclude_commands: project_file.exclude_commands,
        route_commands: project_file.route_commands,
    })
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

/// Mirror `Selection::for_run`'s normalization: strip shell wrappers and drop
/// directory prefixes on the leading program word, returning both direct
/// (`words`) and package-runner-unwrapped (`unwrapped`) views.
fn normalize_command_words<'a>(raw: &'a [&'a str]) -> (Vec<&'a str>, Vec<&'a str>) {
    let slice = hook_effective_slice(raw).unwrap_or(raw);
    fn normalize_first<'b>(input: &[&'b str]) -> Vec<&'b str> {
        let mut out = input.to_vec();
        if let Some(first) = out.first_mut()
            && (*first == ".." || first.as_bytes().iter().any(|&b| b == b'/' || b == b'\\'))
        {
            *first = Path::new(*first)
                .file_name()
                .and_then(|part| part.to_str())
                .unwrap_or("");
        }
        out
    }
    let words = normalize_first(slice);
    let unwrapped = normalize_first(unwrap_tool(&words));
    (words, unwrapped)
}

struct CustomMatch<'a> {
    tagged: &'a TaggedRule,
    prefix_len: usize,
    direct: u8,
    order: usize,
}

/// All custom rules matching `args`, sorted in descending precedence matching
/// `Selection::for_run` so `[0]` is the active winner and `[1..]` are shadowed.
fn matched_custom_rules<'a>(args: &[OsString], rules: &'a [TaggedRule]) -> Vec<CustomMatch<'a>> {
    let raw: Vec<_> = args.iter().map(|arg| arg.to_str().unwrap_or("")).collect();
    let (words, unwrapped) = normalize_command_words(&raw);
    let matches_prefix = |haystack: &[&str], prefix: &[String]| {
        haystack.len() >= prefix.len()
            && haystack
                .iter()
                .zip(prefix)
                .all(|(word, expected)| *word == expected.as_str())
    };
    let mut matches: Vec<CustomMatch<'a>> = rules
        .iter()
        .enumerate()
        .filter_map(|(order, tagged)| {
            let prefix = &tagged.rule.command;
            if matches_prefix(&words, prefix) {
                Some(CustomMatch {
                    tagged,
                    prefix_len: prefix.len(),
                    direct: 1,
                    order,
                })
            } else if unwrapped != words && matches_prefix(&unwrapped, prefix) {
                Some(CustomMatch {
                    tagged,
                    prefix_len: prefix.len(),
                    direct: 0,
                    order,
                })
            } else {
                None
            }
        })
        .collect();
    matches
        .sort_by(|a, b| (b.prefix_len, b.direct, b.order).cmp(&(a.prefix_len, a.direct, a.order)));
    matches
}

/// Mirror `Selection::for_run`'s custom-rule precedence so `filters test` can
/// identify the exact user or project rule that matched.
fn match_custom_rule<'a>(args: &[OsString], rules: &'a [TaggedRule]) -> Option<&'a TaggedRule> {
    matched_custom_rules(args, rules)
        .into_iter()
        .next()
        .map(|matched| matched.tagged)
}

fn git_subcommand_name<'a>(words: &'a [&'a str]) -> Option<&'a str> {
    let (program, mut rest) = unwrap_tool(words).split_first()?;
    if Path::new(program).file_name().and_then(|n| n.to_str()) != Some("git") {
        return None;
    }
    while let Some((first, tail)) = rest.split_first() {
        match *first {
            "--no-pager"
            | "-P"
            | "--paginate"
            | "--no-optional-locks"
            | "--no-replace-objects"
            | "--literal-pathspecs"
            | "--glob-pathspecs"
            | "--noglob-pathspecs"
            | "--icase-pathspecs" => rest = tail,
            "-c" | "-C" | "--git-dir" | "--work-tree" | "--namespace" if !tail.is_empty() => {
                rest = &tail[1..];
            }
            word if ["--git-dir=", "--work-tree=", "--namespace="]
                .iter()
                .any(|prefix| word.starts_with(prefix)) =>
            {
                rest = tail;
            }
            word if word.starts_with('-') => return None,
            sub => return Some(sub),
        }
    }
    None
}

fn js_test_profile_label(words: &[&str]) -> &'static str {
    let slice = hook_effective_slice(words).unwrap_or(words);
    let unwrapped = unwrap_tool(slice);
    match unwrapped.first().copied().map(program_name) {
        Some("jest") => "test summary (jest)",
        Some("vitest") => "test summary (vitest)",
        Some("bun") => "test summary (bun)",
        Some("node") => "test summary (node)",
        _ => "test summary (js)",
    }
}

fn structured_profile_label(words: &[&str], raw_words: &[&str], budget: usize) -> Option<String> {
    if let Some(found) = profile(words) {
        if found == Profile::JsTests {
            return Some(js_test_profile_label(words).to_owned());
        }
        return Some(found.label().to_owned());
    }
    if lint::known_tool_for_words(words).is_some() {
        return Some("lint".to_owned());
    }
    if let Some(view) = gitview::View::select(words, budget) {
        let label = match view {
            gitview::View::Status(_) => "git status",
            gitview::View::Log(_) => {
                if git_subcommand_name(words) == Some("reflog") {
                    "git reflog"
                } else {
                    "git log"
                }
            }
            gitview::View::Branch(_) => "git branch",
            gitview::View::Tag(_) => "git tag",
            gitview::View::Stash(_) => "git stash list",
            gitview::View::Blame(_) => "git blame",
            gitview::View::Worktree(_) => "git worktree list",
            gitview::View::Submodule(_) => "git submodule status",
        };
        return Some(label.to_owned());
    }
    if let Some(label) = summary::compactor_label(words) {
        return Some(label.to_owned());
    }
    if let Some(extra) = inventory::extra_inventory_kind(words) {
        let label = match extra {
            ExtraInventory::Events => "kubectl get events".to_owned(),
            ExtraInventory::HelmList => "helm list".to_owned(),
            ExtraInventory::Images => "docker images".to_owned(),
            ExtraInventory::Networks => "docker network ls".to_owned(),
            ExtraInventory::Volumes => "docker volume ls".to_owned(),
            ExtraInventory::Resource(_) => format!("kubectl get {}", extra.tag()),
        };
        return Some(label);
    }
    if let Some(tag) = inventory::cli_view_tag(words) {
        let label = match tag {
            "kubectl_describe" => "kubectl describe",
            "kube_top" => "kubectl top",
            "kube_events" => "kubectl events",
            "container_stats" => "docker stats",
            "compose_ps" => "docker compose ps",
            "gh_pr_checks" => "gh pr checks",
            "gh_run_view" => "gh run view",
            "forge_view" => "forge view",
            "forge_list" => "forge list",
            "security_audit" => "security audit",
            "tf_state_list" => "terraform state list",
            "outdated" => "outdated",
            "pip_list" => "pip list",
            "pip_freeze" => "pip freeze",
            other => other,
        };
        return Some(label.to_owned());
    }
    if let Some(deptree) = known::deptree_profile(words) {
        return Some(deptree.to_owned());
    }
    if json_output(raw_words) {
        return Some("json".to_owned());
    }
    None
}

fn command_rule_matches(entry: &str, text: &str) -> bool {
    if entry.starts_with('^') {
        return Regex::new(entry).is_ok_and(|pattern| pattern.is_match(text));
    }
    let open = entry.ends_with(char::is_whitespace);
    let entry = entry.trim_start();
    let written = text
        .strip_prefix(entry)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace) || open);
    let shell_words = |input: &str| match shlex::split(input) {
        Some(words) => words.join(" "),
        None => input.split_whitespace().collect::<Vec<_>>().join(" "),
    };
    let (entry_words, text_words) = (shell_words(entry), shell_words(text));
    written
        || (!entry_words.is_empty()
            && text_words
                .strip_prefix(&entry_words)
                .is_some_and(|rest| rest.starts_with(' ') || (rest.is_empty() && !open)))
}

fn matches_command_list(entries: &[String], raw_words: &[&str], unwrapped: &[String]) -> bool {
    if entries.is_empty() {
        return false;
    }
    let raw_joined = raw_words.join(" ");
    let unwrapped_joined = unwrapped.join(" ");
    entries.iter().any(|entry| {
        command_rule_matches(entry, &raw_joined) || command_rule_matches(entry, &unwrapped_joined)
    })
}

fn is_disallowed_route_program(raw_words: &[&str], unwrapped: &[String]) -> bool {
    fn basename(word: &str) -> &str {
        Path::new(word)
            .file_name()
            .and_then(|part| part.to_str())
            .unwrap_or(word)
    }
    let raw_prog = raw_words.first().copied().map(basename).unwrap_or("");
    let eff_prog = unwrapped
        .first()
        .map(String::as_str)
        .map(basename)
        .unwrap_or(raw_prog);
    DISALLOWED_ROUTE_PROGRAMS.contains(&raw_prog) || DISALLOWED_ROUTE_PROGRAMS.contains(&eff_prog)
}

fn evaluate_hook_routing(
    raw_words: &[&str],
    has_custom_rule: bool,
    exclude_commands: &[String],
    route_commands: &[String],
) -> (bool, bool, Option<String>) {
    let known_routes = known::routes(raw_words);
    let Some(unwrapped) = hook_effective(raw_words) else {
        return (false, known_routes, None);
    };
    if matches_command_list(exclude_commands, raw_words, &unwrapped) {
        return (
            false,
            known_routes,
            Some("excluded by exclude_commands".to_owned()),
        );
    }
    let custom_or_optin = || {
        if is_disallowed_route_program(raw_words, &unwrapped) {
            return None;
        }
        if has_custom_rule {
            return Some((
                true,
                known_routes,
                Some("custom [[filters]] rule (non-auto-approving hooks)".to_owned()),
            ));
        }
        if matches_command_list(route_commands, raw_words, &unwrapped) {
            return Some((
                true,
                known_routes,
                Some("project route_commands".to_owned()),
            ));
        }
        None
    };
    if let Some(route) = search_cli::route(raw_words) {
        if route {
            return (
                true,
                known_routes,
                Some("built-in search/listing hook".to_owned()),
            );
        }
        return custom_or_optin().unwrap_or((
            false,
            known_routes,
            Some("unrouted search/listing invocation".to_owned()),
        ));
    }
    if json_output(raw_words) {
        return (
            true,
            known_routes,
            Some("built-in json view (clients without post-run hook)".to_owned()),
        );
    }
    let blocked_flag = unwrapped.iter().any(|word| {
        let flag = word.split_once('=').map_or(word.as_str(), |(f, _)| f);
        HOOK_BLOCKED_FLAGS.contains(&flag)
    });
    let builtin_profile = profile(raw_words).is_some();
    let builtin_legacy = legacy_hook(raw_words);
    if !blocked_flag {
        if known_routes {
            return (true, true, Some("built-in known::routes".to_owned()));
        }
        if builtin_profile {
            return (true, false, Some("built-in structured profile".to_owned()));
        }
        if builtin_legacy {
            return (true, false, Some("built-in hook".to_owned()));
        }
    }
    if let Some(routed) = custom_or_optin() {
        return routed;
    }
    if blocked_flag && (known_routes || builtin_profile || builtin_legacy) {
        return (
            false,
            known_routes,
            Some("machine-format or interactive flag keeps command unrouted".to_owned()),
        );
    }
    (false, known_routes, None)
}

fn shadow_reason(winner: &CustomMatch<'_>, shadowed: &CustomMatch<'_>) -> &'static str {
    if winner.prefix_len > shadowed.prefix_len {
        "shorter command prefix"
    } else if winner.direct > shadowed.direct {
        "unwrapped runner match shadowed by direct command match"
    } else if winner.tagged.source == FilterSource::Project
        && shadowed.tagged.source == FilterSource::User
    {
        "overridden by project rule of equal length"
    } else {
        "overridden by later rule in same file"
    }
}

fn build_show_report(
    workspace: &Workspace,
    user_path: Option<&Path>,
    command_args: &[OsString],
) -> Result<ShowReport> {
    let config = load_validated_config(workspace, user_path)?;
    let raw_words: Vec<_> = command_args
        .iter()
        .map(|arg| arg.to_str().unwrap_or(""))
        .collect();
    let (words, _) = normalize_command_words(&raw_words);
    let custom_matches = matched_custom_rules(command_args, &config.tagged_rules);
    let progress_hit = known::progress_match(&words);
    let structured_profile = structured_profile_label(&words, &raw_words, config.default_budget);

    let mut shadowed = Vec::new();
    let (match_kind, custom_rule, builtin_progress) = if let Some(winner) = custom_matches.first() {
        for other in &custom_matches[1..] {
            shadowed.push(ShadowedRule {
                kind: match other.tagged.source {
                    FilterSource::Project => "custom_project",
                    FilterSource::User => "custom_user",
                },
                source: Some(other.tagged.source),
                path: Some(other.tagged.path.display().to_string()),
                rule_index: Some(other.tagged.index),
                command: other.tagged.rule.command.clone(),
                omit: other.tagged.rule.omit.clone(),
                reason: shadow_reason(winner, other),
            });
        }
        if let Some((prefix, pattern)) = progress_hit {
            shadowed.push(ShadowedRule {
                kind: "builtin_progress",
                source: None,
                path: None,
                rule_index: None,
                command: prefix.iter().map(|w| (*w).to_owned()).collect(),
                omit: Some(pattern.to_owned()),
                reason: "overridden by custom rule",
            });
        }
        let kind = match winner.tagged.source {
            FilterSource::Project => ShowMatchKind::CustomProject,
            FilterSource::User => ShowMatchKind::CustomUser,
        };
        (
            kind,
            Some(CustomRuleDetail::from_tagged(winner.tagged)),
            None,
        )
    } else if let Some((prefix, pattern)) = progress_hit {
        (
            ShowMatchKind::BuiltinProgress,
            None,
            Some(BuiltinProgressDetail {
                command: prefix.iter().map(|w| (*w).to_owned()).collect(),
                omit: pattern.to_owned(),
            }),
        )
    } else if structured_profile.is_some() {
        (ShowMatchKind::BuiltinProfile, None, None)
    } else {
        (ShowMatchKind::None, None, None)
    };

    let (routed_by_hooks, known_routes, hook_route_reason) = evaluate_hook_routing(
        &raw_words,
        custom_rule.is_some(),
        &config.exclude_commands,
        &config.route_commands,
    );

    Ok(ShowReport {
        command: command_args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect(),
        match_kind,
        custom_rule,
        builtin_progress,
        profile: structured_profile,
        shadowed,
        routed_by_hooks,
        known_routes,
        hook_route_reason,
    })
}

fn write_outcome_detail(out: &mut String, name: &str, outcome: &OutcomeSpec) {
    let _ = writeln!(out, "  {name}:");
    if let Some(omit) = &outcome.omit {
        let _ = writeln!(out, "    omit:        {omit}");
    }
    if let Some(keep) = &outcome.keep {
        let _ = writeln!(out, "    keep:        {keep}");
    }
    if let Some(replace) = &outcome.replace {
        if replace.is_empty() {
            let _ = writeln!(out, "    replace:     [] (cleared)");
        } else {
            let _ = writeln!(out, "    replace:");
            for entry in replace {
                let _ = writeln!(
                    out,
                    "      - pattern: {} -> {:?}",
                    entry.pattern, entry.with
                );
            }
        }
    }
    if let Some(limit) = outcome.max_line_bytes {
        let _ = writeln!(out, "    max_line_bytes: {limit}");
    }
    if let Some(on_empty) = &outcome.on_empty {
        let _ = writeln!(out, "    on_empty:    {on_empty:?}");
    }
    if let Some(dedupe) = outcome.dedupe {
        let _ = writeln!(out, "    dedupe:      {dedupe}");
    }
    if let Some(head) = outcome.head {
        let _ = writeln!(out, "    head:        {head}");
    }
    if let Some(tail) = outcome.tail {
        let _ = writeln!(out, "    tail:        {tail}");
    }
    if let Some(strip_empty) = outcome.strip_empty {
        let _ = writeln!(out, "    strip_empty: {strip_empty}");
    }
}

fn render_show_text(report: &ShowReport) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "Command:         {}", format_command(&report.command));
    match report.match_kind {
        ShowMatchKind::CustomProject | ShowMatchKind::CustomUser => {
            if let Some(rule) = &report.custom_rule {
                let _ = writeln!(
                    out,
                    "Match:           custom {} rule #{} ({})",
                    rule.source.label(),
                    rule.rule_index + 1,
                    rule.path
                );
                let _ = writeln!(out, "  command:       {}", toml_string_array(&rule.command));
                if let Some(omit) = &rule.omit {
                    let _ = writeln!(out, "  omit:          {omit}");
                }
                if let Some(keep) = &rule.keep {
                    let _ = writeln!(out, "  keep:          {keep}");
                }
                if !rule.replace.is_empty() {
                    let _ = writeln!(out, "  replace:");
                    for entry in &rule.replace {
                        let _ = writeln!(
                            out,
                            "    - pattern:   {} -> {:?}",
                            entry.pattern, entry.with
                        );
                    }
                }
                if let Some(limit) = rule.max_line_bytes {
                    let _ = writeln!(out, "  max_line_bytes: {limit}");
                }
                if let Some(on_empty) = &rule.on_empty {
                    let _ = writeln!(out, "  on_empty:      {on_empty:?}");
                }
                if let Some(dedupe) = rule.dedupe {
                    let _ = writeln!(out, "  dedupe:        {dedupe}");
                }
                if let Some(head) = rule.head {
                    let _ = writeln!(out, "  head:          {head}");
                }
                if let Some(tail) = rule.tail {
                    let _ = writeln!(out, "  tail:          {tail}");
                }
                if rule.strip_empty {
                    let _ = writeln!(out, "  strip_empty:   true");
                }
                if let Some(on_success) = &rule.on_success {
                    write_outcome_detail(&mut out, "on_success", on_success);
                }
                if let Some(on_failure) = &rule.on_failure {
                    write_outcome_detail(&mut out, "on_failure", on_failure);
                }
            }
            if let Some(profile_label) = &report.profile {
                let _ = writeln!(
                    out,
                    "Structured view: {profile_label} (built-in structured profile also applies)"
                );
            }
        }
        ShowMatchKind::BuiltinProgress => {
            if let Some(progress) = &report.builtin_progress {
                let _ = writeln!(
                    out,
                    "Match:           built-in progress rule ({})",
                    format_command(&progress.command)
                );
                let _ = writeln!(
                    out,
                    "  command:       {}",
                    toml_string_array(&progress.command)
                );
                let _ = writeln!(out, "  omit:          {}", progress.omit);
            }
            if let Some(profile_label) = &report.profile {
                let _ = writeln!(
                    out,
                    "Structured view: {profile_label} (built-in structured profile also applies)"
                );
            }
        }
        ShowMatchKind::BuiltinProfile => {
            let label = report.profile.as_deref().unwrap_or("structured");
            let _ = writeln!(
                out,
                "Match:           built-in structured profile ({label})"
            );
        }
        ShowMatchKind::None => {
            let _ = writeln!(out, "Match:           none (ordinary preview)");
        }
    }
    if report.shadowed.is_empty() {
        let _ = writeln!(out, "Shadowed:        none");
    } else {
        let _ = writeln!(out, "Shadowed:");
        for item in &report.shadowed {
            let badge = match (item.source, item.rule_index) {
                (Some(source), Some(index)) => format!("[{} #{}]", source.label(), index + 1),
                _ => "[built-in progress]".to_owned(),
            };
            let cmd = format_command(&item.command);
            if let Some(omit) = &item.omit
                && item.source.is_none()
            {
                let _ = writeln!(out, "  - {badge} {cmd} — {} (omit: {omit})", item.reason);
            } else {
                let _ = writeln!(out, "  - {badge} {cmd} — {}", item.reason);
            }
        }
    }
    let yes_no = if report.routed_by_hooks { "yes" } else { "no" };
    match &report.hook_route_reason {
        Some(reason) => {
            let _ = writeln!(out, "Routed by hooks: {yes_no} ({reason})");
        }
        None => {
            let _ = writeln!(out, "Routed by hooks: {yes_no}");
        }
    }
    out
}

fn run_show(
    workspace: &Workspace,
    user_path: Option<&Path>,
    sub: &ArgMatches,
    as_json: bool,
    stdout: &mut impl Write,
) -> Result<()> {
    let command_args: Vec<OsString> = sub
        .values_of_os("command")
        .context("missing command")?
        .map(OsString::from)
        .collect();
    let report = build_show_report(workspace, user_path, &command_args)?;
    if as_json {
        writeln!(stdout, "{}", serde_json::to_string_pretty(&report)?)?;
    } else {
        write!(stdout, "{}", render_show_text(&report))?;
    }
    Ok(())
}

fn sanitize_comment_line(text: &str) -> String {
    text.replace(['\r', '\n'], " ")
}

fn toml_string(value: &str) -> String {
    toml_edit::Value::from(value).to_string()
}

fn toml_regex(pattern: &str) -> String {
    let literal_safe =
        !pattern.contains('\'') && !pattern.chars().any(|c| c.is_control() && c != '\t');
    if literal_safe && pattern.contains('\\') {
        format!("'{pattern}'")
    } else {
        toml_string(pattern)
    }
}

fn toml_string_array(items: &[String]) -> String {
    let inner = items
        .iter()
        .map(|item| toml_string(item))
        .collect::<Vec<_>>()
        .join(", ");
    format!("[{inner}]")
}

fn toml_replace_array(entries: &[ReplaceRule]) -> String {
    let inner = entries
        .iter()
        .map(|entry| {
            format!(
                "{{ pattern = {}, with = {} }}",
                toml_regex(&entry.pattern),
                toml_string(&entry.with)
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!("[{inner}]")
}

fn write_outcome_toml(out: &mut String, section: &str, outcome: &OutcomeRule) {
    if outcome_active_fields(outcome).is_empty() {
        return;
    }
    let _ = writeln!(out, "\n[filters.{section}]");
    if let Some(omit) = &outcome.omit {
        let _ = writeln!(out, "omit = {}", toml_regex(omit));
    }
    if let Some(keep) = &outcome.keep {
        let _ = writeln!(out, "keep = {}", toml_regex(keep));
    }
    if let Some(replace) = &outcome.replace {
        let _ = writeln!(out, "replace = {}", toml_replace_array(replace));
    }
    if let Some(limit) = outcome.max_line_bytes {
        let _ = writeln!(out, "max_line_bytes = {limit}");
    }
    if let Some(on_empty) = &outcome.on_empty {
        let _ = writeln!(out, "on_empty = {}", toml_string(on_empty));
    }
    if let Some(dedupe) = outcome.dedupe {
        let _ = writeln!(out, "dedupe = {}", toml_string(dedupe_mode_name(dedupe)));
    }
    if let Some(head) = outcome.head {
        let _ = writeln!(out, "head = {head}");
    }
    if let Some(tail) = outcome.tail {
        let _ = writeln!(out, "tail = {tail}");
    }
    if let Some(strip_empty) = outcome.strip_empty {
        let _ = writeln!(out, "strip_empty = {strip_empty}");
    }
}

fn render_custom_rule_toml(tagged: &TaggedRule) -> String {
    let mut out = String::new();
    let rule = &tagged.rule;
    let _ = writeln!(
        out,
        "# Ejected from {} rule #{} in {}",
        tagged.source.label(),
        tagged.index + 1,
        sanitize_comment_line(&tagged.path.display().to_string())
    );
    let _ = writeln!(
        out,
        "# Paste into .justless.toml (project) or ~/.config/justless/filters.toml (user-global)."
    );
    let _ = writeln!(out, "# Validate with: justless filters check");
    out.push('\n');
    let _ = writeln!(out, "[[filters]]");
    let _ = writeln!(out, "command = {}", toml_string_array(&rule.command));
    if let Some(omit) = &rule.omit {
        let _ = writeln!(out, "omit = {}", toml_regex(omit));
    }
    if let Some(keep) = &rule.keep {
        let _ = writeln!(out, "keep = {}", toml_regex(keep));
    }
    if !rule.replace.is_empty() {
        let _ = writeln!(out, "replace = {}", toml_replace_array(&rule.replace));
    }
    if let Some(limit) = rule.max_line_bytes {
        let _ = writeln!(out, "max_line_bytes = {limit}");
    }
    if let Some(on_empty) = &rule.on_empty {
        let _ = writeln!(out, "on_empty = {}", toml_string(on_empty));
    }
    if let Some(dedupe) = rule.dedupe.filter(|mode| *mode != DedupeMode::Off) {
        let _ = writeln!(out, "dedupe = {}", toml_string(dedupe_mode_name(dedupe)));
    }
    if let Some(head) = rule.head {
        let _ = writeln!(out, "head = {head}");
    }
    if let Some(tail) = rule.tail {
        let _ = writeln!(out, "tail = {tail}");
    }
    if rule.strip_empty {
        let _ = writeln!(out, "strip_empty = true");
    }
    if let Some(on_success) = &rule.on_success {
        write_outcome_toml(&mut out, "on_success", on_success);
    }
    if let Some(on_failure) = &rule.on_failure {
        write_outcome_toml(&mut out, "on_failure", on_failure);
    }
    out
}

fn render_builtin_progress_toml(
    prefix: &[&str],
    pattern: &str,
    profile_label: Option<&str>,
) -> String {
    let command: Vec<String> = prefix.iter().map(|word| (*word).to_owned()).collect();
    let mut out = String::new();
    let _ = writeln!(
        out,
        "# Ejected built-in progress filter for: {}",
        sanitize_comment_line(&format_command(&command))
    );
    if let Some(label) = profile_label {
        let _ = writeln!(
            out,
            "# Note: this command also matches built-in structured profile: {}",
            sanitize_comment_line(label)
        );
    }
    let _ = writeln!(
        out,
        "# Paste into .justless.toml (project) or ~/.config/justless/filters.toml (user-global)"
    );
    let _ = writeln!(
        out,
        "# to customize or override this built-in rule. Validate with: justless filters check"
    );
    out.push('\n');
    let _ = writeln!(out, "[[filters]]");
    let _ = writeln!(out, "command = {}", toml_string_array(&command));
    let _ = writeln!(out, "omit = {}", toml_regex(pattern));
    out.push_str(concat!(
        "# keep = \"^(WARN|ERROR|Summary)\"\n",
        "# replace = [{ pattern = \"^INFO: \", with = \"\" }]\n",
        "# max_line_bytes = 240\n",
        "# on_empty = \"ok\"\n",
        "# dedupe = \"exact\"        # \"exact\" | \"normalized\" | \"off\"\n",
        "# head = 20\n",
        "# tail = 20\n",
        "# strip_empty = true\n",
        "#\n",
        "# [filters.on_success]\n",
        "# dedupe = \"normalized\"\n",
        "# on_empty = \"ok\"\n",
        "#\n",
        "# [filters.on_failure]\n",
        "# dedupe = \"off\"\n",
        "# tail = 40\n",
    ));
    out
}

fn render_starter_template_toml(command: &[String], profile_label: Option<&str>) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "# Starter filter template for: {}",
        sanitize_comment_line(&format_command(command))
    );
    if let Some(label) = profile_label {
        let _ = writeln!(
            out,
            "# Note: this command already matches built-in structured profile: {}",
            sanitize_comment_line(label)
        );
    }
    let _ = writeln!(
        out,
        "# Paste into .justless.toml (project) or ~/.config/justless/filters.toml (user-global)."
    );
    let _ = writeln!(out, "# Validate with: justless filters check");
    out.push('\n');
    let _ = writeln!(out, "[[filters]]");
    let _ = writeln!(out, "command = {}", toml_string_array(command));
    let _ = writeln!(out, "strip_empty = true");
    out.push_str(concat!(
        "# omit = \"^(DEBUG|TRACE) \"\n",
        "# keep = \"^(WARN|ERROR|Summary)\"\n",
        "# replace = [{ pattern = \"^INFO: \", with = \"\" }]\n",
        "# max_line_bytes = 240\n",
        "# on_empty = \"ok\"\n",
        "# dedupe = \"exact\"        # \"exact\" | \"normalized\" | \"off\"\n",
        "# head = 20\n",
        "# tail = 20\n",
        "#\n",
        "# [filters.on_success]\n",
        "# dedupe = \"normalized\"\n",
        "# on_empty = \"ok\"\n",
        "#\n",
        "# [filters.on_failure]\n",
        "# dedupe = \"off\"\n",
        "# tail = 40\n",
    ));
    out
}

fn run_eject(
    workspace: &Workspace,
    user_path: Option<&Path>,
    sub: &ArgMatches,
    stdout: &mut impl Write,
) -> Result<()> {
    let command_args: Vec<OsString> = sub
        .values_of_os("command")
        .context("missing command")?
        .map(OsString::from)
        .collect();
    let command_strings: Vec<String> = command_args
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    ensure!(
        !command_strings.is_empty() && command_strings.iter().all(|word| !word.is_empty()),
        "eject requires a nonempty command prefix"
    );

    let config = load_validated_config(workspace, user_path)?;
    let raw_words: Vec<_> = command_args
        .iter()
        .map(|arg| arg.to_str().unwrap_or(""))
        .collect();
    let (words, _) = normalize_command_words(&raw_words);

    let profile_label = structured_profile_label(&words, &raw_words, config.default_budget);
    let toml = if let Some(matched) = match_custom_rule(&command_args, &config.tagged_rules) {
        render_custom_rule_toml(matched)
    } else if let Some((prefix, pattern)) = known::progress_match(&words) {
        render_builtin_progress_toml(prefix, pattern, profile_label.as_deref())
    } else {
        render_starter_template_toml(&command_strings, profile_label.as_deref())
    };

    write!(stdout, "{toml}")?;
    Ok(())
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
    let config = load_validated_config(workspace, user_path)?;
    let tagged_rules = config.tagged_rules;
    let merged_rules: Vec<Rule> = tagged_rules
        .iter()
        .map(|tagged| tagged.rule.clone())
        .collect();

    let default_budget = config.default_budget;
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
        let expected_progress = known::progress_rules().len();
        assert_eq!(expected_progress, 60);
        assert_eq!(builtin_progress_commands().len(), expected_progress);
        let text = exec_cli(&ws, Some(&missing_user), &[], b"").unwrap();
        assert!(text.contains("Custom filters: 0 configured"), "{text}");
        assert!(
            text.contains(&format!("Built-in progress filters: {expected_progress}")),
            "{text}"
        );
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
        assert_eq!(json["builtin_progress_count"], expected_progress);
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

    #[test]
    fn show_reports_custom_override_user_rule_and_shadowed_rules_in_text_and_json() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let project = base.join("repo");
        fs::create_dir_all(&project).unwrap();
        let user_filters = base.join("user-filters.toml");

        fs::write(
            &user_filters,
            r#"
[[filters]]
command = ["pip"]
omit = "^USER_PIP "

[[filters]]
command = ["mytool", "deploy"]
omit = "^DEPLOY "
dedupe = "exact"
"#,
        )
        .unwrap();

        fs::write(
            project.join(".justless.toml"),
            r#"
[[filters]]
command = ["pip", "install"]
omit = "^PROJECT_PIP "
keep = "^(Successfully|ERROR)"
replace = [{ pattern = "^INFO: ", with = "" }]
max_line_bytes = 120
on_empty = "all clear"
dedupe = "normalized"
head = 5
tail = 3
strip_empty = true

[filters.on_success]
on_empty = "ok"
dedupe = "normalized"

[filters.on_failure]
dedupe = "off"
tail = 20

[[filters]]
command = ["mytool"]
omit = "^PROJECT_SHORT "
"#,
        )
        .unwrap();

        let ws = test_workspace(&project);
        let before = snapshot_tree(&base);

        // 1. Project rule for `pip install` shadows BOTH user `pip` rule AND built-in `pip install` progress rule.
        let text = exec_cli(
            &ws,
            Some(&user_filters),
            &["show", "--", "pip", "install", "requests"],
            b"",
        )
        .unwrap();
        assert!(text.contains("custom project rule #1"), "{text}");
        assert!(text.contains("omit:          ^PROJECT_PIP "), "{text}");
        assert!(
            text.contains("keep:          ^(Successfully|ERROR)"),
            "{text}"
        );
        assert!(text.contains("max_line_bytes: 120"), "{text}");
        assert!(text.contains("on_empty:      \"all clear\""), "{text}");
        assert!(text.contains("dedupe:        normalized"), "{text}");
        assert!(text.contains("head:          5"), "{text}");
        assert!(text.contains("tail:          3"), "{text}");
        assert!(text.contains("strip_empty:   true"), "{text}");
        assert!(text.contains("on_success:"), "{text}");
        assert!(text.contains("on_failure:"), "{text}");
        assert!(
            text.contains("[user #1] pip — shorter command prefix"),
            "{text}"
        );
        assert!(
            text.contains("[built-in progress] pip install — overridden by custom rule"),
            "{text}"
        );
        assert!(
            text.contains("Routed by hooks: yes (built-in known::routes)"),
            "{text}"
        );

        let json_raw = exec_cli(
            &ws,
            Some(&user_filters),
            &["show", "--json", "--", "pip", "install", "requests"],
            b"",
        )
        .unwrap();
        let json: Value = serde_json::from_str(&json_raw).unwrap();
        assert_eq!(json["match_kind"], "custom_project");
        assert_eq!(json["custom_rule"]["source"], "project");
        assert_eq!(json["custom_rule"]["rule_index"], 0);
        assert_eq!(
            json["custom_rule"]["command"],
            serde_json::json!(["pip", "install"])
        );
        assert_eq!(json["custom_rule"]["omit"], "^PROJECT_PIP ");
        assert_eq!(json["custom_rule"]["keep"], "^(Successfully|ERROR)");
        assert_eq!(json["custom_rule"]["max_line_bytes"], 120);
        assert_eq!(json["custom_rule"]["on_empty"], "all clear");
        assert_eq!(json["custom_rule"]["dedupe"], "normalized");
        assert_eq!(json["custom_rule"]["head"], 5);
        assert_eq!(json["custom_rule"]["tail"], 3);
        assert_eq!(json["custom_rule"]["strip_empty"], true);
        assert_eq!(json["custom_rule"]["on_success"]["on_empty"], "ok");
        assert_eq!(json["custom_rule"]["on_failure"]["dedupe"], "off");
        assert_eq!(json["custom_rule"]["on_failure"]["tail"], 20);
        assert_eq!(json["routed_by_hooks"], true);
        assert_eq!(json["known_routes"], true);
        let shadowed = json["shadowed"].as_array().unwrap();
        assert_eq!(shadowed.len(), 2, "{json}");
        assert_eq!(shadowed[0]["kind"], "custom_user");
        assert_eq!(shadowed[0]["command"], serde_json::json!(["pip"]));
        assert_eq!(shadowed[1]["kind"], "builtin_progress");
        assert_eq!(
            shadowed[1]["command"],
            serde_json::json!(["pip", "install"])
        );
        assert!(
            shadowed[1]["omit"]
                .as_str()
                .unwrap()
                .contains("Collecting ")
        );

        // 2. Longer user prefix beats shorter project prefix, shadowing project rule.
        let user_win_raw = exec_cli(
            &ws,
            Some(&user_filters),
            &["show", "--json", "mytool", "deploy", "--prod"],
            b"",
        )
        .unwrap();
        let user_win: Value = serde_json::from_str(&user_win_raw).unwrap();
        assert_eq!(user_win["match_kind"], "custom_user");
        assert_eq!(user_win["custom_rule"]["source"], "user");
        assert_eq!(user_win["custom_rule"]["rule_index"], 1);
        assert_eq!(
            user_win["custom_rule"]["command"],
            serde_json::json!(["mytool", "deploy"])
        );
        assert_eq!(user_win["routed_by_hooks"], true);
        assert_eq!(user_win["known_routes"], false);
        let user_shadowed = user_win["shadowed"].as_array().unwrap();
        assert_eq!(user_shadowed.len(), 1);
        assert_eq!(user_shadowed[0]["kind"], "custom_project");
        assert_eq!(user_shadowed[0]["reason"], "shorter command prefix");

        // Strictly read-only: filesystem tree must be unchanged.
        assert_eq!(snapshot_tree(&base), before);
        assert!(!project.join(".justless").exists());
    }

    #[test]
    fn show_reports_builtin_progress_structured_profiles_none_and_hook_routing() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let project = base.join("repo");
        fs::create_dir_all(&project).unwrap();
        let missing_user = base.join("missing.toml");
        let ws = test_workspace(&project);

        // 1. Built-in progress rule, NOT routed by hooks (`git push origin main`).
        let git_push_text = exec_cli(
            &ws,
            Some(&missing_user),
            &["show", "--", "git", "push", "origin", "main"],
            b"",
        )
        .unwrap();
        assert!(
            git_push_text.contains("built-in progress rule (git push)"),
            "{git_push_text}"
        );
        assert!(git_push_text.contains("Unpacking"), "{git_push_text}");
        assert!(
            git_push_text.contains("Checking out files"),
            "{git_push_text}"
        );
        assert!(
            git_push_text.contains("Filtering content"),
            "{git_push_text}"
        );
        assert!(
            git_push_text.contains("Shadowed:        none"),
            "{git_push_text}"
        );
        assert!(
            git_push_text.contains("Routed by hooks: no"),
            "{git_push_text}"
        );

        // 2. Built-in progress rule, routed by hooks (`docker build .`), with top-level --json too.
        let docker_json_raw = exec_cli(
            &ws,
            Some(&missing_user),
            &["--json", "show", "--", "docker", "build", "."],
            b"",
        )
        .unwrap();
        let docker_json: Value = serde_json::from_str(&docker_json_raw).unwrap();
        assert_eq!(docker_json["match_kind"], "builtin_progress");
        assert_eq!(
            docker_json["builtin_progress"]["command"],
            serde_json::json!(["docker", "build"])
        );
        assert!(
            docker_json["builtin_progress"]["omit"]
                .as_str()
                .unwrap()
                .contains("CACHED")
        );
        assert_eq!(docker_json["routed_by_hooks"], true);
        assert_eq!(docker_json["known_routes"], true);
        assert!(docker_json["shadowed"].as_array().unwrap().is_empty());

        // 3. Built-in structured profiles (`lint`, `search`, `listing`, `git status`, `git log`, `git reflog`, `docker images`, `json`).
        for (argv, expected_profile, expected_routed) in [
            (
                vec!["show", "--json", "--", "cargo", "clippy", "--all-targets"],
                "lint",
                true,
            ),
            (
                vec!["show", "--json", "rg", "needle", "src"],
                "search",
                true,
            ),
            (vec!["show", "--json", "--", "ls", "-la"], "listing", true),
            (vec!["show", "--json", "--", "ls"], "listing", false),
            (
                vec!["show", "--json", "--", "git", "status"],
                "git status",
                true,
            ),
            (
                vec!["show", "--json", "--", "git", "log", "-n", "5"],
                "git log",
                true,
            ),
            (
                vec!["show", "--json", "--", "git", "reflog"],
                "git reflog",
                true,
            ),
            (
                vec!["show", "--json", "--", "git", "worktree", "list"],
                "git worktree list",
                true,
            ),
            (
                vec!["show", "--json", "--", "git", "submodule", "status"],
                "git submodule status",
                true,
            ),
            (
                vec!["show", "--json", "--", "docker", "images"],
                "docker images",
                true,
            ),
            (
                vec!["show", "--json", "--", "docker", "network", "ls"],
                "docker network ls",
                true,
            ),
            (
                vec!["show", "--json", "--", "docker", "volume", "ls"],
                "docker volume ls",
                true,
            ),
            (
                vec!["show", "--json", "--", "kubectl", "top", "pods"],
                "kubectl top",
                true,
            ),
            (
                vec!["show", "--json", "--", "docker", "stats", "--no-stream"],
                "docker stats",
                true,
            ),
            (
                vec![
                    "show",
                    "--json",
                    "--",
                    "gh",
                    "pr",
                    "list",
                    "--json",
                    "number,title",
                ],
                "json",
                true,
            ),
        ] {
            let raw = exec_cli(&ws, Some(&missing_user), &argv, b"").unwrap();
            let parsed: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(
                parsed["match_kind"], "builtin_profile",
                "{argv:?} => {parsed}"
            );
            assert_eq!(parsed["profile"], expected_profile, "{argv:?} => {parsed}");
            assert_eq!(
                parsed["routed_by_hooks"], expected_routed,
                "{argv:?} => {parsed}"
            );
        }

        // `kubectl rollout status` matches built-in progress rule and is routed;
        // `oc rollout status` matches built-in progress rule; machine/streaming modes stay unrouted.
        let rollout_raw = exec_cli(
            &ws,
            Some(&missing_user),
            &[
                "show",
                "--json",
                "--",
                "kubectl",
                "rollout",
                "status",
                "deploy/api",
            ],
            b"",
        )
        .unwrap();
        let rollout: Value = serde_json::from_str(&rollout_raw).unwrap();
        assert_eq!(rollout["match_kind"], "builtin_progress");
        assert_eq!(
            rollout["builtin_progress"]["command"],
            serde_json::json!(["kubectl", "rollout", "status"])
        );
        assert_eq!(rollout["routed_by_hooks"], true);

        for unrouted in [
            vec![
                "show",
                "--json",
                "--",
                "git",
                "worktree",
                "list",
                "--porcelain",
            ],
            vec![
                "show",
                "--json",
                "--",
                "kubectl",
                "top",
                "pods",
                "--no-headers",
            ],
            vec!["show", "--json", "--", "docker", "stats"],
        ] {
            let raw = exec_cli(&ws, Some(&missing_user), &unrouted, b"").unwrap();
            let parsed: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(parsed["match_kind"], "none", "{unrouted:?} => {parsed}");
            assert_eq!(parsed["routed_by_hooks"], false, "{unrouted:?} => {parsed}");
        }

        // Command-owned `--json` after positional command stays part of the inspected command.
        let gh_text = exec_cli(
            &ws,
            Some(&missing_user),
            &["show", "gh", "pr", "list", "--json", "number,title"],
            b"",
        )
        .unwrap();
        assert!(
            gh_text.contains("built-in structured profile (json)"),
            "{gh_text}"
        );

        // Machine-format flags keep a command unrouted by hooks.
        let clippy_json_raw = exec_cli(
            &ws,
            Some(&missing_user),
            &[
                "show",
                "--json",
                "--",
                "cargo",
                "clippy",
                "--message-format=json",
            ],
            b"",
        )
        .unwrap();
        let clippy_json: Value = serde_json::from_str(&clippy_json_raw).unwrap();
        assert_eq!(clippy_json["routed_by_hooks"], false);

        // 4. Unmatched command (`none (ordinary preview)`).
        let none_text = exec_cli(
            &ws,
            Some(&missing_user),
            &["show", "--", "my-custom-tool", "run"],
            b"",
        )
        .unwrap();
        assert!(
            none_text.contains("Match:           none (ordinary preview)"),
            "{none_text}"
        );
        assert!(none_text.contains("Shadowed:        none"), "{none_text}");
        assert!(none_text.contains("Routed by hooks: no"), "{none_text}");

        // 5. `exclude_commands` disables hook routing; `route_commands` enables it.
        fs::write(
            project.join(".justless.toml"),
            "exclude_commands = [\"docker build\"]\nroute_commands = [\"my-custom-tool\"]\n",
        )
        .unwrap();
        let excluded_raw = exec_cli(
            &ws,
            Some(&missing_user),
            &["show", "--json", "--", "docker", "build", "."],
            b"",
        )
        .unwrap();
        let excluded: Value = serde_json::from_str(&excluded_raw).unwrap();
        assert_eq!(excluded["routed_by_hooks"], false);
        assert_eq!(excluded["known_routes"], true);
        assert!(
            excluded["hook_route_reason"]
                .as_str()
                .unwrap()
                .contains("exclude_commands")
        );

        let optin_raw = exec_cli(
            &ws,
            Some(&missing_user),
            &["show", "--json", "--", "my-custom-tool", "run"],
            b"",
        )
        .unwrap();
        let optin: Value = serde_json::from_str(&optin_raw).unwrap();
        assert_eq!(optin["routed_by_hooks"], true);
        assert_eq!(optin["hook_route_reason"], "project route_commands");
        assert!(!project.join(".justless").exists());
    }

    #[test]
    fn eject_round_trips_custom_builtin_progress_and_starter_templates_through_check() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let project = base.join("repo");
        fs::create_dir_all(&project).unwrap();
        let user_filters = base.join("user-filters.toml");

        fs::write(
            &user_filters,
            r#"
[[filters]]
command = ["usertool", "sync"]
omit = "^can't ignore\\s+\\d+"
on_empty = "synced"
"#,
        )
        .unwrap();

        fs::write(
            project.join(".justless.toml"),
            r##"
[[filters]]
command = ["mytool", "build"]
omit = '^DEBUG\s+\d+'
keep = '^(WARN|ERROR|Summary)'
replace = [{ pattern = '^INFO:\s+', with = "" }, { pattern = '\d+ms', with = "#ms" }]
max_line_bytes = 120
on_empty = "all green"
dedupe = "normalized"
head = 8
tail = 4
strip_empty = true

[filters.on_success]
on_empty = "ok"
dedupe = "normalized"
strip_empty = true

[filters.on_failure]
dedupe = "off"
tail = 30
strip_empty = false
replace = []
"##,
        )
        .unwrap();

        let ws = test_workspace(&project);
        let before = snapshot_tree(&base);

        // Helper that verifies ejected TOML validates cleanly via BOTH
        // `load_filter_file` (Project & User) AND `filters check`.
        let verify_round_trip = |toml_text: &str| -> Rule {
            let check_dir = tempfile::tempdir().unwrap();
            let check_root = check_dir.path().canonicalize().unwrap();
            let proj_cfg = check_root.join(".justless.toml");
            let user_cfg = check_root.join("user.toml");
            fs::write(&proj_cfg, toml_text).unwrap();
            fs::write(&user_cfg, toml_text).unwrap();

            let loaded_proj = load_filter_file(FilterSource::Project, &proj_cfg);
            assert!(
                loaded_proj.parse_error.is_none(),
                "project parse error: {:?}\n{toml_text}",
                loaded_proj.parse_error
            );
            assert_eq!(loaded_proj.rules.len(), 1, "{toml_text}");
            loaded_proj.rules[0]
                .compile()
                .expect("project rule compiles");

            let loaded_user = load_filter_file(FilterSource::User, &user_cfg);
            assert!(
                loaded_user.parse_error.is_none(),
                "user parse error: {:?}\n{toml_text}",
                loaded_user.parse_error
            );
            assert_eq!(loaded_user.rules.len(), 1, "{toml_text}");
            loaded_user.rules[0].compile().expect("user rule compiles");

            let check_ws = test_workspace(&check_root);
            let check_json_raw =
                exec_cli(&check_ws, Some(&user_cfg), &["check", "--json"], b"").unwrap();
            let check_json: Value = serde_json::from_str(&check_json_raw).unwrap();
            assert_eq!(check_json["valid"], true, "{check_json}\n{toml_text}");
            assert!(
                check_json["errors"].as_array().unwrap().is_empty(),
                "{check_json}"
            );
            loaded_proj.rules.into_iter().next().unwrap()
        };

        // 1. Eject matching custom project rule with all fields.
        let proj_toml = exec_cli(
            &ws,
            Some(&user_filters),
            &["eject", "--", "mytool", "build", "--release"],
            b"",
        )
        .unwrap();
        assert!(
            proj_toml.contains("# Ejected from project rule #1"),
            "{proj_toml}"
        );
        let proj_rule = verify_round_trip(&proj_toml);
        assert_eq!(proj_rule.command, vec!["mytool", "build"]);
        assert_eq!(proj_rule.omit.as_deref(), Some(r"^DEBUG\s+\d+"));
        assert_eq!(proj_rule.keep.as_deref(), Some("^(WARN|ERROR|Summary)"));
        assert_eq!(proj_rule.replace.len(), 2);
        assert_eq!(proj_rule.max_line_bytes, Some(120));
        assert_eq!(proj_rule.on_empty.as_deref(), Some("all green"));
        assert_eq!(proj_rule.dedupe, Some(DedupeMode::Normalized));
        assert_eq!(proj_rule.head, Some(8));
        assert_eq!(proj_rule.tail, Some(4));
        assert!(proj_rule.strip_empty);
        let on_fail = proj_rule.on_failure.as_ref().unwrap();
        assert_eq!(on_fail.dedupe, Some(DedupeMode::Off));
        assert_eq!(on_fail.tail, Some(30));
        assert_eq!(on_fail.strip_empty, Some(false));
        assert_eq!(on_fail.replace.as_ref().map(Vec::len), Some(0));

        // 2. Eject matching custom user rule (including a regex with a single quote!).
        let user_toml = exec_cli(
            &ws,
            Some(&user_filters),
            &["eject", "usertool", "sync"],
            b"",
        )
        .unwrap();
        assert!(
            user_toml.contains("# Ejected from user rule #1"),
            "{user_toml}"
        );
        let user_rule = verify_round_trip(&user_toml);
        assert_eq!(user_rule.command, vec!["usertool", "sync"]);
        assert_eq!(user_rule.omit.as_deref(), Some(r"^can't ignore\s+\d+"));
        assert_eq!(user_rule.on_empty.as_deref(), Some("synced"));

        // 3. Eject built-in progress rules (canonical prefix + exact regex) — test EVERY built-in rule!
        let docker_toml = exec_cli(
            &ws,
            Some(&user_filters),
            &["eject", "--", "docker", "build", "-t", "app:latest", "."],
            b"",
        )
        .unwrap();
        assert!(
            docker_toml.contains("# Ejected built-in progress filter for: docker build"),
            "{docker_toml}"
        );
        let docker_rule = verify_round_trip(&docker_toml);
        assert_eq!(docker_rule.command, vec!["docker", "build"]);

        for (cmd, expected_pattern) in known::progress_rules() {
            let mut argv = vec!["eject", "--"];
            argv.extend_from_slice(cmd);
            let ejected = exec_cli(&ws, Some(&user_filters), &argv, b"").unwrap();
            let parsed = verify_round_trip(&ejected);
            let expected_cmd: Vec<String> = cmd.iter().map(|w| (*w).to_owned()).collect();
            assert_eq!(parsed.command, expected_cmd, "{ejected}");
            assert_eq!(
                parsed.omit.as_deref(),
                Some(*expected_pattern),
                "pattern mismatch for {cmd:?}:\n{ejected}"
            );
        }

        // 4. Eject starter template for unknown command & profiled command.
        let starter_toml = exec_cli(
            &ws,
            Some(&user_filters),
            &["eject", "--", "my-custom-tool", "run"],
            b"",
        )
        .unwrap();
        assert!(
            starter_toml.contains("# Starter filter template for: my-custom-tool run"),
            "{starter_toml}"
        );
        let starter_rule = verify_round_trip(&starter_toml);
        assert_eq!(starter_rule.command, vec!["my-custom-tool", "run"]);
        assert!(starter_rule.strip_empty);

        let profiled_starter = exec_cli(
            &ws,
            Some(&user_filters),
            &["eject", "--", "cargo", "clippy", "--all-targets"],
            b"",
        )
        .unwrap();
        assert!(
            profiled_starter.contains("built-in structured profile: lint"),
            "{profiled_starter}"
        );
        let _ = verify_round_trip(&profiled_starter);

        // 5. Empty command word rejected cleanly.
        let empty_err = exec_cli(&ws, Some(&user_filters), &["eject", "--", ""], b"").unwrap_err();
        assert!(
            format!("{empty_err:#}").contains("nonempty command prefix"),
            "{empty_err:#}"
        );

        // Strictly read-only: zero files created or modified.
        assert_eq!(snapshot_tree(&base), before);
        assert!(!project.join(".justless").exists());
    }

    #[test]
    fn show_reports_deptree_profile_and_bypasses_for_polyglot_dependency_trees() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let project = base.join("repo");
        fs::create_dir_all(&project).unwrap();
        let missing_user = base.join("missing.toml");
        let ws = test_workspace(&project);

        for argv in [
            vec!["show", "--json", "--", "poetry", "show", "--tree"],
            vec!["show", "--json", "--", "composer", "show", "--tree"],
            vec!["show", "--json", "--", "mix", "deps.tree"],
            vec![
                "show",
                "--json",
                "--",
                "swift",
                "package",
                "show-dependencies",
            ],
            vec![
                "show",
                "--json",
                "--",
                "dotnet",
                "list",
                "package",
                "--include-transitive",
            ],
            vec![
                "show",
                "--json",
                "--",
                "dotnet",
                "list",
                "MyApp.csproj",
                "package",
                "--vulnerable",
            ],
        ] {
            let raw = exec_cli(&ws, Some(&missing_user), &argv, b"").unwrap();
            let parsed: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(
                parsed["match_kind"], "builtin_profile",
                "{argv:?} => {parsed}"
            );
            assert_eq!(parsed["profile"], "deptree", "{argv:?} => {parsed}");
            assert_eq!(parsed["routed_by_hooks"], true, "{argv:?} => {parsed}");
            assert_eq!(parsed["known_routes"], true, "{argv:?} => {parsed}");
        }

        // Human-readable `filters show` text also reports `deptree` clearly.
        let text = exec_cli(
            &ws,
            Some(&missing_user),
            &["show", "--", "poetry", "show", "--tree"],
            b"",
        )
        .unwrap();
        assert!(
            text.contains("built-in structured profile (deptree)"),
            "{text}"
        );
        assert!(
            text.contains("Routed by hooks: yes (built-in known::routes)"),
            "{text}"
        );

        // Bypass forms report `none` and `routed_by_hooks: false`.
        for bypass in [
            vec!["show", "--json", "--", "poetry", "show"],
            vec!["show", "--json", "--", "poetry", "show", "--tree", "--help"],
            vec!["show", "--json", "--", "composer", "show"],
            vec![
                "show", "--json", "--", "composer", "show", "--tree", "-f", "json",
            ],
            vec![
                "show",
                "--json",
                "--",
                "mix",
                "deps.tree",
                "--format",
                "dot",
            ],
            vec![
                "show",
                "--json",
                "--",
                "swift",
                "package",
                "show-dependencies",
                "--format",
                "json",
            ],
            vec![
                "show",
                "--json",
                "--",
                "swift",
                "package",
                "show-dependencies",
                "--format",
                "dot",
            ],
            vec![
                "show",
                "--json",
                "--",
                "swift",
                "package",
                "show-dependencies",
                "--format",
                "flatlist",
            ],
            vec![
                "show", "--json", "--", "dotnet", "list", "package", "--format", "json",
            ],
            vec![
                "show",
                "--json",
                "--",
                "dotnet",
                "list",
                "MyApp.csproj",
                "package",
                "--format=json",
            ],
            vec!["show", "--json", "--", "dotnet", "list", "package", "-h"],
        ] {
            let raw = exec_cli(&ws, Some(&missing_user), &bypass, b"").unwrap();
            let parsed: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(parsed["match_kind"], "none", "{bypass:?} => {parsed}");
            assert_eq!(parsed["routed_by_hooks"], false, "{bypass:?} => {parsed}");
        }

        // `npm ls --json` still resolves to `json` profile, never `deptree`.
        let npm_json_raw = exec_cli(
            &ws,
            Some(&missing_user),
            &["show", "--json", "--", "npm", "ls", "--json"],
            b"",
        )
        .unwrap();
        let npm_json: Value = serde_json::from_str(&npm_json_raw).unwrap();
        assert_eq!(npm_json["match_kind"], "builtin_profile");
        assert_eq!(npm_json["profile"], "json");
        assert!(!project.join(".justless").exists());
    }

    #[test]
    fn show_and_eject_report_all_builtin_test_diff_diagnostic_and_linter_compactors() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let project = base.join("repo");
        fs::create_dir_all(&project).unwrap();
        let missing_user = base.join("missing.toml");
        let ws = test_workspace(&project);
        let before = snapshot_tree(&base);

        // 1. Test runners (pure built-in structured compactors without a progress rule).
        for (cmd, expected_profile, expected_routed) in [
            (vec!["cargo", "test"], "test summary (cargo)", true),
            (
                vec!["cargo", "+nightly", "test", "--workspace"],
                "test summary (cargo)",
                true,
            ),
            (
                vec!["cargo", "nextest", "run"],
                "test summary (cargo nextest)",
                true,
            ),
            (vec!["pytest"], "test summary (pytest)", true),
            (vec!["uv", "run", "pytest"], "test summary (pytest)", true),
            (
                vec!["poetry", "run", "pytest", "tests/"],
                "test summary (pytest)",
                true,
            ),
            (
                vec!["python", "-m", "pytest"],
                "test summary (pytest)",
                true,
            ),
            (
                vec!["python", "-m", "unittest"],
                "test summary (unittest)",
                true,
            ),
            (vec!["go", "test", "./..."], "test summary (go)", true),
            (vec!["bazel", "test", "//..."], "test summary (bazel)", true),
            (vec!["rails", "test"], "test summary (minitest)", true),
            (
                vec!["bundle", "exec", "rails", "test"],
                "test summary (minitest)",
                true,
            ),
            (vec!["rake", "test"], "test summary (minitest)", true),
            (
                vec!["zig", "test", "src/main.zig"],
                "test summary (zig)",
                true,
            ),
            (vec!["zig", "build", "test"], "test summary (zig)", true),
            (vec!["npx", "mocha"], "test summary (mocha)", true),
            (vec!["rspec"], "test summary (rspec)", true),
            (
                vec!["bundle", "exec", "rspec"],
                "test summary (rspec)",
                true,
            ),
            (
                vec!["php", "artisan", "test"],
                "test summary (phpunit)",
                true,
            ),
            (vec!["dotnet", "test"], "test summary (dotnet)", true),
            (vec!["mvn", "test"], "test summary (maven)", true),
            (vec!["gradle", "test"], "test summary (gradle)", true),
            (vec!["./gradlew", "test"], "test summary (gradle)", true),
            (vec!["swift", "test"], "test summary (swift)", true),
            (vec!["mix", "test"], "test summary (mix)", true),
            (vec!["dart", "test"], "test summary (dart)", true),
            (vec!["flutter", "test"], "test summary (flutter)", true),
            (
                vec!["npx", "playwright", "test"],
                "test summary (playwright)",
                true,
            ),
            (vec!["npx", "jest"], "test summary (jest)", true),
            (vec!["npx", "vitest", "run"], "test summary (vitest)", true),
            (vec!["bun", "test"], "test summary (bun)", true),
            (vec!["node", "--test"], "test summary (node)", true),
            (vec!["npm", "test"], "test summary (js)", true),
        ] {
            let mut argv = vec!["show", "--json", "--"];
            argv.extend_from_slice(&cmd);
            let raw = exec_cli(&ws, Some(&missing_user), &argv, b"").unwrap();
            let parsed: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(
                parsed["match_kind"], "builtin_profile",
                "{cmd:?} => {parsed}"
            );
            assert_eq!(parsed["profile"], expected_profile, "{cmd:?} => {parsed}");
            assert_eq!(
                parsed["routed_by_hooks"], expected_routed,
                "{cmd:?} => {parsed}"
            );

            let mut text_argv = vec!["show", "--"];
            text_argv.extend_from_slice(&cmd);
            let text = exec_cli(&ws, Some(&missing_user), &text_argv, b"").unwrap();
            assert!(
                text.contains(&format!("built-in structured profile ({expected_profile})")),
                "{cmd:?} => {text}"
            );
        }

        // 2. Diff & lockfile summaries.
        for (cmd, expected_profile, expected_routed) in [
            (vec!["git", "diff"], "diff summary (git diff)", true),
            (
                vec!["git", "--no-pager", "diff", "--cached"],
                "diff summary (git diff)",
                true,
            ),
            (vec!["git", "show", "HEAD"], "diff summary (git show)", true),
            (
                vec!["git", "log", "-p", "-n", "2"],
                "diff summary (git log -p)",
                true,
            ),
            (vec!["gh", "pr", "diff"], "diff summary (gh pr diff)", true),
            (
                vec!["glab", "mr", "diff", "42"],
                "diff summary (glab mr diff)",
                false,
            ),
        ] {
            let mut argv = vec!["show", "--json", "--"];
            argv.extend_from_slice(&cmd);
            let raw = exec_cli(&ws, Some(&missing_user), &argv, b"").unwrap();
            let parsed: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(
                parsed["match_kind"], "builtin_profile",
                "{cmd:?} => {parsed}"
            );
            assert_eq!(parsed["profile"], expected_profile, "{cmd:?} => {parsed}");
            assert_eq!(
                parsed["routed_by_hooks"], expected_routed,
                "{cmd:?} => {parsed}"
            );
        }

        // 3. Compiler, build, IaC, cloud, and linter compactors (pure structured profiles).
        for (cmd, expected_profile, expected_routed) in [
            (vec!["cargo", "clippy"], "lint", true),
            (vec!["cargo", "check"], "lint", true),
            (vec!["cargo", "build"], "lint", true),
            (vec!["tsc", "--noEmit"], "lint", true),
            (vec!["go", "build", "./..."], "lint", true),
            (vec!["go", "vet", "./..."], "lint", true),
            (vec!["tflint"], "lint", true),
            (vec!["bandit", "-r", "."], "lint", true),
            (vec!["semgrep", "--config", "auto"], "lint", true),
            (vec!["helm", "lint", "."], "lint", true),
            (vec!["cargo", "deny", "check"], "lint", true),
            (vec!["phpstan", "analyse"], "lint", true),
            (vec!["clang-tidy", "src/main.cpp"], "lint", true),
            (vec!["yamllint", "."], "lint", true),
            (vec!["dart", "analyze"], "lint", true),
            (
                vec!["podman", "build", "."],
                "container build (podman)",
                true,
            ),
            (vec!["pulumi", "preview"], "plan summary (pulumi)", true),
            (vec!["kubectl", "diff", "-f", "k8s/"], "kubectl diff", true),
            (
                vec!["journalctl", "-u", "nginx", "-n", "50"],
                "system logs (journalctl)",
                true,
            ),
        ] {
            let mut argv = vec!["show", "--json", "--"];
            argv.extend_from_slice(&cmd);
            let raw = exec_cli(&ws, Some(&missing_user), &argv, b"").unwrap();
            let parsed: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(
                parsed["match_kind"], "builtin_profile",
                "{cmd:?} => {parsed}"
            );
            assert_eq!(parsed["profile"], expected_profile, "{cmd:?} => {parsed}");
            assert_eq!(
                parsed["routed_by_hooks"], expected_routed,
                "{cmd:?} => {parsed}"
            );
        }

        // 4. Commands where BOTH a built-in progress rule AND a structured compactor apply:
        //    JSON sets both `builtin_progress` and `profile`, text displays `Structured view:`,
        //    and `filters eject` notes the built-in structured profile.
        for (cmd, expected_profile) in [
            (vec!["terraform", "plan"], "plan summary (terraform)"),
            (vec!["tofu", "plan"], "plan summary (tofu)"),
            (vec!["docker", "build", "."], "container build (docker)"),
            (vec!["phpunit"], "test summary (phpunit)"),
            (vec!["ctest"], "test summary (ctest)"),
            (vec!["deno", "test"], "test summary (deno)"),
            (vec!["deno", "lint"], "lint"),
            (
                vec!["xcodebuild", "-scheme", "App", "build"],
                "build/test summary (xcodebuild)",
            ),
        ] {
            let mut json_argv = vec!["show", "--json", "--"];
            json_argv.extend_from_slice(&cmd);
            let raw = exec_cli(&ws, Some(&missing_user), &json_argv, b"").unwrap();
            let parsed: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(
                parsed["match_kind"], "builtin_progress",
                "{cmd:?} => {parsed}"
            );
            assert_eq!(parsed["profile"], expected_profile, "{cmd:?} => {parsed}");
            assert_eq!(parsed["routed_by_hooks"], true, "{cmd:?} => {parsed}");

            let mut text_argv = vec!["show", "--"];
            text_argv.extend_from_slice(&cmd);
            let text = exec_cli(&ws, Some(&missing_user), &text_argv, b"").unwrap();
            assert!(text.contains("built-in progress rule"), "{cmd:?} => {text}");
            assert!(
                text.contains(&format!(
                    "Structured view: {expected_profile} (built-in structured profile also applies)"
                )),
                "{cmd:?} => {text}"
            );

            let mut eject_argv = vec!["eject", "--"];
            eject_argv.extend_from_slice(&cmd);
            let ejected = exec_cli(&ws, Some(&missing_user), &eject_argv, b"").unwrap();
            assert!(
                ejected.contains(&format!(
                    "# Note: this command also matches built-in structured profile: {expected_profile}"
                )),
                "{cmd:?} => {ejected}"
            );
        }

        // 5. `filters eject` starter templates carry the exact built-in compactor hint.
        for (cmd, expected_profile) in [
            (vec!["cargo", "test"], "test summary (cargo)"),
            (vec!["pytest"], "test summary (pytest)"),
            (vec!["bazel", "test", "//..."], "test summary (bazel)"),
            (vec!["rails", "test"], "test summary (minitest)"),
            (vec!["zig", "test", "src/main.zig"], "test summary (zig)"),
            (vec!["npx", "mocha"], "test summary (mocha)"),
            (vec!["git", "diff"], "diff summary (git diff)"),
        ] {
            let mut argv = vec!["eject", "--"];
            argv.extend_from_slice(&cmd);
            let ejected = exec_cli(&ws, Some(&missing_user), &argv, b"").unwrap();
            assert!(
                ejected.contains(&format!(
                    "# Note: this command already matches built-in structured profile: {expected_profile}"
                )),
                "{cmd:?} => {ejected}"
            );
        }

        // 6. Negative display-oriented gating: machine formats, interactive debuggers,
        //    watch modes, non-patch diff stats, file-printing `git show`, and help/version
        //    flags MUST report `Match: none (ordinary preview)` (`match_kind == "none"`).
        for negative in [
            vec!["go", "test", "-json", "./..."],
            vec!["go", "test", "--json", "./..."],
            vec!["pytest", "--pdb"],
            vec!["uv", "run", "pytest", "--pdb"],
            vec!["pytest", "--collect-only"],
            vec!["pytest", "--help"],
            vec!["git", "diff", "--name-only"],
            vec!["git", "diff", "--name-status"],
            vec!["git", "diff", "--numstat"],
            vec!["git", "diff", "--stat"],
            vec!["git", "diff", "--raw"],
            vec!["git", "diff", "-z"],
            vec!["git", "diff", "--json"],
            vec!["git", "show", "HEAD:src/main.rs"],
            vec!["git", "show", "--stat", "HEAD"],
            vec!["git", "show", "--name-only", "HEAD"],
            vec!["gh", "pr", "diff", "--name-only"],
            vec!["npx", "mocha", "--reporter", "json"],
            vec!["mocha", "--watch"],
            vec!["cargo", "test", "--", "--format", "json"],
            vec!["cargo", "test", "--", "--format=json"],
            vec!["cargo", "test", "--message-format=json"],
            vec!["cargo", "test", "--", "--list"],
            vec!["cargo", "test", "--no-run"],
            vec![
                "cargo",
                "nextest",
                "run",
                "--message-format",
                "libtest-json",
            ],
            vec!["cargo", "nextest", "list"],
            vec!["bazel", "test", "--help"],
            vec!["tsc", "--version"],
            vec!["cargo", "clippy", "--message-format=json"],
            vec!["cargo", "check", "--message-format", "json"],
            vec!["go", "build", "-json", "./..."],
            vec!["tflint", "--format", "json"],
            vec!["bandit", "-f", "json", "-r", "."],
            vec!["semgrep", "--json"],
            vec!["cargo", "deny", "check", "--format", "json"],
            vec!["rspec", "--format", "json"],
            vec!["npx", "playwright", "test", "--reporter=json"],
            vec!["journalctl", "-f"],
            vec!["journalctl", "-o", "json"],
        ] {
            let mut json_argv = vec!["show", "--json", "--"];
            json_argv.extend_from_slice(&negative);
            let raw = exec_cli(&ws, Some(&missing_user), &json_argv, b"").unwrap();
            let parsed: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(parsed["match_kind"], "none", "{negative:?} => {parsed}");
            assert!(parsed["profile"].is_null(), "{negative:?} => {parsed}");

            let mut text_argv = vec!["show", "--"];
            text_argv.extend_from_slice(&negative);
            let text = exec_cli(&ws, Some(&missing_user), &text_argv, b"").unwrap();
            assert!(
                text.contains("Match:           none (ordinary preview)"),
                "{negative:?} => {text}"
            );
        }

        // 7. Custom rule shadowing a profiled command still displays `Structured view:`.
        fs::write(
            project.join(".justless.toml"),
            "[[filters]]\ncommand = [\"cargo\", \"test\"]\nomit = \"^running 0 tests$\"\n",
        )
        .unwrap();
        let custom_text = exec_cli(
            &ws,
            Some(&missing_user),
            &["show", "--", "cargo", "test"],
            b"",
        )
        .unwrap();
        assert!(
            custom_text.contains("Match:           custom project rule #1"),
            "{custom_text}"
        );
        assert!(
            custom_text.contains(
                "Structured view: test summary (cargo) (built-in structured profile also applies)"
            ),
            "{custom_text}"
        );
        fs::remove_file(project.join(".justless.toml")).unwrap();

        // Strictly read-only: zero files created or modified.
        assert_eq!(snapshot_tree(&base), before);
        assert!(!project.join(".justless").exists());
    }

    #[test]
    fn show_and_eject_report_wave27_security_linters_cloud_views_and_machine_bypasses() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let project = base.join("repo");
        fs::create_dir_all(&project).unwrap();
        let missing_user = base.join("missing.toml");
        let ws = test_workspace(&project);
        let before = snapshot_tree(&base);

        // 1. Positive Wave 27-7 security linters & cloud views.
        for (cmd, expected_profile, expected_routed) in [
            (vec!["oxlint"], "lint", true),
            (vec!["oxlint", "src/"], "lint", true),
            (vec!["npx", "oxlint", "src/"], "lint", true),
            (vec!["trivy", "fs", "."], "lint", true),
            (vec!["trivy", "config", "."], "lint", true),
            (vec!["trivy", "repo", "."], "lint", true),
            (vec!["checkov", "-d", "."], "lint", true),
            (vec!["detekt"], "lint", true),
            (vec!["detekt", "--input", "src/"], "lint", true),
            (vec!["gitleaks", "detect"], "lint", true),
            (vec!["gitleaks", "detect", "-v"], "lint", true),
            (vec!["gitleaks", "protect"], "lint", true),
            (vec!["gitleaks", "protect", "--staged"], "lint", true),
            (vec!["terraform", "validate"], "terraform validate", true),
            (vec!["tofu", "validate"], "tofu validate", true),
            (vec!["terragrunt", "validate"], "terragrunt validate", true),
            (
                vec!["kubectl", "rollout", "history", "deploy/api"],
                "kubectl rollout history",
                true,
            ),
            (
                vec!["oc", "rollout", "history", "deploy/api"],
                "kubectl rollout history",
                true,
            ),
            (
                vec!["aws", "ec2", "describe-instances", "--output", "text"],
                "aws ec2 describe-instances",
                false,
            ),
            (
                vec!["gcloud", "sql", "instances", "list"],
                "gcloud list",
                false,
            ),
            (vec!["az", "aks", "nodepool", "list"], "az list", false),
        ] {
            let mut json_argv = vec!["show", "--json", "--"];
            json_argv.extend_from_slice(&cmd);
            let raw = exec_cli(&ws, Some(&missing_user), &json_argv, b"").unwrap();
            let parsed: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(
                parsed["match_kind"], "builtin_profile",
                "{cmd:?} => {parsed}"
            );
            assert_eq!(parsed["profile"], expected_profile, "{cmd:?} => {parsed}");
            assert_eq!(
                parsed["routed_by_hooks"], expected_routed,
                "{cmd:?} => {parsed}"
            );

            let mut text_argv = vec!["show", "--"];
            text_argv.extend_from_slice(&cmd);
            let text = exec_cli(&ws, Some(&missing_user), &text_argv, b"").unwrap();
            assert!(
                text.contains(&format!("built-in structured profile ({expected_profile})")),
                "{cmd:?} => {text}"
            );
        }

        // 2. Eject starter templates note the built-in profile for new compactors.
        for (cmd, expected_profile) in [
            (vec!["trivy", "fs", "."], "lint"),
            (vec!["gitleaks", "detect"], "lint"),
            (vec!["terraform", "validate"], "terraform validate"),
            (
                vec!["kubectl", "rollout", "history", "deploy/api"],
                "kubectl rollout history",
            ),
            (
                vec!["aws", "ec2", "describe-instances", "--output", "text"],
                "aws ec2 describe-instances",
            ),
        ] {
            let mut argv = vec!["eject", "--"];
            argv.extend_from_slice(&cmd);
            let ejected = exec_cli(&ws, Some(&missing_user), &argv, b"").unwrap();
            assert!(
                ejected.contains(&format!(
                    "# Note: this command already matches built-in structured profile: {expected_profile}"
                )),
                "{cmd:?} => {ejected}"
            );
        }

        // 3. Negative machine-format & single-revision flags strictly report
        //    `Match: none (ordinary preview)` and `routed_by_hooks == false`.
        for negative in [
            vec!["oxlint", "--format", "json"],
            vec!["oxlint", "-f", "json"],
            vec!["trivy", "fs", "-f", "json"],
            vec!["trivy", "fs", "-f", "json", "."],
            vec!["trivy", "fs", "--format=sarif", "."],
            vec!["trivy", "config", "-o", "out.txt", "."],
            vec!["checkov", "-o", "json"],
            vec!["checkov", "-d", ".", "-o", "json"],
            vec!["checkov", "-d", ".", "--output=sarif"],
            vec!["detekt", "--report", "sarif:out.sarif"],
            vec!["detekt", "-r", "xml:build/detekt.xml"],
            vec!["detekt", "--auto-correct"],
            vec!["gitleaks", "detect", "-f", "json"],
            vec!["gitleaks", "detect", "-f", "sarif"],
            vec!["gitleaks", "protect", "--report-format=json"],
            vec!["terraform", "validate", "-json"],
            vec!["terraform", "validate", "--json"],
            vec!["tofu", "validate", "-json"],
            vec!["kubectl", "rollout", "history", "--revision=2"],
            vec![
                "kubectl",
                "rollout",
                "history",
                "deploy/api",
                "--revision=2",
            ],
            vec!["kubectl", "rollout", "history", "deploy/api", "-o", "yaml"],
            vec!["kubectl", "rollout", "history", "deploy/api", "-o", "json"],
            vec!["oc", "rollout", "history", "deploy/api", "--revision=2"],
            vec!["aws", "ec2", "describe-instances", "--output", "json"],
            vec!["aws", "ec2", "describe-instances", "-o", "yaml"],
            vec!["gcloud", "sql", "instances", "list", "--format", "json"],
            vec!["az", "aks", "nodepool", "list", "-o", "json"],
        ] {
            let mut json_argv = vec!["show", "--json", "--"];
            json_argv.extend_from_slice(&negative);
            let raw = exec_cli(&ws, Some(&missing_user), &json_argv, b"").unwrap();
            let parsed: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(parsed["match_kind"], "none", "{negative:?} => {parsed}");
            assert!(parsed["profile"].is_null(), "{negative:?} => {parsed}");
            assert_eq!(parsed["routed_by_hooks"], false, "{negative:?} => {parsed}");

            let mut text_argv = vec!["show", "--"];
            text_argv.extend_from_slice(&negative);
            let text = exec_cli(&ws, Some(&missing_user), &text_argv, b"").unwrap();
            assert!(
                text.contains("Match:           none (ordinary preview)"),
                "{negative:?} => {text}"
            );
        }

        // Strictly read-only: zero files created or modified.
        assert_eq!(snapshot_tree(&base), before);
        assert!(!project.join(".justless").exists());
    }

    #[test]
    fn show_and_eject_report_wave31_security_audits_helm_compose_and_cloud_lists() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let project = base.join("repo");
        fs::create_dir_all(&project).unwrap();
        let missing_user = base.join("missing.toml");
        let ws = test_workspace(&project);
        let before = snapshot_tree(&base);

        // 1. Positive Wave 31 display-oriented security audit, Helm, Compose, and Cloud views.
        for (cmd, expected_profile, expected_known_routes) in [
            (vec!["pip-audit"], "security audit", true),
            (
                vec!["pip-audit", "-r", "requirements.txt"],
                "security audit",
                true,
            ),
            (vec!["uv", "run", "pip-audit"], "security audit", true),
            (vec!["poetry", "run", "pip-audit"], "security audit", true),
            (vec!["uvx", "pip-audit"], "security audit", true),
            (vec!["bundle-audit"], "security audit", true),
            (vec!["bundle-audit", "check"], "security audit", true),
            (vec!["bundler-audit", "check"], "security audit", true),
            (vec!["bundle", "audit"], "security audit", true),
            (vec!["bundle", "audit", "check"], "security audit", true),
            (
                vec!["bundle", "exec", "bundle-audit"],
                "security audit",
                true,
            ),
            (
                vec!["bundle", "exec", "bundle", "audit"],
                "security audit",
                true,
            ),
            (vec!["helm", "history", "web"], "helm history", true),
            (
                vec!["helm", "-n", "prod", "history", "web"],
                "helm history",
                true,
            ),
            (vec!["helm", "status", "web"], "helm status", true),
            (
                vec!["helm", "-n", "prod", "status", "web", "--show-resources"],
                "helm status",
                true,
            ),
            (vec!["docker", "compose", "ps"], "docker compose ps", false),
            (
                vec!["docker", "compose", "-f", "compose.yml", "ps", "-a"],
                "docker compose ps",
                false,
            ),
            (vec!["podman", "compose", "ps"], "docker compose ps", false),
            (vec!["docker-compose", "ps"], "docker compose ps", true),
            (vec!["podman-compose", "ps"], "docker compose ps", true),
            (
                vec!["gcloud", "run", "services", "list"],
                "gcloud list",
                true,
            ),
            (
                vec![
                    "gcloud",
                    "--project",
                    "acme-prod",
                    "run",
                    "services",
                    "list",
                ],
                "gcloud list",
                true,
            ),
            (vec!["az", "webapp", "list"], "az list", true),
            (vec!["az", "webapp", "list", "-o", "table"], "az list", true),
            (
                vec![
                    "az",
                    "--subscription",
                    "prod",
                    "webapp",
                    "list",
                    "-o",
                    "table",
                ],
                "az list",
                true,
            ),
            (vec!["az", "containerapp", "list"], "az list", true),
            (
                vec!["az", "containerapp", "list", "-o", "table"],
                "az list",
                true,
            ),
        ] {
            let mut json_argv = vec!["show", "--json", "--"];
            json_argv.extend_from_slice(&cmd);
            let raw = exec_cli(&ws, Some(&missing_user), &json_argv, b"").unwrap();
            let parsed: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(
                parsed["match_kind"], "builtin_profile",
                "{cmd:?} => {parsed}"
            );
            assert_eq!(parsed["profile"], expected_profile, "{cmd:?} => {parsed}");
            assert_eq!(parsed["routed_by_hooks"], true, "{cmd:?} => {parsed}");
            assert_eq!(
                parsed["known_routes"], expected_known_routes,
                "{cmd:?} => {parsed}"
            );

            let mut text_argv = vec!["show", "--"];
            text_argv.extend_from_slice(&cmd);
            let text = exec_cli(&ws, Some(&missing_user), &text_argv, b"").unwrap();
            assert!(
                text.contains(&format!("built-in structured profile ({expected_profile})")),
                "{cmd:?} => {text}"
            );
        }

        // 2. Eject starter templates note the active structured profile.
        for (cmd, expected_profile) in [
            (vec!["pip-audit"], "security audit"),
            (vec!["bundle-audit"], "security audit"),
            (vec!["helm", "history", "web"], "helm history"),
            (vec!["helm", "status", "web"], "helm status"),
            (vec!["docker", "compose", "ps"], "docker compose ps"),
            (vec!["az", "webapp", "list", "-o", "table"], "az list"),
        ] {
            let mut argv = vec!["eject", "--"];
            argv.extend_from_slice(&cmd);
            let ejected = exec_cli(&ws, Some(&missing_user), &argv, b"").unwrap();
            assert!(
                ejected.contains(&format!(
                    "# Note: this command already matches built-in structured profile: {expected_profile}"
                )),
                "{cmd:?} => {ejected}"
            );
        }

        // 3. Negative machine-format, mutating, quiet, and service-list flags MUST report
        //    `Match: none (ordinary preview)` and `routed_by_hooks: false`.
        for negative in [
            vec!["pip-audit", "-f", "json"],
            vec!["pip-audit", "--fix"],
            vec!["pip-audit", "-o", "report.json"],
            vec!["uv", "run", "pip-audit", "--fix"],
            vec!["poetry", "run", "pip-audit", "-f", "json"],
            vec!["bundle-audit", "update"],
            vec!["bundle-audit", "check", "--update"],
            vec!["bundle-audit", "check", "-F", "json"],
            vec!["bundle-audit", "stats"],
            vec!["bundle", "audit", "update"],
            vec!["bundle", "audit", "stats"],
            vec!["bundle", "exec", "bundle-audit", "update"],
            vec!["helm", "history", "web", "-o", "json"],
            vec!["helm", "history", "web", "-o", "yaml"],
            vec!["helm", "history", "web", "--output=json"],
            vec!["helm", "history", "web", "-oyaml"],
            vec!["helm", "status", "web", "-o", "json"],
            vec!["helm", "status", "web", "-o", "yaml"],
            vec!["helm", "status", "web", "--output=yaml"],
            vec!["helm", "status", "web", "--debug"],
            vec!["docker", "compose", "ps", "--format", "json"],
            vec!["docker", "compose", "ps", "-q"],
            vec!["docker", "compose", "ps", "--quiet"],
            vec!["docker", "compose", "ps", "--services"],
            vec!["podman", "compose", "ps", "--format", "json"],
            vec!["podman", "compose", "ps", "-q"],
            vec!["podman", "compose", "ps", "--services"],
            vec!["docker-compose", "ps", "--format", "json"],
            vec!["podman-compose", "ps", "-q"],
            vec!["gcloud", "run", "services", "list", "--format", "json"],
            vec!["gcloud", "run", "services", "list", "--format=yaml"],
            vec!["gcloud", "run", "services", "list", "--uri"],
            vec!["az", "webapp", "list", "-o", "json"],
            vec!["az", "webapp", "list", "-o", "yaml"],
            vec!["az", "webapp", "list", "--output", "json"],
            vec!["az", "webapp", "list", "--output=yaml"],
            vec!["az", "containerapp", "list", "-o", "json"],
            vec!["az", "containerapp", "list", "-o", "yaml"],
            vec!["az", "containerapp", "list", "--output", "json"],
            vec!["az", "containerapp", "list", "--output=yaml"],
        ] {
            let mut json_argv = vec!["show", "--json", "--"];
            json_argv.extend_from_slice(&negative);
            let raw = exec_cli(&ws, Some(&missing_user), &json_argv, b"").unwrap();
            let parsed: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(parsed["match_kind"], "none", "{negative:?} => {parsed}");
            assert!(parsed["profile"].is_null(), "{negative:?} => {parsed}");
            assert_eq!(parsed["routed_by_hooks"], false, "{negative:?} => {parsed}");
            assert_eq!(parsed["known_routes"], false, "{negative:?} => {parsed}");

            let mut text_argv = vec!["show", "--"];
            text_argv.extend_from_slice(&negative);
            let text = exec_cli(&ws, Some(&missing_user), &text_argv, b"").unwrap();
            assert!(
                text.contains("Match:           none (ordinary preview)"),
                "{negative:?} => {text}"
            );
        }

        // Strictly read-only: zero files created or modified.
        assert_eq!(snapshot_tree(&base), before);
        assert!(!project.join(".justless").exists());
    }

    #[test]
    fn show_reports_wave34_kubectl_events_cargo_audit_deny_gh_lists_and_dev_env_wrappers() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let project = base.join("repo");
        fs::create_dir_all(&project).unwrap();
        let missing_user = base.join("missing.toml");
        let ws = test_workspace(&project);
        let before = snapshot_tree(&base);

        for (cmd, expected_profile) in [
            (vec!["kubectl", "events"], "kubectl events"),
            (
                vec!["kubectl", "-n", "prod", "events", "-A"],
                "kubectl events",
            ),
            (vec!["oc", "events"], "kubectl events"),
            (vec!["kubectl", "get", "events", "-A"], "kubectl get events"),
            (vec!["cargo", "audit"], "security audit"),
            (vec!["cargo", "+nightly", "audit"], "security audit"),
            (vec!["cargo-deny", "check"], "lint"),
            (vec!["cargo-deny", "check", "advisories"], "lint"),
            (vec!["gh", "run", "list"], "forge list"),
            (vec!["gh", "pr", "list", "-L", "50"], "forge list"),
            (vec!["gh", "issue", "ls", "-R", "acme/repo"], "forge list"),
            (
                vec!["mise", "exec", "--", "cargo", "audit"],
                "security audit",
            ),
            (
                vec!["mise", "x", "-q", "--", "kubectl", "events"],
                "kubectl events",
            ),
            (vec!["asdf", "exec", "gh", "pr", "list"], "forge list"),
            (
                vec!["volta", "run", "--node", "20", "cargo-deny", "check"],
                "lint",
            ),
        ] {
            // Standalone `cargo-deny check` routes through the lint profile, like
            // `cargo deny check`, rather than the preview-only list.
            let listed = !cmd.contains(&"cargo-deny");
            let mut json_argv = vec!["show", "--json", "--"];
            json_argv.extend_from_slice(&cmd);
            let raw = exec_cli(&ws, Some(&missing_user), &json_argv, b"").unwrap();
            let parsed: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(
                parsed["match_kind"], "builtin_profile",
                "{cmd:?} => {parsed}"
            );
            assert_eq!(parsed["profile"], expected_profile, "{cmd:?} => {parsed}");
            assert_eq!(parsed["routed_by_hooks"], true, "{cmd:?} => {parsed}");
            assert_eq!(parsed["known_routes"], listed, "{cmd:?} => {parsed}");
        }

        // Machine formats, watches, mutating subcommands and wrappers that may install
        // a runtime keep the ordinary preview.
        for negative in [
            vec!["kubectl", "events", "-o", "json"],
            vec!["kubectl", "events", "-oyaml"],
            vec!["kubectl", "events", "-w"],
            vec!["kubectl", "events", "--watch-only"],
            vec!["oc", "events", "--output=wide"],
            vec!["cargo", "audit", "fix"],
            vec!["cargo", "audit", "fetch"],
            vec!["cargo", "audit", "-f", "other.lock"],
            vec!["cargo", "audit", "bin", "target/release/app"],
            vec!["cargo-deny", "check", "--format", "json"],
            vec!["cargo-deny", "check", "-g", "graph.dot"],
            vec!["cargo-deny", "fetch"],
            vec!["gh", "run", "list", "--web"],
            vec!["gh", "pr", "list", "--template", "{{.}}"],
            vec!["mise", "exec", "python@3.12", "--", "cargo", "audit"],
            vec!["mise", "exec", "--", "cargo", "audit", "fix"],
            vec!["asdf", "exec", "kubectl", "events", "-w"],
            vec!["volta", "run", "--env", "A=1", "gh", "pr", "list"],
        ] {
            let mut json_argv = vec!["show", "--json", "--"];
            json_argv.extend_from_slice(&negative);
            let raw = exec_cli(&ws, Some(&missing_user), &json_argv, b"").unwrap();
            let parsed: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(parsed["match_kind"], "none", "{negative:?} => {parsed}");
            assert!(parsed["profile"].is_null(), "{negative:?} => {parsed}");
            assert_eq!(parsed["routed_by_hooks"], false, "{negative:?} => {parsed}");
            assert_eq!(parsed["known_routes"], false, "{negative:?} => {parsed}");
        }

        // Strictly read-only: zero files created or modified.
        assert_eq!(snapshot_tree(&base), before);
        assert!(!project.join(".justless").exists());
    }
}
