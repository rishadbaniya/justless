//! Single-project (`justless stats`) and cross-project (`justless stats --all`)
//! savings reports.
//!
//! Lives in the analytics layer (`justless_analytics`) so `history` (storage)
//! and `registry` (project paths) never depend on `proxy`, `rollouts`,
//! `agy_sessions`, or `tokens` transcript scanners.
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::BufReader;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::ArgMatches;
use serde::{Deserialize, Serialize};
use serde_json::json;

use justless_core::registry::{self, Entry, repository, temporary_folders};
use justless_core::text::{
    human_bytes, millis, now_ms, open_regular, percent, rounded, short, signed_bytes,
    signed_percent, utc_date_from_day,
};
use justless_core::tokens_core::{self, Estimate};
use justless_core::workspace::Workspace;
use justless_state::history::{
    Activity, ArchiveRecalls, DeltasSummary, GraphUsage, ObservationsSummary, OutlinesSummary,
    Recalls, Replayed, Summary, SummaryKind, Totals, add_run_estimate, archive_recalls, get,
    get_or_warn, observations_summary, skipped, summary, valid_run_id,
};

#[derive(Default, Serialize)]
struct FamilyStats {
    family: String,
    runs: u64,
    #[serde(flatten)]
    totals: Totals,
    reopened_runs: u64,
    reopen_percent: f64,
    estimated_tokens_net_saved: i64,
    full_reads: u64,
    targeted_lookups: u64,
    /// Lines of these runs that `history TEXT`, `lookup --logs` or `pack` printed.
    excerpts: u64,
    unchanged_runs: u64,
    /// Runs whose printed preview and footer were larger than the raw output.
    grown_runs: u64,
}

/// How a captured run's output was presented to the agent, derived strictly from
/// fields already stored in `record.json`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ViewKind {
    LintReport,
    TestSummary,
    DiffSummary,
    PlanSummary,
    SearchReport,
    ListingReport,
    InventoryView,
    DepTree,
    LogView,
    BuildLog,
    CliView,
    StructuredView,
    ExecScript,
    Unchanged,
    ClippedPreview,
    Verbatim,
}

impl ViewKind {
    const COUNT: usize = 16;
    const ALL: [Self; Self::COUNT] = [
        Self::LintReport,
        Self::TestSummary,
        Self::DiffSummary,
        Self::PlanSummary,
        Self::SearchReport,
        Self::ListingReport,
        Self::InventoryView,
        Self::DepTree,
        Self::LogView,
        Self::BuildLog,
        Self::CliView,
        Self::StructuredView,
        Self::ExecScript,
        Self::Unchanged,
        Self::ClippedPreview,
        Self::Verbatim,
    ];

    fn index(self) -> usize {
        self as usize
    }

    fn key(self) -> &'static str {
        match self {
            Self::LintReport => "lint",
            Self::TestSummary => "tests",
            Self::DiffSummary => "diff",
            Self::PlanSummary => "plan",
            Self::SearchReport => "search",
            Self::ListingReport => "listing",
            Self::InventoryView => "inventory",
            Self::DepTree => "deptree",
            Self::LogView => "logview",
            Self::BuildLog => "buildkit",
            Self::CliView => "cli_view",
            Self::StructuredView => "structured",
            Self::ExecScript => "exec",
            Self::Unchanged => "unchanged",
            Self::ClippedPreview => "preview",
            Self::Verbatim => "verbatim",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::LintReport => "lint report",
            Self::TestSummary => "test summary",
            Self::DiffSummary => "diff summary",
            Self::PlanSummary => "plan summary",
            Self::SearchReport => "search report",
            Self::ListingReport => "listing report",
            Self::InventoryView => "inventory view",
            Self::DepTree => "dependency tree",
            Self::LogView => "log view",
            Self::BuildLog => "build log",
            Self::CliView => "CLI view",
            Self::StructuredView => "structured view",
            Self::ExecScript => "exec script",
            Self::Unchanged => "unchanged rerun",
            Self::ClippedPreview => "clipped preview",
            Self::Verbatim => "verbatim",
        }
    }
}

fn classify_replaced_by_command(argv: &[String], label: &str) -> ViewKind {
    if !argv.is_empty() {
        let words: Vec<&str> = argv.iter().map(String::as_str).collect();
        if justless_shell::known::deptree_profile(&words).is_some() {
            return ViewKind::DepTree;
        }
        if justless_reports::lockdiff::applies(&words) {
            return ViewKind::DiffSummary;
        }
        match justless_shell::filters::profile(&words) {
            Some(justless_shell::filters::Profile::Logs) => return ViewKind::LogView,
            Some(justless_shell::filters::Profile::Lint) => return ViewKind::LintReport,
            Some(profile) if profile.inventory() => return ViewKind::InventoryView,
            _ => {}
        }
        if justless_reports::lint::known_tool_for_words(&words).is_some() {
            return ViewKind::LintReport;
        }
        if let Some(compactor) = justless_reports::summary::compactor_label(&words) {
            if compactor == "lint" {
                return ViewKind::LintReport;
            }
            if compactor == "system logs (journalctl)" {
                return ViewKind::LogView;
            }
            if compactor.starts_with("container build") {
                return ViewKind::BuildLog;
            }
            if compactor == "kubectl diff" {
                return ViewKind::DiffSummary;
            }
            if matches!(
                compactor,
                "terraform validate"
                    | "tofu validate"
                    | "terragrunt validate"
                    | "kubectl rollout history"
                    | "helm status"
                    | "helm history"
            ) {
                return ViewKind::StructuredView;
            }
            if matches!(
                compactor,
                "helm manifest"
                    | "aws s3 ls"
                    | "aws ec2 describe-instances"
                    | "gcloud list"
                    | "az list"
                    | "aws stack events"
            ) {
                return ViewKind::CliView;
            }
        }
        if justless_reports::inventory::extra_inventory_kind(&words).is_some() {
            return ViewKind::InventoryView;
        }
        if justless_reports::inventory::cli_view_tag(&words).is_some()
            || justless_reports::gitview::View::select(&words, usize::MAX).is_some()
        {
            return ViewKind::CliView;
        }
        return ViewKind::StructuredView;
    }
    match label {
        "trivy" | "trivy fs" | "trivy config" | "trivy repo" | "checkov" | "detekt"
        | "gitleaks" | "gitleaks detect" | "gitleaks protect" | "oxlint" | "tflint" | "bandit"
        | "semgrep" | "semgrep scan" | "helm lint" | "cargo deny" | "cargo deny check"
        | "cargo-deny" | "cargo-deny check" | "cargo clippy" => ViewKind::LintReport,
        "docker compose ps" | "podman compose ps" => ViewKind::InventoryView,
        "cargo tree"
        | "npm ls"
        | "npm list"
        | "pnpm ls"
        | "pnpm list"
        | "yarn list"
        | "pipdeptree"
        | "uv tree"
        | "poetry show --tree"
        | "composer show --tree"
        | "mix deps.tree"
        | "swift package show-dependencies"
        | "dotnet list package"
        | "go mod"
        | "mvn dependency:tree"
        | "gradle dependencies" => ViewKind::DepTree,
        "docker logs"
        | "docker compose logs"
        | "podman logs"
        | "podman compose logs"
        | "kubectl logs"
        | "oc logs"
        | "journalctl" => ViewKind::LogView,
        "docker build" | "docker compose build" | "podman build" | "podman compose build" => {
            ViewKind::BuildLog
        }
        "pip-audit"
        | "bundle-audit"
        | "bundler-audit"
        | "bundle audit"
        | "npm audit"
        | "pnpm audit"
        | "yarn audit"
        | "cargo audit"
        | "gcloud run"
        | "gcloud sql"
        | "gcloud compute"
        | "gcloud container"
        | "az aks"
        | "az webapp"
        | "az vm"
        | "kubectl describe"
        | "kubectl events"
        | "kubectl top"
        | "kubectl top pods"
        | "kubectl top nodes"
        | "oc describe"
        | "oc events"
        | "oc top"
        | "gh pr list"
        | "gh issue list"
        | "gh run list"
        | "gh release list"
        | "gh pr checks"
        | "gh pr view"
        | "gh issue view"
        | "gh run view"
        | "docker stats"
        | "podman stats"
        | "git status"
        | "git log"
        | "git branch"
        | "git tag"
        | "git stash list"
        | "git reflog"
        | "git blame"
        | "git worktree list"
        | "git submodule status" => ViewKind::CliView,
        "terraform validate"
        | "tofu validate"
        | "terragrunt validate"
        | "kubectl rollout history"
        | "oc rollout history"
        | "helm status"
        | "helm history" => ViewKind::StructuredView,
        _ => ViewKind::StructuredView,
    }
}

struct ViewInput<'a> {
    unchanged: bool,
    replaced: Option<&'a str>,
    summary_kind: &'a str,
    family: &'a str,
    label: &'a str,
    argv: &'a [String],
    raw_bytes: u64,
    shown: u64,
}

fn classify_view(input: &ViewInput<'_>) -> ViewKind {
    if input.unchanged {
        ViewKind::Unchanged
    } else if input.family.starts_with("exec ") {
        ViewKind::ExecScript
    } else if input.replaced.is_some() {
        match input.summary_kind {
            "tests" => ViewKind::TestSummary,
            "diff" => ViewKind::DiffSummary,
            "plan" => ViewKind::PlanSummary,
            "lint" => ViewKind::LintReport,
            "search" => ViewKind::SearchReport,
            "listing" => ViewKind::ListingReport,
            "inventory" => ViewKind::InventoryView,
            _ => classify_replaced_by_command(input.argv, input.label),
        }
    } else if input.shown < input.raw_bytes {
        ViewKind::ClippedPreview
    } else {
        ViewKind::Verbatim
    }
}

#[derive(Default, Serialize)]
struct ViewStats {
    kind: &'static str,
    #[serde(skip)]
    label: &'static str,
    runs: u64,
    #[serde(flatten)]
    totals: Totals,
    reopened_runs: u64,
    reopen_percent: f64,
    estimated_tokens_net_saved: i64,
}

#[derive(Default, Serialize)]
struct DayStats {
    date: String,
    runs: u64,
    #[serde(flatten)]
    totals: Totals,
}

/// Lightweight projection of `capture::Run` for `stats`, validating all
/// required `Run` fields while skipping unused collections with zero allocations.
#[derive(Deserialize)]
struct StatsRecord {
    id: String,
    #[serde(rename = "status")]
    _status: serde::de::IgnoredAny,
    raw_bytes: u64,
    preview_bytes: usize,
    #[serde(default)]
    completed_ms: u64,
    #[serde(default)]
    family: String,
    #[serde(default)]
    label: String,
    #[serde(default)]
    argv: Vec<String>,
    #[serde(default)]
    unchanged: bool,
    #[serde(default)]
    footer_bytes: usize,
    #[serde(default)]
    redaction: Option<justless_core::redact::Found>,
    #[serde(default)]
    replaced: Option<String>,
    #[serde(default)]
    summary: SummaryKind,
    #[serde(rename = "diagnostics")]
    _diagnostics: serde::de::IgnoredAny,
    #[serde(rename = "source_digests")]
    _source_digests: serde::de::IgnoredAny,
}

struct StatsData {
    count: u64,
    skipped_runs: u64,
    totals: Totals,
    estimate: Estimate,
    replayed: Replayed,
    secrets: u64,
    unredacted: u64,
    commands: Vec<FamilyStats>,
    views: Vec<ViewStats>,
    timeline: BTreeMap<u64, DayStats>,
}

#[derive(Default)]
struct FamilyAccum {
    stats: FamilyStats,
    estimate: Estimate,
}

#[derive(Default)]
struct ViewAccum {
    runs: u64,
    totals: Totals,
    reopened_runs: u64,
    estimate: Estimate,
}

/// Defense-in-depth validator for `record.label` before using it to refine a
/// coarse `family` in `stats`. Only accepts safe 1- to 3-word command labels
/// matching `history::label`'s grammar without control chars, path separators,
/// extra whitespace, secret-shaped tokens, or excessive length.
fn is_valid_stats_label(label: &str) -> bool {
    if label.is_empty()
        || label.len() > 48
        || label.chars().any(char::is_control)
        || label.contains(['/', '\\'])
    {
        return false;
    }
    let mut parts = label.split(' ');
    let Some(program) = parts.next() else {
        return false;
    };
    let is_program = |w: &str| {
        !w.is_empty()
            && !w.starts_with(['-', '.'])
            && w.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '+'))
    };
    let is_subword = |w: &str| {
        !w.is_empty()
            && w.starts_with(|c: char| c.is_ascii_lowercase())
            && w.chars().all(|c| c.is_ascii_lowercase() || c == '-')
    };
    if !is_program(program) {
        return false;
    }
    match (parts.next(), parts.next(), parts.next()) {
        (None, None, None) => {}
        (Some(sub), None, None) if is_subword(sub) => {}
        (Some("deps.tree" | "deps.get"), None, None) if program == "mix" => {}
        (Some("-m"), Some("pytest" | "unittest"), None)
            if matches!(program, "python" | "python3") => {}
        (Some("get"), Some(resource), None)
            if matches!(program, "kubectl" | "oc") && is_subword(resource) => {}
        (Some("top"), Some("pods" | "nodes"), None) if matches!(program, "kubectl" | "oc") => {}
        (Some("rollout"), Some("history" | "status"), None)
            if matches!(program, "kubectl" | "oc") => {}
        (Some("state"), Some("list"), None)
            if matches!(program, "terraform" | "tofu" | "terragrunt") => {}
        (Some("run-all"), Some("plan" | "validate" | "init"), None) if program == "terragrunt" => {}
        (Some("compose"), Some(sub), None)
            if matches!(program, "docker" | "podman") && is_subword(sub) => {}
        (Some("deny"), Some("check"), None) if program == "cargo" => {}
        (Some("pr" | "issue" | "run"), Some("list"), None) if program == "gh" => {}
        (Some("build"), Some("test"), None) if program == "zig" => {}
        (Some("package"), Some("show-dependencies"), None) if program == "swift" => {}
        (Some("list"), Some("package"), None) if program == "dotnet" => {}
        (Some("worktree"), Some("list"), None)
        | (Some("submodule"), Some("status"), None)
        | (Some("stash"), Some("list"), None)
            if program == "git" => {}
        (Some("show"), Some("--tree"), None) if matches!(program, "poetry" | "composer") => {}
        _ => return false,
    }
    crate::discover::sanitize_discover_label(label.to_owned()) == label
}

/// Refines a coarse `record.family` (such as `"cargo"`, `"git"`, `"go"`,
/// `"npm"`, or `"other"`) using the allowlisted `record.label` when `label`
/// names a more specific subcommand, matching `adaptive::key_str`.
fn display_command(family: &str, label: &str) -> String {
    if label != "other" && is_valid_stats_label(label) {
        let specific = family == "other"
            || label
                .strip_prefix(family)
                .is_some_and(|rest| rest.starts_with(' '));
        if specific {
            return label.to_owned();
        }
    }
    family.to_owned()
}

fn is_dev_env_wrapper_label(label: &str) -> bool {
    matches!(
        label,
        "mise" | "mise exec" | "mise x" | "asdf" | "asdf exec" | "volta" | "volta run"
    )
}

/// Refines `record.family` using both `record.label` and (when available) the
/// strictly allowlisted Wave 27–34 label from `record.argv` when that is more
/// specific than `record.label` (for example `gitleaks detect`,
/// `kubectl events`, `cargo-deny check`, `gh pr list`, `helm status`).
/// Also strips safe leading dev-environment wrappers (`mise exec --`,
/// `mise x --`, `asdf exec`, `volta run`) so wrapped runs roll up cleanly under
/// their inner tool family without ever unwrapping unsafe/env-bearing forms.
fn display_command_for_record(family: &str, label: &str, argv: &[String]) -> String {
    if !argv.is_empty() {
        let refs: Vec<&str> = argv.iter().map(String::as_str).collect();
        if (is_dev_env_wrapper_label(family) || is_dev_env_wrapper_label(label))
            && justless_shell::wrappers::effective(&refs).is_some()
        {
            let unwrapped = crate::discover::refine_stage_label(&refs)
                .unwrap_or_else(|| justless_state::history::label(&refs));
            if unwrapped != "other" && is_valid_stats_label(&unwrapped) {
                return unwrapped;
            }
        }
        if let Some(refined) = crate::discover::refine_stage_label(&refs)
            && is_valid_stats_label(&refined)
            && (label.is_empty()
                || label == "other"
                || refined
                    .strip_prefix(label)
                    .is_some_and(|rest| rest.starts_with(' '))
                || (label == "bundler-audit" && refined == "bundle-audit")
                || (label == "bundler" && refined == "bundle audit"))
        {
            return display_command(family, &refined);
        }
    }
    display_command(family, label)
}

/// Single-pass streaming scan of the `runs/` folder of each state folder in
/// `states` for `stats`: the project's own first, then its linked worktrees',
/// whose unreadable folders are passed over. A run ID found twice counts once.
fn collect_stats(states: &[&Path], since: u64) -> Result<StatsData> {
    let mut count = 0u64;
    let mut skipped_runs = 0u64;
    let mut totals = Totals::default();
    let mut estimate = Estimate::default();
    let mut replayed = Replayed::default();
    let (mut secrets, mut unredacted) = (0u64, 0u64);
    let mut families: BTreeMap<String, FamilyAccum> = BTreeMap::new();
    let mut view_accums: [ViewAccum; ViewKind::COUNT] = Default::default();
    let mut timeline: BTreeMap<u64, DayStats> = BTreeMap::new();
    let mut ids = HashSet::new();
    for (position, state) in states.iter().enumerate() {
        let runs_path = state.join("runs");
        if !runs_path.exists() {
            continue;
        }
        let entries = match fs::read_dir(&runs_path) {
            Ok(entries) => entries,
            Err(_) if position > 0 => continue,
            Err(error) => return Err(error.into()),
        };
        for entry in entries {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let id = entry.file_name().to_string_lossy().into_owned();
            let directory = entry.path();
            let record_path = directory.join("record.json");
            if !valid_run_id(&id) {
                if record_path.exists() || directory.join("stdout").exists() {
                    skipped(&id, &anyhow::anyhow!("invalid run ID"));
                    skipped_runs += 1;
                }
                continue;
            }
            if !ids.insert(id.clone()) {
                continue;
            }
            let (
                raw_bytes,
                preview_bytes,
                footer_bytes,
                completed_ms,
                family,
                label,
                argv,
                unchanged,
                found,
                replaced,
                summary_kind,
            ) = match open_regular(&record_path) {
                Ok(file) => {
                    let parsed = serde_json::from_reader::<_, StatsRecord>(BufReader::new(&file))
                        .context("decode run record");
                    match parsed {
                        Ok(record) => {
                            if record.id != id {
                                skipped(
                                    &id,
                                    &anyhow::anyhow!("run record does not match its directory"),
                                );
                                skipped_runs += 1;
                                continue;
                            }
                            let completed = if record.completed_ms > 0 {
                                record.completed_ms
                            } else {
                                file.metadata()
                                    .and_then(|meta| meta.modified())
                                    .map_or(0, millis)
                            };
                            let family = if record.family.is_empty() {
                                "legacy".into()
                            } else {
                                display_command_for_record(
                                    &record.family,
                                    &record.label,
                                    &record.argv,
                                )
                            };
                            (
                                record.raw_bytes,
                                record.preview_bytes,
                                record.footer_bytes,
                                completed,
                                family,
                                record.label,
                                record.argv,
                                record.unchanged,
                                record.redaction.map_or(0, |found| found.count),
                                record.replaced,
                                record.summary.kind,
                            )
                        }
                        Err(error) => {
                            skipped(&id, &error);
                            skipped_runs += 1;
                            continue;
                        }
                    }
                }
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    let Ok(modified) =
                        fs::metadata(directory.join("stdout")).and_then(|meta| meta.modified())
                    else {
                        continue;
                    };
                    (
                        0,
                        0,
                        0,
                        millis(modified),
                        "unknown".into(),
                        String::new(),
                        Vec::new(),
                        false,
                        0,
                        None,
                        String::new(),
                    )
                }
                Err(e) => {
                    skipped(&id, &anyhow::Error::new(e).context("read run record"));
                    skipped_runs += 1;
                    continue;
                }
            };
            // Count everything the agent received, including the footer.
            let shown = (preview_bytes + footer_bytes) as u64;
            count += 1;
            secrets += found;
            let c: Recalls = get_or_warn(&directory.join("recalls.json"));
            let later = c.replayed(&directory);
            totals.add(raw_bytes, shown, later);
            let classified =
                add_run_estimate(&mut estimate, &directory, raw_bytes, shown, later.bytes());
            replayed.add(later);
            unredacted += c.unredacted;

            let view = classify_view(&ViewInput {
                unchanged,
                replaced: replaced.as_deref(),
                summary_kind: &summary_kind,
                family: &family,
                label: &label,
                argv: &argv,
                raw_bytes,
                shown,
            });
            let v = &mut view_accums[view.index()];
            v.runs += 1;
            v.totals.add(raw_bytes, shown, later);
            v.reopened_runs += u64::from(c.full > 0);
            if let Some((content, initial, net)) = classified {
                v.estimate.add(content, initial, net);
            }

            let f = if let Some(existing) = families.get_mut(family.as_str()) {
                existing
            } else {
                let key = family.clone();
                families.entry(key).or_insert_with(|| FamilyAccum {
                    stats: FamilyStats {
                        family,
                        ..Default::default()
                    },
                    estimate: Estimate::default(),
                })
            };
            f.stats.runs += 1;
            f.stats.totals.add(raw_bytes, shown, later);
            f.stats.reopened_runs += u64::from(c.full > 0);
            f.stats.full_reads += c.full;
            f.stats.targeted_lookups += c.range + c.search + c.context;
            f.stats.excerpts += c.excerpts;
            f.stats.unchanged_runs += u64::from(unchanged);
            f.stats.grown_runs += u64::from(shown > raw_bytes);
            if let Some((content, initial, net)) = classified {
                f.estimate.add(content, initial, net);
            }

            // Retrievals are not timed, so they count on the day their run completed.
            if completed_ms >= since && completed_ms > 0 {
                let day = completed_ms / 86_400_000;
                let d = timeline.entry(day).or_insert_with(|| DayStats {
                    date: utc_date_from_day(day),
                    ..Default::default()
                });
                d.runs += 1;
                d.totals.add(raw_bytes, shown, later);
            }
        }
    }
    let mut commands: Vec<FamilyStats> = families
        .into_values()
        .map(|mut accum| {
            accum.stats.reopen_percent =
                rounded(percent(accum.stats.reopened_runs, accum.stats.runs));
            accum.stats.estimated_tokens_net_saved = accum.estimate.net_tokens();
            accum.stats
        })
        .collect();
    commands.sort_unstable_by(|a, b| {
        b.totals
            .net_saved_bytes
            .cmp(&a.totals.net_saved_bytes)
            .then_with(|| b.runs.cmp(&a.runs))
            .then_with(|| a.family.cmp(&b.family))
    });
    let mut views: Vec<ViewStats> = ViewKind::ALL
        .into_iter()
        .filter_map(|kind| {
            let accum = std::mem::take(&mut view_accums[kind.index()]);
            (accum.runs > 0).then(|| ViewStats {
                kind: kind.key(),
                label: kind.label(),
                runs: accum.runs,
                reopen_percent: rounded(percent(accum.reopened_runs, accum.runs)),
                reopened_runs: accum.reopened_runs,
                estimated_tokens_net_saved: accum.estimate.net_tokens(),
                totals: accum.totals,
            })
        })
        .collect();
    views.sort_unstable_by(|a, b| {
        b.totals
            .net_saved_bytes
            .cmp(&a.totals.net_saved_bytes)
            .then_with(|| a.kind.cmp(b.kind))
    });
    Ok(StatsData {
        count,
        skipped_runs,
        totals,
        estimate,
        replayed,
        secrets,
        unredacted,
        commands,
        views,
        timeline,
    })
}

fn activity_summary_lines(
    deltas: &DeltasSummary,
    outlines: &OutlinesSummary,
    graph: &GraphUsage,
    observations: &ObservationsSummary,
    recalls: &ArchiveRecalls,
    has_proxy: bool,
) -> Vec<String> {
    let mut lines = Vec::new();
    if deltas.views > 0 {
        lines.push(deltas.line());
    }
    if outlines.views > 0 {
        lines.push(outlines.line());
    }
    if graph.calls > 0 {
        lines.push(graph.line());
    }
    if observations.archived_results > 0 && !has_proxy {
        lines.push(observations.line(recalls));
    }
    lines
}

#[allow(clippy::too_many_arguments)]
fn build_stats_json(
    workspace: &Workspace,
    data: StatsData,
    activity: &Activity,
    recalls: &ArchiveRecalls,
    proxy: Option<serde_json::Value>,
    codex: Option<&serde_json::Value>,
    agy: Option<&serde_json::Value>,
    claude_code_sessions: Option<serde_json::Value>,
    outlines: &OutlinesSummary,
    deltas: &DeltasSummary,
    observations: &ObservationsSummary,
) -> serde_json::Value {
    let count = data.count;
    let (raw, preview, saved, net) = (
        data.totals.raw_bytes,
        data.totals.preview_bytes,
        data.totals.initial(),
        data.totals.net_saved_bytes,
    );
    // The keys from before retrievals were measured keep their meaning:
    // `saved_*` and `estimated_tokens_saved` are savings at first preview.
    let mut report = serde_json::json!({
        "runs": count,
        "skipped_runs": data.skipped_runs,
        "raw_bytes": raw,
        "preview_bytes": preview,
        "saved_bytes": saved,
        "saved_percent": rounded(percent(saved, raw)),
        "estimated_tokens_saved": data.estimate.saved_tokens(),
        "replayed_bytes": data.replayed.measured,
        "estimated_replay_bytes": data.replayed.estimated,
        "estimated_replays": data.replayed.estimated_replays,
        "unmeasured_retrievals": data.replayed.unmeasured,
        "net_saved_bytes": net,
        "net_saved_percent": rounded(signed_percent(net, raw)),
        "estimated_tokens_net_saved": data.estimate.net_tokens(),
        "token_estimate": tokens_core::method(),
        "estimate_by_content": data.estimate.json(),
        "days": data.timeline.into_values().collect::<Vec<_>>(),
        "commands": data.commands,
        "views": data.views,
        "repeated_source_reads": activity.repeat_reads,
        "changed_since_read": deltas.json(),
        "source_outlines": outlines.json(),
        "graph": activity.graph.json(),
        "observations": observations.json(recalls),
        "redacted_secrets": data.secrets,
        "unredacted_replays": data.unredacted,
        "hook_pass_through": activity.bypasses,
        "proxy": proxy,
        "archive_recalls": recalls.json(),
        "preview_budgets": justless_state::adaptive::stats_json(workspace),
        "codex": codex,
        "agy": agy,
    });
    if let Some(sessions_json) = claude_code_sessions {
        report["claude_code_sessions"] = sessions_json;
    }
    report
}

pub fn stats(workspace: &Workspace, days: u64, as_json: bool, sessions: bool) -> Result<()> {
    let since = now_ms().saturating_sub(days.saturating_mul(86_400_000));
    // The runs and source and code-graph activity of the repository's other
    // linked worktrees count here too, read without changing them.
    let linked = workspace.linked_worktree_state_dirs();
    let states: Vec<&Path> = std::iter::once(workspace.state.as_path())
        .chain(linked.iter().map(PathBuf::as_path))
        .collect();
    let data = collect_stats(&states, since)?;
    let mut activity: Activity = get_or_warn(&workspace.state.join("activity.json"));
    for state in &linked {
        let other: Activity = get(&state.join("activity.json")).unwrap_or_default();
        activity.include_worktree(&other);
    }
    let including =
        (!linked.is_empty()).then(|| format!(" (including {} linked worktree(s))", linked.len()));
    let recalls = archive_recalls(&workspace.state, since);
    #[cfg(feature = "proxy")]
    let proxy = justless_proxy::proxy::report(workspace, since, recalls.proxy_bytes)?;
    #[cfg(feature = "proxy")]
    let proxy_json = proxy.as_ref().map(|p| p.json());
    #[cfg(not(feature = "proxy"))]
    let proxy_json = None;
    let has_proxy_report = proxy_json.is_some();
    let codex = crate::rollouts::stats(workspace, since);
    let agy = crate::agy_sessions::stats(workspace, since);
    let usage = sessions
        .then(|| crate::tokens::sessions(&workspace.root, since))
        .flatten();
    let outlines = OutlinesSummary::from_activity(&activity.outlines);
    let deltas = DeltasSummary::from_activity(&activity.deltas);
    let observations = observations_summary(workspace);
    if as_json {
        let mut report = build_stats_json(
            workspace,
            data,
            &activity,
            &recalls,
            proxy_json,
            codex.as_ref().map(|codex| &codex.json),
            agy.as_ref().map(|agy| &agy.json),
            sessions.then(|| crate::tokens::sessions_json(usage.as_ref(), days)),
            &outlines,
            &deltas,
            &observations,
        );
        if !linked.is_empty() {
            report["linked_worktrees"] = serde_json::json!(linked.len());
        }
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    let count = data.count;
    let (raw, saved, net) = (
        data.totals.raw_bytes,
        data.totals.initial(),
        data.totals.net_saved_bytes,
    );
    let including = including.unwrap_or_default();
    if count == 0 {
        let justless = workspace.justless();
        println!(
            "No captured runs yet{including}. Run a command with `{justless} run -- COMMAND`, install hooks with `{justless} init --hooks`, or check setup with `{justless} doctor`."
        );
        if data.skipped_runs > 0 {
            println!(
                "Skipped {} unreadable run record(s); run `{justless} doctor` to check local state.",
                data.skipped_runs
            );
        }
    } else {
        println!(
            "Kept {} of {} command output out of context at first preview ({:.1}%) across {count} run(s){including}",
            human_bytes(saved),
            human_bytes(raw),
            percent(saved, raw)
        );
        let net_saved = format!(
            "net saved: {} ({:.1}%)",
            signed_bytes(net),
            signed_percent(net, raw)
        );
        if data.replayed.bytes() == 0 && data.replayed.unmeasured == 0 {
            println!("No run output was retrieved again, so {net_saved}");
        } else {
            let estimate = if data.replayed.estimated_replays > 0 {
                format!(
                    " and about {} estimated for {} whole replay(s) recorded without their size",
                    human_bytes(data.replayed.estimated),
                    data.replayed.estimated_replays
                )
            } else {
                String::new()
            };
            println!(
                "Later replays and lookups printed {} of run output again{estimate}, so {net_saved}",
                human_bytes(data.replayed.measured)
            );
        }
        if data.replayed.unmeasured > 0 {
            println!(
                "{} earlier range, search or context request(s) were recorded without their size and are not subtracted",
                data.replayed.unmeasured
            );
        }
        println!(
            "≈{} tokens saved at first preview, ≈{} net (estimated at {})",
            data.estimate.saved_tokens(),
            data.estimate.net_tokens(),
            data.estimate.basis()
        );
        if data.secrets > 0 {
            println!("Redacted {} secret(s) in captured output", data.secrets);
        }
        if data.skipped_runs > 0 {
            println!(
                "Skipped {} unreadable run record(s); run `{} doctor` to check local state.",
                data.skipped_runs,
                workspace.justless()
            );
        }
        if !data.timeline.is_empty() {
            println!("\nLast {days} day(s), UTC, with retrievals on the day their run completed");
            let peak = data
                .timeline
                .values()
                .map(|d| d.totals.net_saved_bytes)
                .max()
                .unwrap_or(0)
                .max(1) as u64;
            for d in data.timeline.values() {
                let t = &d.totals;
                let bar = t.net_saved_bytes.max(0) as u64;
                let width = bar.saturating_mul(20).div_ceil(peak).min(20) as usize;
                let row = format!(
                    "  {}  {:>4} run(s)  {:>9} → {:<9} {:>5.1}%  net {:>6.1}%  {}",
                    d.date,
                    d.runs,
                    human_bytes(t.raw_bytes),
                    human_bytes(t.preview_bytes),
                    percent(t.initial(), t.raw_bytes),
                    signed_percent(t.net_saved_bytes, t.raw_bytes),
                    "█".repeat(width)
                );
                println!("{}", row.trim_end());
            }
        }
        println!("\nBy command, most net savings first");
        let wide = data
            .commands
            .iter()
            .map(|f| short(&f.family, 28).chars().count())
            .max()
            .unwrap_or(0);
        for f in &data.commands {
            let t = &f.totals;
            let mut notes = Vec::new();
            if f.reopened_runs > 0 {
                notes.push(format!("{}/{} reopened in full", f.reopened_runs, f.runs));
            } else {
                notes.push("0 reopened".to_owned());
            }
            if f.targeted_lookups > 0 {
                notes.push(format!("{} targeted lookup(s)", f.targeted_lookups));
            }
            if f.excerpts > 0 {
                notes.push(format!("{} log excerpt(s)", f.excerpts));
            }
            let later = t.replayed_bytes + t.estimated_replay_bytes;
            if later > 0 {
                notes.push(format!(
                    "{}{} retrieved later",
                    if t.estimated_replay_bytes > 0 {
                        "about "
                    } else {
                        ""
                    },
                    human_bytes(later)
                ));
            }
            if f.unchanged_runs > 0 {
                notes.push(format!("{} unchanged", f.unchanged_runs));
            }
            if f.grown_runs > 0 {
                notes.push(format!("{} grew", f.grown_runs));
            }
            let family = short(&f.family, 28);
            println!(
                "  {family:<wide$}  {:>4} run(s)  {:>9} → {:<9} {:>5.1}%  net {:>6.1}%  · {}",
                f.runs,
                human_bytes(t.raw_bytes),
                human_bytes(t.preview_bytes),
                percent(t.initial(), t.raw_bytes),
                signed_percent(t.net_saved_bytes, t.raw_bytes),
                notes.join(" · ")
            );
        }
        if !data.views.is_empty() {
            println!("\nBy view, most net savings first");
            let view_wide = data.views.iter().map(|v| v.label.len()).max().unwrap_or(0);
            for v in &data.views {
                let t = &v.totals;
                let reopen = if v.reopened_runs > 0 {
                    format!("{}/{} reopened in full", v.reopened_runs, v.runs)
                } else {
                    "0 reopened".to_owned()
                };
                let tokens = if v.estimated_tokens_net_saved != 0 {
                    format!(" · ≈{} net tokens est.", v.estimated_tokens_net_saved)
                } else {
                    String::new()
                };
                println!(
                    "  {:<view_wide$}  {:>4} run(s)  {:>9} → {:<9} {:>5.1}%  net {:>6.1}%  · {reopen}{tokens}",
                    v.label,
                    v.runs,
                    human_bytes(t.raw_bytes),
                    human_bytes(t.preview_bytes),
                    percent(t.initial(), t.raw_bytes),
                    signed_percent(t.net_saved_bytes, t.raw_bytes),
                );
            }
        }
        justless_state::adaptive::print_stats(workspace);
    }
    let reopened: u64 = data.commands.iter().map(|f| f.reopened_runs).sum();
    let targeted: u64 = data.commands.iter().map(|f| f.targeted_lookups).sum();
    let excerpts: u64 = data.commands.iter().map(|f| f.excerpts).sum();
    if count > 0 || activity.repeat_reads > 0 {
        println!(
            "\nRecovery: {reopened} run(s) reopened in full · {targeted} targeted lookup(s){} · {} repeated source-range read(s){}",
            if excerpts > 0 {
                format!(" · {excerpts} log excerpt(s)")
            } else {
                String::new()
            },
            activity.repeat_reads,
            if data.unredacted > 0 {
                format!(" · {} unredacted replay(s)", data.unredacted)
            } else {
                String::new()
            }
        );
    }
    for line in activity_summary_lines(
        &deltas,
        &outlines,
        &activity.graph,
        &observations,
        &recalls,
        has_proxy_report,
    ) {
        println!("{line}");
    }
    if !activity.bypasses.is_empty() {
        let passed: Vec<_> = activity
            .bypasses
            .iter()
            .map(|(family, n)| format!("{family} ×{n}"))
            .collect();
        println!(
            "Hooks passed through: {}. Run `{} discover` to see what agents ran without Justless.",
            passed.join(", "),
            workspace.justless()
        );
    }
    if let Some(codex) = &codex {
        println!("{}", codex.line);
    }
    if let Some(agy) = &agy {
        println!("{}", agy.line);
    }
    #[cfg(feature = "proxy")]
    if let Some(proxy) = &proxy {
        proxy.print(days, &workspace.justless());
    }
    if recalls.count > 0 {
        println!(
            "\nArchived tool results printed by `justless recall`, last {days} day(s): {}, {} back in context.",
            recalls.count,
            human_bytes(recalls.bytes)
        );
    }
    if sessions {
        crate::tokens::print_sessions(usage.as_ref(), days);
    }
    Ok(())
}

#[cfg(feature = "proxy")]
fn proxy_has_requests(project: &Workspace, since: u64) -> bool {
    justless_proxy::proxy::report(project, since, 0)
        .ok()
        .flatten()
        .is_some_and(|r| r.json()["requests"].as_u64().unwrap_or(0) > 0)
}

#[cfg(not(feature = "proxy"))]
fn proxy_has_requests(_project: &Workspace, _since: u64) -> bool {
    false
}

#[cfg(feature = "proxy")]
fn accumulate_proxy_report(
    proxy_all: &mut ProxyAllSummary,
    project: &Workspace,
    since: u64,
    proxy_bytes: u64,
) {
    if let Ok(Some(report)) = justless_proxy::proxy::report(project, since, proxy_bytes) {
        proxy_all.add_report(&report.json());
    }
}

#[cfg(not(feature = "proxy"))]
fn accumulate_proxy_report(
    _proxy_all: &mut ProxyAllSummary,
    _project: &Workspace,
    _since: u64,
    _proxy_bytes: u64,
) {
}

fn has_project_state(root: &Path) -> bool {
    let state = root.join(".justless");
    state.is_dir()
        && (state.join("runs").is_dir()
            || state.join("activity.json").is_file()
            || state.join("observations").is_dir()
            || state.join("proxy").is_dir()
            || state.join("archive-recalls.jsonl").is_file())
}

/// Aggregated proxy request-boundary clearing and live-zone compaction totals
/// across registered projects for `stats --all`.
#[derive(Default)]
struct ProxyAllSummary {
    projects: u64,
    requests: u64,
    cleared_requests: u64,
    newly_cleared_results: u64,
    newly_cleared_bytes: u64,
    newly_cleared_est_tokens: u64,
    recalled_bytes: u64,
    net_cleared_bytes: i64,
    tokens_not_sent: u64,
    archived_results: u64,
    archived_bytes: u64,
    live_compacted_results: u64,
    live_compacted_bytes_before: u64,
    live_compacted_bytes_after: u64,
    live_compacted_saved_bytes: u64,
    live_compacted_est_tokens: u64,
    prefix_drifts: u64,
}

impl ProxyAllSummary {
    #[cfg(any(feature = "proxy", test))]
    fn add_report(&mut self, report: &serde_json::Value) {
        let requests = report["requests"].as_u64().unwrap_or(0);
        if requests == 0 {
            return;
        }
        self.projects += 1;
        self.requests += requests;
        self.cleared_requests += report["cleared_requests"].as_u64().unwrap_or(0);
        self.newly_cleared_results += report["newly_cleared"]["results"].as_u64().unwrap_or(0);
        self.newly_cleared_bytes += report["newly_cleared"]["bytes"].as_u64().unwrap_or(0);
        self.newly_cleared_est_tokens +=
            report["newly_cleared"]["est_tokens"].as_u64().unwrap_or(0);
        self.recalled_bytes += report["recalled_bytes"].as_u64().unwrap_or(0);
        self.net_cleared_bytes =
            justless_state::history::net_bytes(self.newly_cleared_bytes, 0, self.recalled_bytes);
        self.tokens_not_sent += report["tokens_not_sent"].as_u64().unwrap_or(0);
        self.archived_results += report["archived_results"].as_u64().unwrap_or(0);
        self.archived_bytes += report["archived_bytes"].as_u64().unwrap_or(0);
        let live = &report["live_compacted"];
        self.live_compacted_results += live["results"].as_u64().unwrap_or(0);
        self.live_compacted_bytes_before += live["bytes_before"].as_u64().unwrap_or(0);
        self.live_compacted_bytes_after += live["bytes_after"].as_u64().unwrap_or(0);
        self.live_compacted_saved_bytes += live["saved_bytes"].as_u64().unwrap_or(0);
        self.live_compacted_est_tokens += live["est_tokens"].as_u64().unwrap_or(0);
        self.prefix_drifts += report["prefix_drifts"].as_u64().unwrap_or(0);
    }

    fn json(&self) -> serde_json::Value {
        json!({
            "projects": self.projects,
            "requests": self.requests,
            "cleared_requests": self.cleared_requests,
            "newly_cleared": {
                "results": self.newly_cleared_results,
                "bytes": self.newly_cleared_bytes,
                "est_tokens": self.newly_cleared_est_tokens,
            },
            "recalled_bytes": self.recalled_bytes,
            "net_cleared_bytes": self.net_cleared_bytes,
            "tokens_not_sent": self.tokens_not_sent,
            "archived_results": self.archived_results,
            "archived_bytes": self.archived_bytes,
            "live_compacted": {
                "results": self.live_compacted_results,
                "bytes_before": self.live_compacted_bytes_before,
                "bytes_after": self.live_compacted_bytes_after,
                "saved_bytes": self.live_compacted_saved_bytes,
                "est_tokens": self.live_compacted_est_tokens,
            },
            "prefix_drifts": self.prefix_drifts,
            "token_estimate": "UTF-8 bytes / 4",
            "token_source": "API usage",
        })
    }

    fn line(&self, days: u64) -> String {
        let has_clearing = self.cleared_requests > 0
            || self.newly_cleared_results > 0
            || self.newly_cleared_bytes > 0
            || self.recalled_bytes > 0
            || self.tokens_not_sent > 0;
        let mut parts = Vec::new();
        if has_clearing || self.live_compacted_results == 0 {
            parts.push(format!(
                "{} cleared ({} net after {} recalled; ≈{} tokens estimated, {} API tokens not sent)",
                human_bytes(self.newly_cleared_bytes),
                signed_bytes(self.net_cleared_bytes),
                human_bytes(self.recalled_bytes),
                self.newly_cleared_est_tokens,
                self.tokens_not_sent,
            ));
        }
        if self.live_compacted_results > 0 {
            parts.push(format!(
                "{} live-compacted ({} → {}, {} saved; ≈{} tokens estimated)",
                self.live_compacted_results,
                human_bytes(self.live_compacted_bytes_before),
                human_bytes(self.live_compacted_bytes_after),
                human_bytes(self.live_compacted_saved_bytes),
                self.live_compacted_est_tokens,
            ));
        }
        if self.prefix_drifts > 0 {
            parts.push(format!("{} prefix drift(s)", self.prefix_drifts));
        }
        format!(
            "Request boundary (justless proxy), last {days} day(s): {} request(s) across {} project(s) · {}",
            self.requests,
            self.projects,
            parts.join(" · "),
        )
    }
}

/// `stats --all`: one total across the registered projects, by repository, of
/// the runs that finished in the last `days` days.
pub fn stats_all(matches: &ArgMatches, workspace: &Workspace, days: u64) -> Result<()> {
    let since = now_ms().saturating_sub(days.saturating_mul(86_400_000));
    let include_temp = matches.is_present("include-temp");
    let temporary = temporary_folders();
    let mut groups: Vec<(PathBuf, Vec<PathBuf>, Summary)> = Vec::new();
    let mut skipped = 0;
    let mut entries = registry::projects();
    // The current project counts even before the registry lists it.
    if has_project_state(&workspace.root)
        && !entries.iter().any(|entry| entry.root == workspace.root)
    {
        entries.push(Entry {
            root: workspace.root.clone(),
            repository: repository(&workspace.root),
            used_ms: now_ms(),
        });
    }
    let mut all_activity = Activity::default();
    let mut observations = ObservationsSummary::default();
    let mut recalls = ArchiveRecalls::default();
    let mut proxy_all = ProxyAllSummary::default();
    let mut agy_roots = Vec::new();
    for entry in entries {
        let state = entry.root.join(".justless");
        if !state.is_dir() {
            continue;
        }
        let has_runs = state.join("runs").is_dir();
        let has_activity = state.join("activity.json").is_file();
        let has_observations = state.join("observations").is_dir();
        let has_proxy = state.join("proxy").is_dir();
        let has_recalls = state.join("archive-recalls.jsonl").is_file();
        if !has_runs && !has_activity && !has_observations && !has_proxy && !has_recalls {
            continue;
        }
        if !include_temp
            && temporary
                .iter()
                .any(|folder| entry.root.starts_with(folder))
        {
            if has_runs
                || Workspace::discover(Some(&entry.root))
                    .ok()
                    .is_some_and(|project| {
                        let activity: Activity =
                            get(&project.state.join("activity.json")).unwrap_or_default();
                        OutlinesSummary::from_activity(&activity.outlines).views > 0
                            || DeltasSummary::from_activity(&activity.deltas).views > 0
                            || activity.graph.calls > 0
                            || observations_summary(&project).archived_results > 0
                            || proxy_has_requests(&project, since)
                    })
            {
                skipped += 1;
            }
            continue;
        }
        agy_roots.push(entry.root.clone());
        let Ok(project) = Workspace::discover(Some(&entry.root)) else {
            continue;
        };
        if has_activity {
            let project_activity: Activity =
                get(&project.state.join("activity.json")).unwrap_or_default();
            all_activity.include_worktree(&project_activity);
        }
        if has_observations {
            observations.add(&observations_summary(&project));
        }
        let project_recalls = if has_recalls {
            archive_recalls(&project.state, since)
        } else {
            ArchiveRecalls::default()
        };
        recalls.add(&project_recalls);
        if has_proxy {
            accumulate_proxy_report(&mut proxy_all, &project, since, project_recalls.proxy_bytes);
        }
        if !has_runs {
            continue;
        }
        let summary = summary(&project, since);
        if summary.runs == 0 {
            continue;
        }
        let key = entry
            .repository
            .clone()
            .unwrap_or_else(|| entry.root.clone());
        match groups.iter_mut().find(|(group, _, _)| *group == key) {
            Some((_, roots, total)) => {
                roots.push(entry.root);
                total.add(&summary);
            }
            None => groups.push((key, vec![entry.root], summary)),
        }
    }
    let mut total = Summary::default();
    for (_, _, summary) in &groups {
        total.add(summary);
    }
    groups.sort_by(|a, b| {
        b.2.net_saved_bytes
            .cmp(&a.2.net_saved_bytes)
            .then_with(|| a.0.cmp(&b.0))
    });
    let label = |key: &Path, roots: &[PathBuf]| -> PathBuf {
        if key.file_name().is_some_and(|name| name == ".git")
            && let Some(parent) = key.parent()
        {
            return parent.to_path_buf();
        }
        roots
            .iter()
            .min()
            .cloned()
            .unwrap_or_else(|| key.to_path_buf())
    };
    let outlines = OutlinesSummary::from_activity(&all_activity.outlines);
    let deltas = DeltasSummary::from_activity(&all_activity.deltas);
    let graph = &all_activity.graph;
    let agy = crate::agy_sessions::stats_all(&agy_roots, since);
    if matches.is_present("json") {
        let repositories: Vec<_> = groups
            .iter()
            .map(|(key, roots, summary)| {
                json!({
                    "repository": label(key, roots),
                    "roots": roots,
                    "runs": summary.runs,
                    "raw_bytes": summary.raw_bytes,
                    "preview_bytes": summary.preview_bytes,
                    "saved_bytes": summary.saved_bytes(),
                    "replayed_bytes": summary.replayed_bytes,
                    "net_saved_bytes": summary.net_saved_bytes,
                })
            })
            .collect();
        let mut report = json!({
            "days": days,
            "projects": groups.iter().map(|(_, roots, _)| roots.len()).sum::<usize>(),
            "runs": total.runs,
            "raw_bytes": total.raw_bytes,
            "preview_bytes": total.preview_bytes,
            "saved_bytes": total.saved_bytes(),
            "replayed_bytes": total.replayed_bytes,
            "net_saved_bytes": total.net_saved_bytes,
            "estimated_tokens_saved": total.estimate.saved_tokens(),
            "estimated_tokens_net_saved": total.estimate.net_tokens(),
            "token_estimate": tokens_core::method(),
            "estimate_by_content": total.estimate.json(),
            "changed_since_read": deltas.json(),
            "source_outlines": outlines.json(),
            "graph": graph.json(),
            "observations": observations.json(&recalls),
            "archive_recalls": recalls.json(),
            "repositories": repositories,
            "temporary_projects_left_out": skipped,
        });
        if proxy_all.requests > 0 {
            report["proxy"] = proxy_all.json();
        }
        if let Some(agy) = &agy {
            report["agy"] = agy.json.clone();
        }
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    if groups.is_empty() {
        println!("No captured runs in any registered project in the last {days} day(s).");
    } else {
        let projects: usize = groups.iter().map(|(_, roots, _)| roots.len()).sum();
        println!(
            "In the last {days} day(s), kept {} of {} command output out of context at first preview ({:.1}%) across {} run(s) in {projects} project(s), net saved {} (≈{} tokens at first preview, ≈{} net, estimated at {})",
            human_bytes(total.saved_bytes()),
            human_bytes(total.raw_bytes),
            percent(total.saved_bytes(), total.raw_bytes),
            total.runs,
            signed_bytes(total.net_saved_bytes),
            total.estimate.saved_tokens(),
            total.estimate.net_tokens(),
            total.estimate.basis(),
        );
        println!("\nBy repository, most net savings first");
        for (key, roots, summary) in &groups {
            let worktrees = if roots.len() > 1 {
                format!(" ({} checkouts)", roots.len())
            } else {
                String::new()
            };
            println!(
                "  {}{worktrees}  {} run(s)  {} → {}  net {}",
                label(key, roots).display(),
                summary.runs,
                human_bytes(summary.raw_bytes),
                human_bytes(summary.preview_bytes),
                signed_bytes(summary.net_saved_bytes),
            );
        }
    }
    let mut separated = false;
    let mut separate = |has_runs: bool| {
        if has_runs && !separated {
            println!();
            separated = true;
        }
    };
    if deltas.views > 0 {
        separate(!groups.is_empty());
        println!("{}", deltas.line());
    }
    if outlines.views > 0 {
        separate(!groups.is_empty());
        println!("{}", outlines.line());
    }
    if graph.calls > 0 {
        separate(!groups.is_empty());
        println!("{}", graph.line());
    }
    if proxy_all.requests > 0 {
        separate(!groups.is_empty());
        println!("{}", proxy_all.line(days));
    } else if observations.archived_results > 0 {
        separate(!groups.is_empty());
        println!("{}", observations.line(&recalls));
    } else if recalls.count > 0 {
        separate(!groups.is_empty());
        println!(
            "Archived tool results printed by `justless recall`, last {days} day(s): {}, {} back in context.",
            recalls.count,
            human_bytes(recalls.bytes)
        );
    }
    if let Some(agy) = &agy {
        println!("{}", agy.line);
    }
    if skipped > 0 {
        println!(
            "Left out {skipped} project(s) in temporary folders. Add --include-temp to count them."
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use justless_state::history::{
        Retrieval, graph_usage, recall, record_graph_use, referenced_file_bytes,
    };
    use tempfile::TempDir;

    fn temp_workspace() -> (TempDir, Workspace) {
        let dir = TempDir::new().unwrap();
        let ws = Workspace::discover(Some(dir.path())).unwrap();
        (dir, ws)
    }

    #[test]
    fn stats_attributes_views_ranks_families_and_skips_corrupt_records() {
        let (_dir, ws) = temp_workspace();
        let runs_dir = ws.state.join("runs");
        fs::create_dir_all(&runs_dir).unwrap();

        // Corrupt, partial, mismatched-ID, and invalid-ID records must never panic
        // and must be counted in `skipped_runs`.
        for (id, body) in [
            ("run-empty", ""),
            (
                "run-partial",
                r#"{"id":"run-partial","status":0,"completed_ms":99999999999999}"#,
            ),
            (
                "run-mismatch",
                r#"{"id":"run-other","status":0,"raw_bytes":100,"preview_bytes":50,"diagnostics":[],"source_digests":{}}"#,
            ),
            (
                "not-a-valid-run",
                r#"{"id":"not-a-valid-run","status":0,"raw_bytes":100,"preview_bytes":50,"diagnostics":[],"source_digests":{}}"#,
            ),
        ] {
            let d = runs_dir.join(id);
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("record.json"), body).unwrap();
        }

        let now = now_ms();
        let since = now.saturating_sub(7 * 86_400_000);
        let write_run = |id: &str,
                         family: &str,
                         raw: u64,
                         preview: usize,
                         unchanged: bool,
                         replaced: Option<&str>,
                         summary_kind: &str| {
            let d = runs_dir.join(id);
            fs::create_dir_all(&d).unwrap();
            let mut rec = serde_json::json!({
                "id": id,
                "status": 0,
                "raw_bytes": raw,
                "preview_bytes": preview,
                "footer_bytes": 0,
                "completed_ms": now - 1_000,
                "family": family,
                "unchanged": unchanged,
                "summary": { "kind": summary_kind },
                "diagnostics": [],
                "source_digests": {},
            });
            if let Some(r) = replaced {
                rec["replaced"] = serde_json::json!(r);
            }
            fs::write(d.join("record.json"), rec.to_string()).unwrap();
            fs::write(d.join("stdout"), "INFO: synthetic log line\n".repeat(10)).unwrap();
            fs::write(d.join("stderr"), "").unwrap();
            d
        };

        // Structured lint view (biggest net saver: 19,000 net bytes, 0 reopened).
        write_run("run-lint1", "mypy", 20_000, 1_000, false, Some("both"), "");
        // Test summary: 2 runs, 1 reopened in full for 8,000 bytes (net: 20,000 - 2,000 - 8,000 = 10,000).
        let t1 = write_run(
            "run-test1",
            "cargo test",
            10_000,
            1_000,
            false,
            Some("both"),
            "tests",
        );
        recall(&t1, Retrieval::Full, Some(8_000));
        write_run(
            "run-test2",
            "cargo test",
            10_000,
            1_000,
            false,
            Some("both"),
            "tests",
        );
        // Diff summary + unchanged rerun.
        write_run(
            "run-diff1",
            "git diff",
            6_000,
            1_000,
            false,
            Some("stdout"),
            "diff",
        );
        write_run(
            "run-diff2",
            "git diff",
            6_000,
            200,
            true,
            Some("stdout"),
            "diff",
        );
        // Clipped preview (no structured replacement) + verbatim small run.
        write_run("run-cat1", "cat", 5_000, 2_000, false, None, "");
        write_run("run-sh1", "sh", 100, 100, false, None, "");

        let data = collect_stats(&[&ws.state], since).unwrap();
        assert_eq!(data.count, 7);
        assert_eq!(data.skipped_runs, 4);
        assert_eq!(data.totals.raw_bytes, 57_100);
        assert_eq!(data.totals.preview_bytes, 6_300);
        assert_eq!(data.totals.replayed_bytes, 8_000);
        assert_eq!(data.totals.net_saved_bytes, 42_800);

        // Families are sorted strictly by net_saved_bytes descending.
        let families: Vec<&str> = data.commands.iter().map(|f| f.family.as_str()).collect();
        assert_eq!(
            families,
            vec!["mypy", "git diff", "cargo test", "cat", "sh"]
        );
        assert_eq!(data.commands[0].reopened_runs, 0);
        assert_eq!(data.commands[0].reopen_percent, 0.0);
        assert_eq!(data.commands[2].reopened_runs, 1);
        assert_eq!(data.commands[2].reopen_percent, 50.0);
        assert!(data.commands[0].estimated_tokens_net_saved > 0);

        // Views attribute every run cleanly and sum exactly to overall totals.
        let view_kinds: Vec<&str> = data.views.iter().map(|v| v.kind).collect();
        assert_eq!(
            view_kinds,
            vec![
                "structured",
                "tests",
                "unchanged",
                "diff",
                "preview",
                "verbatim"
            ]
        );
        assert_eq!(data.views.iter().map(|v| v.runs).sum::<u64>(), data.count);
        assert_eq!(
            data.views
                .iter()
                .map(|v| v.totals.net_saved_bytes)
                .sum::<i64>(),
            data.totals.net_saved_bytes
        );
        let test_view = data.views.iter().find(|v| v.kind == "tests").unwrap();
        assert_eq!(test_view.runs, 2);
        assert_eq!(test_view.reopened_runs, 1);
        assert_eq!(test_view.reopen_percent, 50.0);
        assert_eq!(
            test_view.estimated_tokens_net_saved,
            tokens_core::Content::Logs.tokens_signed(10_000)
        );
        assert_eq!(data.timeline.len(), 1);
    }

    #[test]
    fn graph_usage_records_and_renders_in_stats_and_json() {
        let (_dir, ws) = temp_workspace();
        let alpha = "fn alpha() -> u32 { 1 }\n".repeat(40);
        let beta = "fn beta() -> u32 { 2 }\n".repeat(60);
        fs::write(ws.root.join("alpha.rs"), &alpha).unwrap();
        fs::write(ws.root.join("beta.rs"), &beta).unwrap();

        // Without `.justless/`, recording must stay silent and never create state.
        record_graph_use(&ws, "query", 200, 4_000);
        assert!(!ws.state.exists());
        assert_eq!(graph_usage(&ws), GraphUsage::default());

        let render_json = |ws: &Workspace| -> serde_json::Value {
            let since = now_ms().saturating_sub(14 * 86_400_000);
            let data = collect_stats(&[&ws.state], since).unwrap();
            let activity: Activity = get(&ws.state.join("activity.json")).unwrap_or_default();
            let recalls = archive_recalls(&ws.state, since);
            let outlines = OutlinesSummary::from_activity(&activity.outlines);
            let deltas = DeltasSummary::from_activity(&activity.deltas);
            let observations = observations_summary(ws);
            build_stats_json(
                ws,
                data,
                &activity,
                &recalls,
                None,
                None,
                None,
                None,
                &outlines,
                &deltas,
                &observations,
            )
        };

        // 0-call workspaces omit the `Code graph:` line in text stats and report zeros in JSON.
        let zero_lines = activity_summary_lines(
            &DeltasSummary::default(),
            &OutlinesSummary::default(),
            &graph_usage(&ws),
            &ObservationsSummary::default(),
            &ArchiveRecalls::default(),
            false,
        );
        assert!(
            zero_lines.iter().all(|l| !l.contains("Code graph:")),
            "0-call workspace must omit Code graph line: {zero_lines:?}"
        );
        let zero_json = render_json(&ws);
        assert_eq!(zero_json["graph"]["calls"], 0);
        assert_eq!(zero_json["graph"]["shown_bytes"], 0);
        assert_eq!(zero_json["graph"]["referenced_file_bytes"], 0);
        assert_eq!(zero_json["graph"]["net_saved_bytes"], 0);
        assert_eq!(zero_json["graph"]["estimated_tokens_net_saved"], 0);
        assert_eq!(zero_json["graph"]["by_command"], serde_json::json!({}));

        // Metadata sizing deduplicates paths and skips traversal/missing paths safely.
        assert_eq!(
            referenced_file_bytes(
                &ws,
                [
                    "alpha.rs",
                    "alpha.rs",
                    "beta.rs",
                    "../outside.rs",
                    "missing.rs"
                ]
            ),
            (alpha.len() + beta.len()) as u64
        );

        // Once `.justless/` exists, record invocations and verify stats JSON + text.
        ws.prepare_state().unwrap();
        record_graph_use(&ws, "map", 1_024, 10_240);
        record_graph_use(&ws, "query", 512, 5_120);
        record_graph_use(&ws, "query", 512, 5_120);
        record_graph_use(&ws, "pack", 2_048, 20_480);
        record_graph_use(&ws, "review", 1_024, 10_240);

        let usage = graph_usage(&ws);
        assert_eq!(usage.calls, 5);
        assert_eq!(usage.shown_bytes, 5_120);
        assert_eq!(usage.referenced_file_bytes, 51_200);
        assert_eq!(usage.net_saved_bytes(), 46_080);
        assert_eq!(usage.by_command.get("map"), Some(&1));
        assert_eq!(usage.by_command.get("query"), Some(&2));
        assert_eq!(usage.by_command.get("pack"), Some(&1));
        assert_eq!(usage.by_command.get("review"), Some(&1));

        let expected_tokens = tokens_core::Content::Code.tokens_signed(46_080);
        let json = render_json(&ws);
        assert_eq!(json["runs"], 0);
        assert_eq!(json["graph"]["calls"], 5);
        assert_eq!(json["graph"]["shown_bytes"], 5_120);
        assert_eq!(json["graph"]["referenced_file_bytes"], 51_200);
        assert_eq!(json["graph"]["net_saved_bytes"], 46_080);
        assert_eq!(json["graph"]["estimated_tokens_net_saved"], expected_tokens);
        assert_eq!(
            json["graph"]["by_command"],
            serde_json::json!({"map": 1, "pack": 1, "query": 2, "review": 1})
        );

        let lines = activity_summary_lines(
            &DeltasSummary::default(),
            &OutlinesSummary::default(),
            &usage,
            &ObservationsSummary::default(),
            &ArchiveRecalls::default(),
            false,
        );
        assert_eq!(lines.len(), 1, "{lines:?}");
        let line = &lines[0];
        let expected_ratio = format!("{:.2}", tokens_core::Content::Code.bytes_per_token());
        assert!(
            line.contains("Code graph: 5 call(s) (map ×1, pack ×1, query ×2, review ×1)"),
            "{line}"
        );
        assert!(
            line.contains(
                "printed 5.0 KB instead of 50.0 KB across referenced files, net 45.0 KB kept out"
            ),
            "{line}"
        );
        assert!(
            line.contains(&format!(
                "(≈{expected_tokens} tokens, estimated at {expected_ratio} bytes per token for code)"
            )),
            "{line}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn proxy_all_summary_aggregates_projects_and_computes_net_cleared() {
        let mut summary = ProxyAllSummary::default();
        summary.add_report(&json!({
            "requests": 4,
            "cleared_requests": 2,
            "newly_cleared": {"results": 6, "bytes": 12_000, "est_tokens": 3_000},
            "recalled_bytes": 2_000,
            "net_cleared_bytes": 10_000,
            "tokens_not_sent": 2_800,
            "archived_results": 8,
            "archived_bytes": 20_000,
        }));
        summary.add_report(&json!({
            "requests": 0,
            "cleared_requests": 0,
            "newly_cleared": {"results": 0, "bytes": 0, "est_tokens": 0},
        }));
        summary.add_report(&json!({
            "requests": 3,
            "cleared_requests": 1,
            "newly_cleared": {"results": 4, "bytes": 8_000, "est_tokens": 2_000},
            "recalled_bytes": 1_000,
            "net_cleared_bytes": 7_000,
            "tokens_not_sent": 1_900,
            "archived_results": 5,
            "archived_bytes": 10_000,
        }));

        assert_eq!(summary.projects, 2);
        assert_eq!(summary.requests, 7);
        assert_eq!(summary.cleared_requests, 3);
        assert_eq!(summary.newly_cleared_results, 10);
        assert_eq!(summary.newly_cleared_bytes, 20_000);
        assert_eq!(summary.recalled_bytes, 3_000);
        assert_eq!(summary.net_cleared_bytes, 17_000);
        assert_eq!(summary.tokens_not_sent, 4_700);
        assert_eq!(summary.archived_results, 13);
        assert_eq!(summary.archived_bytes, 30_000);

        let report = summary.json();
        assert_eq!(report["projects"], 2);
        assert_eq!(report["net_cleared_bytes"], 17_000);
        assert_eq!(report["newly_cleared"]["bytes"], 20_000);

        let line = summary.line(7);
        assert!(line.contains("7 request(s) across 2 project(s)"), "{line}");
        assert!(line.contains("tokens estimated"), "{line}");
        assert!(line.contains("4700 API tokens not sent"), "{line}");
        assert!(!line.contains("÷ 4"), "{line}");
    }

    #[test]
    fn proxy_all_summary_aggregates_live_compacted_and_prefix_drifts() {
        // 1. Live-compaction-only workspaces (wrap codex / wrap gemini / --compact-live)
        //    must report actual live-compacted bytes instead of `0 B cleared`.
        let mut live_only = ProxyAllSummary::default();
        live_only.add_report(&json!({
            "requests": 5,
            "cleared_requests": 0,
            "newly_cleared": {"results": 0, "bytes": 0, "est_tokens": 0},
            "live_compacted": {
                "results": 3,
                "bytes_before": 48_000,
                "bytes_after": 6_000,
                "saved_bytes": 42_000,
                "est_tokens": 10_500,
            },
            "prefix_drifts": 2,
        }));
        live_only.add_report(&json!({
            "requests": 4,
            "cleared_requests": 0,
            "newly_cleared": {"results": 0, "bytes": 0, "est_tokens": 0},
            "live_compacted": {
                "results": 2,
                "bytes_before": 20_000,
                "bytes_after": 4_000,
                "saved_bytes": 16_000,
                "est_tokens": 4_000,
            },
            "prefix_drifts": 1,
        }));

        let json = live_only.json();
        assert_eq!(json["projects"], 2);
        assert_eq!(json["requests"], 9);
        assert_eq!(json["live_compacted"]["results"], 5);
        assert_eq!(json["live_compacted"]["bytes_before"], 68_000);
        assert_eq!(json["live_compacted"]["bytes_after"], 10_000);
        assert_eq!(json["live_compacted"]["saved_bytes"], 58_000);
        assert_eq!(json["live_compacted"]["est_tokens"], 14_500);
        assert_eq!(json["prefix_drifts"], 3);

        let line = live_only.line(7);
        assert!(!line.contains("0 B cleared"), "{line}");
        assert!(line.contains("9 request(s) across 2 project(s)"), "{line}");
        assert!(line.contains("5 live-compacted"), "{line}");
        assert!(line.contains("saved; ≈14500 tokens estimated"), "{line}");
        assert!(line.contains("3 prefix drift(s)"), "{line}");

        // 2. Mixed workspace combining Anthropic clearing and live compaction shows both.
        let mut mixed = ProxyAllSummary::default();
        mixed.add_report(&json!({
            "requests": 3,
            "cleared_requests": 1,
            "newly_cleared": {"results": 4, "bytes": 16_000, "est_tokens": 4_000},
            "recalled_bytes": 0,
            "tokens_not_sent": 3_800,
            "live_compacted": {
                "results": 2,
                "bytes_before": 24_000,
                "bytes_after": 4_000,
                "saved_bytes": 20_000,
                "est_tokens": 5_000,
            },
            "prefix_drifts": 1,
        }));
        let mixed_line = mixed.line(7);
        assert!(mixed_line.contains("cleared ("), "{mixed_line}");
        assert!(mixed_line.contains("2 live-compacted"), "{mixed_line}");
        assert!(mixed_line.contains("1 prefix drift(s)"), "{mixed_line}");
    }

    #[test]
    fn has_project_state_detects_deltas_observations_and_proxy_only_projects() {
        let dir = TempDir::new().unwrap();
        let empty = dir.path().join("empty");
        fs::create_dir_all(empty.join(".justless")).unwrap();
        assert!(!has_project_state(&empty));

        let obs = dir.path().join("obs");
        fs::create_dir_all(obs.join(".justless/observations")).unwrap();
        assert!(has_project_state(&obs));

        let proxy = dir.path().join("proxy");
        fs::create_dir_all(proxy.join(".justless/proxy")).unwrap();
        assert!(has_project_state(&proxy));

        let act = dir.path().join("act");
        fs::create_dir_all(act.join(".justless")).unwrap();
        fs::write(act.join(".justless/activity.json"), "{}").unwrap();
        assert!(has_project_state(&act));
    }

    #[test]
    fn display_command_refines_coarse_families_and_sanitizes_malformed_labels() {
        // Coarse families refine to allowlisted subcommand labels.
        for (family, label, expected) in [
            ("cargo", "cargo fmt", "cargo fmt"),
            ("cargo", "cargo clippy", "cargo clippy"),
            ("git", "git status", "git status"),
            ("git", "git log", "git log"),
            ("git", "git cherry-pick", "git cherry-pick"),
            ("go", "go build", "go build"),
            ("npm", "npm ci", "npm ci"),
            ("other", "make test", "make test"),
            ("other", "sh", "sh"),
            ("other", "gen.sh", "gen.sh"),
            ("other", "docker compose ps", "docker compose ps"),
            ("other", "podman compose logs", "podman compose logs"),
            ("other", "kubectl get events", "kubectl get events"),
            ("other", "python3 -m unittest", "python3 -m unittest"),
        ] {
            assert_eq!(
                display_command(family, label),
                expected,
                "family={family:?} label={label:?}"
            );
        }

        // Specific families, legacy/unknown, and empty labels stay untouched.
        for (family, label) in [
            ("playwright test", "playwright test"),
            ("cargo nextest", "cargo nextest"),
            ("terraform plan", "tofu plan"),
            ("pytest", "python3 -m pytest"),
            ("git diff", "gh pr"),
            ("legacy", "cargo fmt"),
            ("unknown", "git status"),
            ("other", ""),
            ("other", "other"),
            ("cargo", ""),
            ("cargo", "cargo"),
            ("git", "git-lfs"),
        ] {
            assert_eq!(
                display_command(family, label),
                family,
                "family={family:?} label={label:?}"
            );
        }

        // Malformed, piped, path-bearing, secret-shaped, or oversized labels fall back to family.
        let too_long = format!("cargo {}", "a".repeat(50));
        let gh_token = ["ghp", "_a1B2c3D4e5F6g7H8i9J0"].concat();
        let aws_key = ["AKIA", "1234567890ABCDEF"].concat();
        for (family, bad_label) in [
            ("cargo", "cargo\nfmt"),
            ("cargo", "cargo\tfmt"),
            ("cargo", "cargo  fmt"),
            ("cargo", " cargo fmt"),
            ("cargo", "cargo fmt "),
            ("cargo", "cargo fmt --check"),
            ("cargo", too_long.as_str()),
            ("git", "git status; …"),
            ("git diff", "git diff | head"),
            ("other", "/usr/bin/cargo fmt"),
            ("other", "dir\\exe"),
            ("other", "../evil"),
            ("other", "docker compose ps extra"),
            ("other", "curl prod api"),
            ("other", gh_token.as_str()),
            ("other", aws_key.as_str()),
        ] {
            assert_eq!(
                display_command(family, bad_label),
                family,
                "malformed label {bad_label:?} must fall back to {family:?}"
            );
        }
    }

    #[test]
    fn collect_stats_groups_by_refined_command_label_and_preserves_legacy_records() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let ws = Workspace::discover(Some(&root)).unwrap();
        let runs_dir = ws.state.join("runs");
        fs::create_dir_all(&runs_dir).unwrap();
        let now = now_ms();
        let since = now.saturating_sub(7 * 86_400_000);

        let write_run = |id: &str, family: &str, label: Option<&str>, raw: u64, preview: usize| {
            let d = runs_dir.join(id);
            fs::create_dir_all(&d).unwrap();
            let mut rec = serde_json::json!({
                "id": id,
                "status": 0,
                "raw_bytes": raw,
                "preview_bytes": preview,
                "footer_bytes": 0,
                "completed_ms": now - 1_000,
                "family": family,
                "diagnostics": [],
                "source_digests": {},
            });
            if let Some(label) = label {
                rec["label"] = serde_json::json!(label);
            }
            fs::write(d.join("record.json"), rec.to_string()).unwrap();
            fs::write(d.join("stdout"), "ok\n").unwrap();
            fs::write(d.join("stderr"), "").unwrap();
        };

        write_run("run-fmt1", "cargo", Some("cargo fmt"), 0, 0);
        write_run("run-fmt2", "cargo", Some("cargo fmt"), 0, 0);
        write_run("run-status1", "git", Some("git status"), 500, 500);
        write_run("run-status2", "git", Some("git status"), 500, 500);
        write_run("run-cp1", "git", Some("git cherry-pick"), 200, 200);
        write_run("run-make1", "other", Some("make test"), 4_000, 1_000);
        write_run(
            "run-pw1",
            "playwright test",
            Some("playwright test"),
            8_000,
            1_000,
        );
        // Missing label (older fixture) and malformed label stay under `"other"`.
        write_run("run-nolabel", "other", None, 300, 300);
        write_run("run-badlabel", "other", Some("/tmp/bad\nlabel"), 300, 300);
        // Empty family stays `"legacy"` even if label is populated.
        write_run("run-legacy", "", Some("cargo fmt"), 100, 100);

        let data = collect_stats(&[&ws.state], since).unwrap();
        assert_eq!(data.count, 10);
        let summary: Vec<(&str, u64, i64)> = data
            .commands
            .iter()
            .map(|c| (c.family.as_str(), c.runs, c.totals.net_saved_bytes))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("playwright test", 1, 7_000),
                ("make test", 1, 3_000),
                ("cargo fmt", 2, 0),
                ("git status", 2, 0),
                ("other", 2, 0),
                ("git cherry-pick", 1, 0),
                ("legacy", 1, 0),
            ]
        );
    }

    #[test]
    fn view_classification_accounts_for_all_modern_views_and_preserves_conservation() {
        let (_dir, ws) = temp_workspace();
        let runs_dir = ws.state.join("runs");
        fs::create_dir_all(&runs_dir).unwrap();
        let now = now_ms();
        let since = now.saturating_sub(7 * 86_400_000);

        let write_run = |id: &str,
                         family: &str,
                         label: &str,
                         argv: &[&str],
                         raw: u64,
                         preview: usize,
                         unchanged: bool,
                         replaced: Option<&str>,
                         summary_kind: &str| {
            let d = runs_dir.join(id);
            fs::create_dir_all(&d).unwrap();
            let mut rec = serde_json::json!({
                "id": id,
                "status": 0,
                "raw_bytes": raw,
                "preview_bytes": preview,
                "footer_bytes": 0,
                "completed_ms": now - 1_000,
                "family": family,
                "label": label,
                "argv": argv,
                "unchanged": unchanged,
                "summary": { "kind": summary_kind },
                "diagnostics": [],
                "source_digests": {},
            });
            if let Some(r) = replaced {
                rec["replaced"] = serde_json::json!(r);
            }
            fs::write(d.join("record.json"), rec.to_string()).unwrap();
            fs::write(d.join("stdout"), "INFO: sample output line\n".repeat(12)).unwrap();
            fs::write(d.join("stderr"), "").unwrap();
        };

        // Cover every single ViewKind variant without collapsing structured views together.
        write_run(
            "run-lint",
            "tflint",
            "tflint",
            &["tflint"],
            5_000,
            500,
            false,
            Some("both"),
            "lint",
        );
        write_run(
            "run-lintclean",
            "cargo",
            "cargo clippy",
            &["cargo", "clippy"],
            3_000,
            100,
            false,
            Some("both"),
            "",
        );
        write_run(
            "run-tests",
            "bazel test",
            "bazel test",
            &["bazel", "test", "//..."],
            8_000,
            900,
            false,
            Some("both"),
            "tests",
        );
        write_run(
            "run-diff",
            "git diff",
            "git diff",
            &["git", "diff"],
            6_000,
            800,
            false,
            Some("stdout"),
            "diff",
        );
        write_run(
            "run-lockdiff",
            "git diff",
            "git diff",
            &["git", "diff", "Cargo.lock"],
            4_000,
            400,
            false,
            Some("stdout"),
            "",
        );
        write_run(
            "run-plan",
            "terraform plan",
            "terraform plan",
            &["terraform", "plan"],
            7_000,
            700,
            false,
            Some("stdout"),
            "plan",
        );
        write_run(
            "run-search",
            "rg",
            "rg",
            &["rg", "needle", "src"],
            5_500,
            600,
            false,
            Some("stdout"),
            "search",
        );
        write_run(
            "run-listing",
            "find",
            "find",
            &["find", "src"],
            4_500,
            500,
            false,
            Some("stdout"),
            "listing",
        );
        write_run(
            "run-inventory",
            "kubectl get",
            "kubectl get pods",
            &["kubectl", "get", "pods"],
            4_200,
            500,
            false,
            Some("stdout"),
            "inventory",
        );
        write_run(
            "run-deptree1",
            "other",
            "poetry show --tree",
            &["poetry", "show", "--tree"],
            9_000,
            1_000,
            false,
            Some("stdout"),
            "",
        );
        // Label fallback when argv is withheld (empty).
        write_run(
            "run-deptree2",
            "other",
            "mix deps.tree",
            &[],
            5_000,
            700,
            false,
            Some("stdout"),
            "",
        );
        write_run(
            "run-logview",
            "docker logs",
            "docker logs",
            &["docker", "logs", "api"],
            12_000,
            1_200,
            false,
            Some("both"),
            "",
        );
        write_run(
            "run-buildkit",
            "docker build",
            "docker build",
            &["docker", "build", "."],
            15_000,
            1_500,
            false,
            Some("both"),
            "",
        );
        write_run(
            "run-cliview1",
            "other",
            "kubectl top pods",
            &["kubectl", "top", "pods"],
            3_500,
            400,
            false,
            Some("stdout"),
            "",
        );
        write_run(
            "run-cliview2",
            "git",
            "git worktree list",
            &["git", "worktree", "list"],
            2_500,
            300,
            false,
            Some("stdout"),
            "",
        );
        write_run(
            "run-structured",
            "other",
            "jq",
            &["jq", ".", "data.json"],
            6_500,
            1_000,
            false,
            Some("stdout"),
            "",
        );
        write_run(
            "run-exec",
            "exec python3",
            "exec python3",
            &["python3", "-c", "print(1)"],
            2_000,
            400,
            false,
            None,
            "",
        );
        write_run(
            "run-unchanged",
            "cargo test",
            "cargo test",
            &["cargo", "test"],
            3_000,
            120,
            true,
            Some("both"),
            "tests",
        );
        write_run(
            "run-preview",
            "other",
            "cat",
            &["cat", "README.md"],
            3_200,
            1_200,
            false,
            None,
            "",
        );
        write_run(
            "run-verbatim",
            "other",
            "echo",
            &["echo", "ok"],
            80,
            80,
            false,
            None,
            "",
        );

        let data = collect_stats(&[&ws.state], since).unwrap();
        assert_eq!(data.count, 20);
        assert_eq!(data.views.len(), ViewKind::COUNT);

        let by_kind: BTreeMap<&str, &ViewStats> = data.views.iter().map(|v| (v.kind, v)).collect();
        for kind in ViewKind::ALL {
            assert!(
                by_kind.contains_key(kind.key()),
                "missing view kind {:?} in {:?}",
                kind.key(),
                by_kind.keys().collect::<Vec<_>>()
            );
        }
        assert_eq!(by_kind["lint"].runs, 2);
        assert_eq!(by_kind["diff"].runs, 2);
        assert_eq!(by_kind["deptree"].runs, 2);
        assert_eq!(by_kind["cli_view"].runs, 2);
        assert_eq!(by_kind["logview"].runs, 1);
        assert_eq!(by_kind["buildkit"].runs, 1);
        assert_eq!(by_kind["exec"].runs, 1);
        assert_eq!(by_kind["structured"].runs, 1);

        // Exact conservation across all views.
        assert_eq!(data.views.iter().map(|v| v.runs).sum::<u64>(), data.count);
        assert_eq!(
            data.views
                .iter()
                .map(|v| v.totals.net_saved_bytes)
                .sum::<i64>(),
            data.totals.net_saved_bytes
        );

        // JSON schema stability and token estimate labeling.
        let activity = Activity::default();
        let recalls = ArchiveRecalls::default();
        let json = build_stats_json(
            &ws,
            data,
            &activity,
            &recalls,
            None,
            None,
            None,
            None,
            &OutlinesSummary::default(),
            &DeltasSummary::default(),
            &ObservationsSummary::default(),
        );
        assert_eq!(json["runs"], 20);
        assert_eq!(json["views"].as_array().unwrap().len(), ViewKind::COUNT);
        assert_eq!(json["token_estimate"], tokens_core::method());
        assert!(json["estimated_tokens_net_saved"].as_i64().unwrap() > 0);
    }

    #[test]
    fn stats_edge_cases_empty_archive_single_day_and_negative_net_savings() {
        // 1. Empty archive without `.justless/` produces clean zeros and valid JSON.
        let (_dir, empty_ws) = temp_workspace();
        let now = now_ms();
        let empty = collect_stats(&[&empty_ws.state], now.saturating_sub(86_400_000)).unwrap();
        assert_eq!(empty.count, 0);
        assert_eq!(empty.totals.raw_bytes, 0);
        assert_eq!(empty.totals.net_saved_bytes, 0);
        assert!(empty.views.is_empty());
        assert!(empty.commands.is_empty());
        assert!(empty.timeline.is_empty());
        let empty_json = build_stats_json(
            &empty_ws,
            empty,
            &Activity::default(),
            &ArchiveRecalls::default(),
            None,
            None,
            None,
            None,
            &OutlinesSummary::default(),
            &DeltasSummary::default(),
            &ObservationsSummary::default(),
        );
        assert_eq!(empty_json["runs"], 0);
        assert_eq!(empty_json["net_saved_bytes"], 0);
        assert_eq!(empty_json["estimated_tokens_net_saved"], 0);
        assert_eq!(empty_json["views"], json!([]));
        assert_eq!(empty_json["days"], json!([]));

        // 2. Single-day (`--days 1`) timeline filter + negative net savings from full replay & growth.
        let (_dir2, ws) = temp_workspace();
        let runs_dir = ws.state.join("runs");
        fs::create_dir_all(&runs_dir).unwrap();
        let write_run =
            |id: &str, family: &str, completed_ms: u64, raw: u64, preview: usize, footer: usize| {
                let d = runs_dir.join(id);
                fs::create_dir_all(&d).unwrap();
                let rec = serde_json::json!({
                    "id": id,
                    "status": 0,
                    "raw_bytes": raw,
                    "preview_bytes": preview,
                    "footer_bytes": footer,
                    "completed_ms": completed_ms,
                    "family": family,
                    "diagnostics": [],
                    "source_digests": {},
                });
                fs::write(d.join("record.json"), rec.to_string()).unwrap();
                fs::write(d.join("stdout"), "line\n".repeat(40)).unwrap();
                fs::write(d.join("stderr"), "").unwrap();
                d
            };

        // Recent run whose full replay exceeds initial savings -> net = 2_000 - 500 - 2_000 = -500.
        let r1 = write_run("run-neg1", "cargo test", now - 1_000, 2_000, 450, 50);
        recall(&r1, Retrieval::Full, Some(2_000));
        // Older run (4 days ago) whose preview+footer grew past raw -> net = 100 - 180 = -80.
        write_run(
            "run-old1",
            "git status",
            now.saturating_sub(4 * 86_400_000),
            100,
            100,
            80,
        );

        let one_day_since = now.saturating_sub(86_400_000);
        let data = collect_stats(&[&ws.state], one_day_since).unwrap();
        assert_eq!(data.count, 2);
        assert_eq!(data.totals.net_saved_bytes, -580);
        assert!(data.estimate.net_tokens() < 0);
        // Only the recent run falls inside the 1-day timeline window.
        assert_eq!(data.timeline.len(), 1);
        let only_day = data.timeline.values().next().unwrap();
        assert_eq!(only_day.runs, 1);
        assert_eq!(only_day.totals.net_saved_bytes, -500);
        let git_cmd = data
            .commands
            .iter()
            .find(|c| c.family == "git status")
            .unwrap();
        assert_eq!(git_cmd.grown_runs, 1);
        assert_eq!(git_cmd.totals.net_saved_bytes, -80);

        let json = build_stats_json(
            &ws,
            data,
            &Activity::default(),
            &ArchiveRecalls::default(),
            None,
            None,
            None,
            None,
            &OutlinesSummary::default(),
            &DeltasSummary::default(),
            &ObservationsSummary::default(),
        );
        assert_eq!(json["net_saved_bytes"], -580);
        assert!(json["net_saved_percent"].as_f64().unwrap() < 0.0);
        assert!(json["estimated_tokens_net_saved"].as_i64().unwrap() < 0);
        assert_eq!(json["days"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn display_command_supports_wave_10_to_25_labels_and_graph_aggregates_all_commands() {
        for (family, label, expected) in [
            ("other", "mix deps.tree", "mix deps.tree"),
            ("other", "mix deps.get", "mix deps.get"),
            ("cargo", "cargo deny check", "cargo deny check"),
            ("other", "zig build test", "zig build test"),
            ("other", "zig test", "zig test"),
            (
                "other",
                "swift package show-dependencies",
                "swift package show-dependencies",
            ),
            ("other", "dotnet list package", "dotnet list package"),
            ("git", "git worktree list", "git worktree list"),
            ("git", "git submodule status", "git submodule status"),
            ("git", "git stash list", "git stash list"),
            ("other", "poetry show --tree", "poetry show --tree"),
            ("other", "composer show --tree", "composer show --tree"),
            ("other", "kubectl top pods", "kubectl top pods"),
            ("other", "kubectl top nodes", "kubectl top nodes"),
            ("other", "oc top pods", "oc top pods"),
            ("other", "bazel test", "bazel test"),
            ("other", "rails test", "rails test"),
            ("other", "tflint", "tflint"),
            ("other", "bandit", "bandit"),
            ("other", "semgrep", "semgrep"),
            ("other", "helm lint", "helm lint"),
            ("other", "oxlint", "oxlint"),
        ] {
            assert_eq!(
                display_command(family, label),
                expected,
                "family={family:?} label={label:?}"
            );
        }

        // Verify code-graph aggregation across worktrees/projects accounts for all graph commands.
        let (_d1, ws1) = temp_workspace();
        let (_d2, ws2) = temp_workspace();
        ws1.prepare_state().unwrap();
        ws2.prepare_state().unwrap();
        record_graph_use(&ws1, "review", 1_000, 10_000);
        record_graph_use(&ws1, "pack", 1_500, 15_000);
        record_graph_use(&ws1, "lookup", 500, 5_000);
        record_graph_use(&ws2, "path", 400, 4_000);
        record_graph_use(&ws2, "map", 800, 8_000);
        record_graph_use(&ws2, "query", 300, 3_000);

        let mut combined: Activity = get(&ws1.state.join("activity.json")).unwrap_or_default();
        let other: Activity = get(&ws2.state.join("activity.json")).unwrap_or_default();
        combined.include_worktree(&other);

        assert_eq!(combined.graph.calls, 6);
        assert_eq!(combined.graph.shown_bytes, 4_500);
        assert_eq!(combined.graph.referenced_file_bytes, 45_000);
        assert_eq!(combined.graph.net_saved_bytes(), 40_500);
        for cmd in ["review", "pack", "lookup", "path", "map", "query"] {
            assert_eq!(combined.graph.by_command.get(cmd), Some(&1), "{cmd}");
        }
        let line = combined.graph.line();
        assert!(line.contains("Code graph: 6 call(s)"), "{line}");
        assert!(line.contains("estimated at"), "{line}");
    }

    #[test]
    fn wave_27_to_31_labels_refinement_and_view_classification_stay_aligned() {
        // 1. Strictly allowlisted Wave 27-31 labels validate cleanly in `is_valid_stats_label`
        //    and refine coarse families without ever leaking arguments or secrets.
        for (family, label, argv, expected) in [
            (
                "other",
                "pip-audit",
                &["pip-audit", "-r", "requirements.txt"][..],
                "pip-audit",
            ),
            (
                "other",
                "bundle-audit",
                &["bundle-audit", "check"][..],
                "bundle-audit",
            ),
            (
                "other",
                "bundler-audit",
                &["bundler-audit", "check"][..],
                "bundle-audit",
            ),
            (
                "other",
                "bundle audit",
                &["bundle", "audit", "check"][..],
                "bundle audit",
            ),
            (
                "other",
                "trivy",
                &["trivy", "--cache-dir", "/tmp/c", "fs", "."][..],
                "trivy fs",
            ),
            (
                "other",
                "trivy config",
                &["trivy", "config", "infra/"][..],
                "trivy config",
            ),
            (
                "other",
                "trivy repo",
                &["trivy", "repo", "https://example.com/r"][..],
                "trivy repo",
            ),
            (
                "other",
                "checkov",
                &["checkov", "-d", "infra"][..],
                "checkov",
            ),
            (
                "other",
                "detekt",
                &["detekt", "--input", "src"][..],
                "detekt",
            ),
            (
                "other",
                "gitleaks",
                &["gitleaks", "detect", "--source", "."][..],
                "gitleaks detect",
            ),
            (
                "other",
                "gitleaks",
                &["gitleaks", "protect", "--staged"][..],
                "gitleaks protect",
            ),
            ("other", "oxlint", &["oxlint", "src/"][..], "oxlint"),
            (
                "other",
                "terraform",
                &["terraform", "-chdir=infra", "validate"][..],
                "terraform validate",
            ),
            (
                "other",
                "tofu",
                &["tofu", "-chdir=env", "validate"][..],
                "tofu validate",
            ),
            (
                "other",
                "kubectl rollout",
                &["kubectl", "-n", "prod", "rollout", "history", "deploy/api"][..],
                "kubectl rollout history",
            ),
            (
                "other",
                "oc",
                &["oc", "-n", "prod", "rollout", "history", "deploy/api"][..],
                "oc rollout history",
            ),
            (
                "other",
                "helm",
                &["helm", "-n", "prod", "history", "api"][..],
                "helm history",
            ),
            (
                "other",
                "docker compose ps",
                &["docker", "compose", "ps"][..],
                "docker compose ps",
            ),
            (
                "other",
                "podman compose ps",
                &["podman", "compose", "ps"][..],
                "podman compose ps",
            ),
            (
                "other",
                "gcloud",
                &[
                    "gcloud",
                    "--project",
                    "secret-p",
                    "sql",
                    "instances",
                    "list",
                ][..],
                "gcloud sql",
            ),
            (
                "other",
                "gcloud",
                &["gcloud", "run", "services", "list"][..],
                "gcloud run",
            ),
            (
                "other",
                "az",
                &[
                    "az",
                    "--subscription",
                    "secret-sub",
                    "aks",
                    "list",
                    "-o",
                    "table",
                ][..],
                "az aks",
            ),
            (
                "other",
                "az",
                &["az", "webapp", "list", "-o", "table"][..],
                "az webapp",
            ),
        ] {
            let owned_argv: Vec<String> = argv.iter().map(|s| (*s).to_owned()).collect();
            assert!(
                is_valid_stats_label(expected),
                "expected valid stats label: {expected}"
            );
            assert_eq!(
                display_command_for_record(family, label, &owned_argv),
                expected,
                "family={family:?} label={label:?} argv={argv:?}"
            );
            // Empty argv fallback also preserves valid labels.
            assert_eq!(display_command(family, expected), expected);
        }

        // Non-allowlisted 3-word labels (e.g. `kubectl rollout restart`) stay rejected.
        assert!(!is_valid_stats_label("kubectl rollout restart"));
        assert!(!is_valid_stats_label("gcloud auth print-access-token"));
        assert!(!is_valid_stats_label("az keyvault secret"));

        // 2. View classification for Wave 27-31 commands (both with argv AND empty-argv fallback!).
        let view_cases: &[(&[&str], &str, ViewKind)] = &[
            (&["trivy", "fs", "."], "trivy fs", ViewKind::LintReport),
            (
                &["trivy", "config", "."],
                "trivy config",
                ViewKind::LintReport,
            ),
            (
                &["trivy", "repo", "https://example.com/r"],
                "trivy repo",
                ViewKind::LintReport,
            ),
            (&["checkov", "-d", "."], "checkov", ViewKind::LintReport),
            (
                &["detekt", "--input", "src/"],
                "detekt",
                ViewKind::LintReport,
            ),
            (
                &["gitleaks", "detect"],
                "gitleaks detect",
                ViewKind::LintReport,
            ),
            (
                &["gitleaks", "protect"],
                "gitleaks protect",
                ViewKind::LintReport,
            ),
            (&["oxlint", "src/"], "oxlint", ViewKind::LintReport),
            (
                &["pip-audit", "-r", "requirements.txt"],
                "pip-audit",
                ViewKind::CliView,
            ),
            (
                &["bundle-audit", "check"],
                "bundle-audit",
                ViewKind::CliView,
            ),
            (
                &["bundle", "audit", "check"],
                "bundle audit",
                ViewKind::CliView,
            ),
            (
                &["gcloud", "run", "services", "list"],
                "gcloud run",
                ViewKind::CliView,
            ),
            (
                &["gcloud", "sql", "instances", "list"],
                "gcloud sql",
                ViewKind::CliView,
            ),
            (
                &["az", "aks", "list", "-o", "table"],
                "az aks",
                ViewKind::CliView,
            ),
            (
                &["az", "webapp", "list", "-o", "table"],
                "az webapp",
                ViewKind::CliView,
            ),
            (
                &["terraform", "validate"],
                "terraform validate",
                ViewKind::StructuredView,
            ),
            (
                &["tofu", "validate"],
                "tofu validate",
                ViewKind::StructuredView,
            ),
            (
                &["kubectl", "rollout", "history", "deploy/api"],
                "kubectl rollout history",
                ViewKind::StructuredView,
            ),
            (
                &["oc", "rollout", "history", "deploy/api"],
                "oc rollout history",
                ViewKind::StructuredView,
            ),
            (
                &["docker", "compose", "ps"],
                "docker compose ps",
                ViewKind::InventoryView,
            ),
            (
                &["podman", "compose", "ps"],
                "podman compose ps",
                ViewKind::InventoryView,
            ),
        ];

        for &(argv, label, expected_kind) in view_cases {
            let owned_argv: Vec<String> = argv.iter().map(|s| (*s).to_owned()).collect();
            // Even when `summary_kind` is empty (e.g. clean lint run or direct view compactor),
            // both argv-based and label-fallback classification must hit the exact bucket.
            let with_argv = classify_view(&ViewInput {
                unchanged: false,
                replaced: Some("stdout"),
                summary_kind: "",
                family: "other",
                label,
                argv: &owned_argv,
                raw_bytes: 5_000,
                shown: 500,
            });
            assert_eq!(
                with_argv, expected_kind,
                "argv classification mismatch for {argv:?}"
            );
            let label_only = classify_view(&ViewInput {
                unchanged: false,
                replaced: Some("stdout"),
                summary_kind: "",
                family: "other",
                label,
                argv: &[],
                raw_bytes: 5_000,
                shown: 500,
            });
            assert_eq!(
                label_only, expected_kind,
                "label-only classification mismatch for {label:?}"
            );
        }
    }

    #[test]
    fn wave_34_dev_env_wrappers_labels_and_view_buckets_stay_aligned() {
        // 1. Safe dev-env wrappers roll up under their inner command family, while
        //    unsafe/env-bearing wrapper forms stay un-unwrapped and never leak args.
        for (family, label, argv, expected) in [
            (
                "mise",
                "mise exec",
                &["mise", "exec", "--", "cargo", "test"][..],
                "cargo test",
            ),
            (
                "other",
                "mise x",
                &[
                    "mise",
                    "x",
                    "-C",
                    "packages/api",
                    "--",
                    "cargo",
                    "deny",
                    "check",
                ][..],
                "cargo deny check",
            ),
            (
                "asdf",
                "asdf",
                &["asdf", "exec", "cargo", "audit"][..],
                "cargo audit",
            ),
            (
                "volta",
                "volta",
                &["volta", "run", "--node", "20", "gh", "pr", "list"][..],
                "gh pr list",
            ),
            (
                "other",
                "kubectl",
                &["kubectl", "-n", "prod", "events", "-A"][..],
                "kubectl events",
            ),
            (
                "other",
                "oc",
                &["oc", "--context", "prod", "events"][..],
                "oc events",
            ),
            (
                "other",
                "cargo-deny",
                &["cargo-deny", "-L", "warn", "check"][..],
                "cargo-deny check",
            ),
            (
                "other",
                "gh pr",
                &["gh", "pr", "list", "--state", "open"][..],
                "gh pr list",
            ),
            (
                "other",
                "gh issue",
                &["gh", "issue", "ls"][..],
                "gh issue list",
            ),
            (
                "other",
                "gh",
                &["gh", "-R", "acme/repo", "run", "list"][..],
                "gh run list",
            ),
            (
                "other",
                "helm",
                &["helm", "-n", "prod", "status", "billing"][..],
                "helm status",
            ),
            // Unsafe/env-bearing wrappers MUST NOT unwrap or leak args.
            (
                "mise",
                "mise exec",
                &["mise", "exec", "python@3.12", "--", "cargo", "test"][..],
                "mise exec",
            ),
            (
                "other",
                "volta",
                &["volta", "run", "--env", "SECRET=123", "jest"][..],
                "volta",
            ),
        ] {
            let owned_argv: Vec<String> = argv.iter().map(|s| (*s).to_owned()).collect();
            assert_eq!(
                display_command_for_record(family, label, &owned_argv),
                expected,
                "family={family:?} label={label:?} argv={argv:?}"
            );
            assert!(
                is_valid_stats_label(expected),
                "expected valid stats label: {expected}"
            );
        }

        // 2. View classification for Wave 34 tools (both argv-based and empty-argv label fallback,
        //    and behind safe dev-env wrappers).
        let view_cases: &[(&[&str], &str, ViewKind)] = &[
            (
                &["kubectl", "events", "-A"],
                "kubectl events",
                ViewKind::CliView,
            ),
            (
                &["mise", "exec", "--", "kubectl", "events", "-A"],
                "kubectl events",
                ViewKind::CliView,
            ),
            (&["oc", "events"], "oc events", ViewKind::CliView),
            (&["cargo", "audit"], "cargo audit", ViewKind::CliView),
            (
                &["asdf", "exec", "cargo", "+nightly", "audit"],
                "cargo audit",
                ViewKind::CliView,
            ),
            (
                &["cargo", "deny", "check"],
                "cargo deny check",
                ViewKind::LintReport,
            ),
            (
                &["cargo-deny", "check"],
                "cargo-deny check",
                ViewKind::LintReport,
            ),
            (
                &["mise", "exec", "--", "cargo-deny", "check"],
                "cargo-deny check",
                ViewKind::LintReport,
            ),
            (&["gh", "pr", "list"], "gh pr list", ViewKind::CliView),
            (
                &["volta", "run", "--node", "20", "gh", "issue", "list"],
                "gh issue list",
                ViewKind::CliView,
            ),
            (&["gh", "run", "list"], "gh run list", ViewKind::CliView),
            (
                &["helm", "status", "billing"],
                "helm status",
                ViewKind::StructuredView,
            ),
            (
                &["mise", "exec", "--", "helm", "status", "billing"],
                "helm status",
                ViewKind::StructuredView,
            ),
            (
                &["helm", "history", "billing"],
                "helm history",
                ViewKind::StructuredView,
            ),
        ];

        for &(argv, label, expected_kind) in view_cases {
            let owned_argv: Vec<String> = argv.iter().map(|s| (*s).to_owned()).collect();
            let with_argv = classify_view(&ViewInput {
                unchanged: false,
                replaced: Some("stdout"),
                summary_kind: "",
                family: "other",
                label,
                argv: &owned_argv,
                raw_bytes: 5_000,
                shown: 500,
            });
            assert_eq!(
                with_argv, expected_kind,
                "argv classification mismatch for {argv:?}"
            );
            let label_only = classify_view(&ViewInput {
                unchanged: false,
                replaced: Some("stdout"),
                summary_kind: "",
                family: "other",
                label,
                argv: &[],
                raw_bytes: 5_000,
                shown: 500,
            });
            assert_eq!(
                label_only, expected_kind,
                "label-only classification mismatch for {label:?}"
            );
        }
    }
}
