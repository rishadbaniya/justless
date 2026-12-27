//! Compact, zero-semantic-loss views for high-frequency CLI raw dumps:
//! - `kubectl describe` / `oc describe`, `kubectl top` / `oc top`,
//!   `kubectl events` / `oc events`
//! - `docker stats --no-stream` / `podman stats --no-stream`
//! - `gh` / `glab` human views (`gh pr checks`, `gh run view`, `gh pr/issue view`,
//!   `glab mr/issue view`, `pr`/`issue`/`run`/`mr`/`pipeline` lists)
//! - Security audits (`npm audit`, `pnpm audit`, `yarn audit`, `cargo audit`,
//!   `pip-audit`, `bundle-audit`)
//! - Package & state inventories (`terraform`/`tofu state list`, `npm`/`pnpm`/`yarn`/`cargo` `outdated`,
//!   `pip list`/`freeze`, `uv pip list`)
//!
//! Every view keeps 100% of failures, warnings, unhealthy states, advisories, and
//! major version bumps, links every folded region back to exact 1-based
//! `[stdout:A-B]` archive line numbers, declines machine-formatted or unrecognized
//! output, and replaces the raw text only when strictly smaller and within
//! `max_bytes`.
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::LazyLock;

use regex::Regex;

use justless_core::view_util::{
    KUBECTL_VALUE_FLAGS, any_contains_ascii_ci, any_eq_ascii_ci,
    collapse_spaces as collapse_single_spaces, contains_ascii_ci_str, has_flag, has_flag_value,
    program_name as basename, short_slice as clip, skip_global_flags as skip_flags,
    split_clean_lines, starts_with_ascii_ci, stdout_tag,
};

/// Refuse inputs with pathologically long single lines (matches `capture::SCAN_LINE_LIMIT`).
const MAX_LINE_BYTES: usize = 256 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ViewKind {
    KubectlDescribe,
    KubeTop(&'static str),
    KubeEvents(&'static str),
    ContainerStats(&'static str),
    ComposePs(&'static str),
    GhPrChecks,
    GhRunView,
    ForgeView(&'static str),
    ForgeList(&'static str, bool), // (label, prioritize_failures)
    SecurityAudit(&'static str),
    TerraformStateList(&'static str),
    Outdated(&'static str),
    PipList,
    PipFreeze,
}

impl ViewKind {
    fn tag(self) -> &'static str {
        match self {
            Self::KubectlDescribe => "kubectl_describe",
            Self::KubeTop(_) => "kube_top",
            Self::KubeEvents(_) => "kube_events",
            Self::ContainerStats(_) => "container_stats",
            Self::ComposePs(_) => "compose_ps",
            Self::GhPrChecks => "gh_pr_checks",
            Self::GhRunView => "gh_run_view",
            Self::ForgeView(_) => "forge_view",
            Self::ForgeList(..) => "forge_list",
            Self::SecurityAudit(_) => "security_audit",
            Self::TerraformStateList(_) => "tf_state_list",
            Self::Outdated(_) => "outdated",
            Self::PipList => "pip_list",
            Self::PipFreeze => "pip_freeze",
        }
    }
}

/// Tag identifying which CLI view handles `words`, if any, for post-run planning.
pub fn kind_tag(words: &[&str]) -> Option<&'static str> {
    classify_words(words).map(ViewKind::tag)
}

/// Format raw stdout `text` produced by `words` into a strictly smaller view
/// within `max_bytes`, preserving 100% of critical signals with exact
/// `[stdout:A-B]` pointers. Returns `None` when the command or output is not
/// recognized, or when compaction does not beat the raw text within `max_bytes`.
pub fn format(words: &[&str], text: &str, max_bytes: usize) -> Option<String> {
    if text.is_empty() || max_bytes == 0 || text.contains('\0') {
        return None;
    }
    let kind = classify_words(words)?;
    let lines = split_clean_lines(text, MAX_LINE_BYTES)?;
    let rendered = match kind {
        ViewKind::KubectlDescribe => format_kubectl_describe(&lines, max_bytes),
        ViewKind::KubeTop(label) => format_kube_top(&lines, label, max_bytes),
        ViewKind::KubeEvents(label) => format_kube_events(&lines, label, max_bytes),
        ViewKind::ContainerStats(label) => {
            format_container_stats(&lines, text.len(), label, max_bytes)
        }
        ViewKind::ComposePs(label) => format_compose_ps(&lines, label, max_bytes),
        ViewKind::GhPrChecks => format_gh_pr_checks(&lines, text.len(), max_bytes),
        ViewKind::GhRunView => format_gh_run_view(&lines, max_bytes),
        ViewKind::ForgeView(label) => format_forge_view(&lines, text.len(), label, max_bytes),
        ViewKind::ForgeList(label, prioritize_failures) => {
            format_forge_list(&lines, text.len(), label, prioritize_failures, max_bytes)
        }
        ViewKind::SecurityAudit(label) => format_security_audit(&lines, label, max_bytes),
        ViewKind::TerraformStateList(label) => {
            format_terraform_state_list(&lines, label, max_bytes)
        }
        ViewKind::Outdated(label) => format_outdated(&lines, label, max_bytes),
        ViewKind::PipList => format_pip_list(&lines, text.len(), max_bytes),
        ViewKind::PipFreeze => format_pip_freeze(&lines, text.len(), max_bytes),
    }?;
    (rendered.len() <= max_bytes && rendered.len() < text.len()).then_some(rendered)
}

fn classify_words(words: &[&str]) -> Option<ViewKind> {
    let owned = justless_shell::wrappers::effective(words);
    let refs: Vec<&str> = match &owned {
        Some(w) => w.iter().map(String::as_str).collect(),
        None => words.to_vec(),
    };
    let tool = justless_shell::filters::unwrap_tool(&refs);
    let (&program, args) = tool.split_first()?;
    if has_flag(args, &["-h", "--help", "--version", "-V"]) {
        return None;
    }
    match basename(program) {
        prog @ ("kubectl" | "oc") => {
            let args = skip_flags(args, KUBECTL_VALUE_FLAGS, &["--insecure-skip-tls-verify"]);
            match args {
                ["describe", tail @ ..] => {
                    if has_flag(tail, &["-h", "--help"]) {
                        return None;
                    }
                    Some(ViewKind::KubectlDescribe)
                }
                ["top", resource, tail @ ..]
                    if matches!(*resource, "pod" | "pods" | "po" | "node" | "nodes" | "no") =>
                {
                    if has_flag(
                        tail,
                        &[
                            "--no-headers",
                            "-w",
                            "--watch",
                            "-o",
                            "--output",
                            "-h",
                            "--help",
                        ],
                    ) {
                        return None;
                    }
                    let is_nodes = matches!(*resource, "node" | "nodes" | "no");
                    let label = match (prog, is_nodes) {
                        ("oc", true) => "oc top nodes",
                        ("oc", false) => "oc top pods",
                        (_, true) => "kubectl top nodes",
                        (_, false) => "kubectl top pods",
                    };
                    Some(ViewKind::KubeTop(label))
                }
                // `get events` takes the inventory events view; the `events` verb
                // shares the routing gate so machine formats and watches stay raw.
                ["events", ..] => justless_shell::known::is_kubectl_events_display_args(args)
                    .then_some(ViewKind::KubeEvents(if prog == "oc" {
                        "oc events"
                    } else {
                        "kubectl events"
                    })),
                _ => None,
            }
        }
        prog @ ("docker" | "podman") => {
            if let ["compose", rest @ ..] = args {
                let ["ps", tail @ ..] = justless_shell::filters::compose_subcommand(rest)? else {
                    return None;
                };
                return classify_compose_ps(
                    tail,
                    if prog == "podman" {
                        "podman compose ps"
                    } else {
                        "docker compose ps"
                    },
                );
            }
            let args = skip_flags(
                args,
                &["-H", "--host", "--context", "-c", "--config"],
                &["-D", "--debug"],
            );
            let tail = match args {
                ["stats", rest @ ..] | ["container", "stats", rest @ ..] => rest,
                _ => return None,
            };
            let mut no_stream = false;
            let mut after_double_dash = false;
            for &arg in tail {
                if after_double_dash {
                    continue;
                }
                if arg == "--" {
                    after_double_dash = true;
                    continue;
                }
                match arg {
                    "--no-stream" => no_stream = true,
                    "-a" | "--all" => {}
                    word if word.starts_with('-') => return None,
                    _ => {}
                }
            }
            no_stream.then_some(ViewKind::ContainerStats(if prog == "podman" {
                "podman stats"
            } else {
                "docker stats"
            }))
        }
        prog @ ("docker-compose" | "podman-compose") => {
            let ["ps", tail @ ..] = justless_shell::filters::compose_subcommand(args)? else {
                return None;
            };
            classify_compose_ps(
                tail,
                if prog == "podman-compose" {
                    "podman compose ps"
                } else {
                    "docker compose ps"
                },
            )
        }
        "gh" => {
            let args = skip_flags(args, &["-R", "--repo", "--hostname"], &[]);
            match args {
                ["pr", "checks", tail @ ..] => {
                    if has_flag(
                        tail,
                        &[
                            "--json",
                            "-q",
                            "--jq",
                            "-t",
                            "--template",
                            "-w",
                            "--web",
                            "--watch",
                        ],
                    ) {
                        return None;
                    }
                    Some(ViewKind::GhPrChecks)
                }
                ["run", "view", tail @ ..] => {
                    if has_flag(
                        tail,
                        &[
                            "--json",
                            "-q",
                            "--jq",
                            "-t",
                            "--template",
                            "-w",
                            "--web",
                            "--log",
                            "--log-failed",
                        ],
                    ) {
                        return None;
                    }
                    Some(ViewKind::GhRunView)
                }
                [sub @ ("pr" | "issue"), "view", tail @ ..] => {
                    if has_flag(
                        tail,
                        &["--json", "-q", "--jq", "-t", "--template", "-w", "--web"],
                    ) {
                        return None;
                    }
                    let label = if *sub == "pr" {
                        "gh pr view"
                    } else {
                        "gh issue view"
                    };
                    Some(ViewKind::ForgeView(label))
                }
                [
                    sub @ ("pr" | "issue" | "run" | "release"),
                    "list" | "ls",
                    tail @ ..,
                ] => {
                    if has_flag(
                        tail,
                        &["--json", "-q", "--jq", "-t", "--template", "-w", "--web"],
                    ) || (*sub != "release"
                        && !justless_shell::known::is_gh_list_display_args(args))
                    {
                        return None;
                    }
                    let label = match *sub {
                        "pr" => "gh pr list",
                        "issue" => "gh issue list",
                        "run" => "gh run list",
                        _ => "gh release list",
                    };
                    Some(ViewKind::ForgeList(label, *sub == "run"))
                }
                _ => None,
            }
        }
        "glab" => {
            let args = skip_flags(args, &["-R", "--repo"], &[]);
            match args {
                [sub @ ("mr" | "issue"), "view", tail @ ..] => {
                    if has_flag(
                        tail,
                        &[
                            "-F",
                            "--output",
                            "-o",
                            "--json",
                            "-q",
                            "--jq",
                            "-t",
                            "--template",
                            "-w",
                            "--web",
                        ],
                    ) {
                        return None;
                    }
                    let label = if *sub == "mr" {
                        "glab mr view"
                    } else {
                        "glab issue view"
                    };
                    Some(ViewKind::ForgeView(label))
                }
                [
                    sub @ ("mr" | "issue" | "pipeline" | "ci" | "release"),
                    "list" | "ls",
                    tail @ ..,
                ] => {
                    if has_flag(tail, &["-F", "--output", "-o", "-w", "--web"]) {
                        return None;
                    }
                    let label = match *sub {
                        "mr" => "glab mr list",
                        "issue" => "glab issue list",
                        "pipeline" | "ci" => "glab pipeline list",
                        _ => "glab release list",
                    };
                    Some(ViewKind::ForgeList(
                        label,
                        matches!(*sub, "pipeline" | "ci"),
                    ))
                }
                _ => None,
            }
        }
        prog @ ("npm" | "pnpm" | "yarn") => {
            let args = justless_shell::filters::js_workspace_args(prog, args)?;
            match args {
                ["audit", tail @ ..] => {
                    if tail.contains(&"fix")
                        || has_flag(tail, &["--fix", "--json", "--parseable", "-p"])
                    {
                        return None;
                    }
                    let label = match prog {
                        "npm" => "npm audit",
                        "pnpm" => "pnpm audit",
                        _ => "yarn audit",
                    };
                    Some(ViewKind::SecurityAudit(label))
                }
                ["outdated", tail @ ..] => {
                    if has_flag(tail, &["--json", "--parseable", "-p"]) {
                        return None;
                    }
                    let label = match prog {
                        "npm" => "npm outdated",
                        "pnpm" => "pnpm outdated",
                        _ => "yarn outdated",
                    };
                    Some(ViewKind::Outdated(label))
                }
                _ => None,
            }
        }
        "cargo" => match justless_shell::filters::cargo_args(args) {
            ["audit", ..] => justless_shell::known::is_cargo_audit_display_args(args)
                .then_some(ViewKind::SecurityAudit("cargo audit")),
            ["outdated", tail @ ..] => {
                if has_flag(tail, &["--json"]) || has_flag_value(tail, &["--format"], &["json"]) {
                    return None;
                }
                Some(ViewKind::Outdated("cargo outdated"))
            }
            _ => None,
        },
        "pip" | "pip3" => classify_pip(args),
        "pip-audit" => {
            if has_flag(
                args,
                &["--fix", "-f", "--format", "-o", "--output", "--json"],
            ) || args.iter().take_while(|&&a| a != "--").any(|a| {
                !a.starts_with("--")
                    && ((a.starts_with("-f") && a.len() > 2)
                        || (a.starts_with("-o") && a.len() > 2))
            }) {
                return None;
            }
            Some(ViewKind::SecurityAudit("pip-audit"))
        }
        "bundle-audit" | "bundler-audit" => classify_bundle_audit(args),
        "bundle" | "bundler" => match args {
            ["audit", rest @ ..] => classify_bundle_audit(rest),
            _ => None,
        },
        "uv" => match args {
            ["pip", rest @ ..] => classify_pip(rest),
            _ => None,
        },
        prog @ ("terraform" | "tofu") => {
            let args = skip_flags(args, &["-chdir"], &[]);
            let ["state", "list", tail @ ..] = args else {
                return None;
            };
            if has_flag(tail, &["-h", "--help"]) {
                return None;
            }
            Some(ViewKind::TerraformStateList(if prog == "tofu" {
                "tofu state list"
            } else {
                "terraform state list"
            }))
        }
        _ => None,
    }
}

fn classify_pip(args: &[&str]) -> Option<ViewKind> {
    match args {
        ["list", tail @ ..] => {
            if has_flag_value(tail, &["--format"], &["json", "freeze"]) {
                return None;
            }
            if has_flag(tail, &["-o", "--outdated"]) {
                Some(ViewKind::Outdated("pip list --outdated"))
            } else {
                Some(ViewKind::PipList)
            }
        }
        ["freeze", tail @ ..] => {
            if has_flag(tail, &["-h", "--help"]) {
                return None;
            }
            Some(ViewKind::PipFreeze)
        }
        _ => None,
    }
}

fn classify_bundle_audit(args: &[&str]) -> Option<ViewKind> {
    let tail = match args {
        ["check", rest @ ..] => rest,
        [sub, ..] if matches!(*sub, "update" | "stats" | "version" | "help") => return None,
        rest => rest,
    };
    if has_flag(
        tail,
        &[
            "-u",
            "--update",
            "-F",
            "-f",
            "--format",
            "-o",
            "--output",
            "--json",
            "-h",
            "--help",
            "-V",
            "--version",
        ],
    ) || tail.iter().take_while(|&&a| a != "--").any(|arg| {
        arg.strip_prefix('-')
            .filter(|s| !s.is_empty() && !s.starts_with('-'))
            .is_some_and(|cluster| {
                cluster
                    .chars()
                    .any(|c| matches!(c, 'u' | 'F' | 'f' | 'o' | 'h' | 'V'))
            })
    }) {
        return None;
    }
    Some(ViewKind::SecurityAudit("bundle-audit"))
}

fn classify_compose_ps(tail: &[&str], label: &'static str) -> Option<ViewKind> {
    let mut i = 0;
    while i < tail.len() {
        let arg = tail[i];
        if arg == "--" {
            break;
        }
        let (flag, inline) = arg
            .split_once('=')
            .map_or((arg, None), |(f, v)| (f, Some(v)));
        if matches!(flag, "--status" | "--filter") {
            if inline.is_none() {
                i += 1;
                if tail.get(i).is_none_or(|v| v.starts_with('-')) {
                    return None;
                }
            }
            i += 1;
            continue;
        }
        if matches!(arg, "-a" | "--all" | "--no-trunc" | "--orphans") {
            i += 1;
            continue;
        }
        if arg.starts_with('-') {
            return None;
        }
        i += 1;
    }
    Some(ViewKind::ComposePs(label))
}

#[inline]
fn indent_of(line: &str) -> usize {
    line.bytes().take_while(|&b| b == b' ').count()
}

fn tighten_spaces(s: &str) -> Cow<'_, str> {
    let trimmed = s.trim();
    if !trimmed.contains('\t') && !trimmed.contains("   ") {
        return Cow::Borrowed(trimmed);
    }
    let mut out = String::with_capacity(trimmed.len());
    let mut space_run = 0usize;
    for ch in trimmed.chars() {
        if ch == '\t' {
            if space_run < 2 && !out.is_empty() {
                while space_run < 2 {
                    out.push(' ');
                    space_run += 1;
                }
            }
        } else if ch == ' ' {
            if space_run < 2 {
                out.push(' ');
                space_run += 1;
            }
        } else {
            space_run = 0;
            out.push(ch);
        }
    }
    Cow::Owned(out)
}

// ===========================================================================
// 1. kubectl describe / oc describe
// ===========================================================================

struct KubeSection<'a> {
    key: &'a str,
    inline_value: &'a str,
    first_line: usize,
    last_line: usize,
    body: Vec<(usize, &'a str)>,
}

struct KubeResource<'a> {
    first_line: usize,
    last_line: usize,
    sections: Vec<KubeSection<'a>>,
}

fn parse_top_kv(line: &str) -> Option<(&str, &str)> {
    if line.is_empty() || line.starts_with([' ', '\t']) {
        return None;
    }
    let (key, val) = line.split_once(':')?;
    if key.is_empty()
        || !key.bytes().next().is_some_and(|b| b.is_ascii_alphabetic())
        || key.contains("  ")
    {
        return None;
    }
    Some((key.trim(), val.trim()))
}

fn format_kubectl_describe(lines: &[Cow<'_, str>], max_bytes: usize) -> Option<String> {
    let mut resources: Vec<KubeResource<'_>> = Vec::new();
    let mut trailing_errors: Vec<(usize, &str)> = Vec::new();
    let mut current: Option<KubeResource<'_>> = None;

    for (idx, cow) in lines.iter().enumerate() {
        let line_no = idx + 1;
        let line = cow.as_ref();
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if line.starts_with("Error from server") || line.starts_with("error:") {
            trailing_errors.push((line_no, trimmed));
            continue;
        }
        if let Some((key, val)) = parse_top_kv(line) {
            if key == "Name" {
                if let Some(res) = current.take() {
                    resources.push(res);
                }
                current = Some(KubeResource {
                    first_line: line_no,
                    last_line: line_no,
                    sections: vec![KubeSection {
                        key,
                        inline_value: val,
                        first_line: line_no,
                        last_line: line_no,
                        body: Vec::new(),
                    }],
                });
            } else {
                // Unrecognized leading text before any `Name:` block.
                let res = current.as_mut()?;
                res.last_line = line_no;
                res.sections.push(KubeSection {
                    key,
                    inline_value: val,
                    first_line: line_no,
                    last_line: line_no,
                    body: Vec::new(),
                });
            }
        } else {
            let res = current.as_mut()?;
            res.last_line = line_no;
            if let Some(sec) = res.sections.last_mut() {
                sec.last_line = line_no;
                sec.body.push((line_no, line));
            }
        }
    }
    if let Some(res) = current {
        resources.push(res);
    }
    if resources.is_empty() || resources.iter().all(|r| r.sections.len() < 2) {
        return None;
    }

    let rendered: Vec<(bool, usize, usize, String, String)> = resources
        .iter()
        .map(|res| {
            let (unhealthy, summary_name, text) = render_kube_resource(res);
            (unhealthy, res.first_line, res.last_line, summary_name, text)
        })
        .collect();

    let mut error_tail = String::with_capacity(trailing_errors.len() * 64);
    for (n, err) in &trailing_errors {
        let _ = writeln!(error_tail, "{err} {}", stdout_tag(*n, *n));
    }

    // Order unhealthy resources ahead of healthy ones (preserving input order within each group).
    let mut ordered: Vec<usize> = (0..rendered.len()).collect();
    if rendered.len() > 1 {
        ordered.sort_by_key(|&i| (!rendered[i].0, i));
    }

    // Try rendering all compacted resources first.
    let estimated_full: usize =
        rendered.iter().map(|r| r.4.len() + 1).sum::<usize>() + error_tail.len();
    let mut full = String::with_capacity(estimated_full);
    for (pos, &i) in ordered.iter().enumerate() {
        if pos > 0 {
            full.push('\n');
        }
        full.push_str(&rendered[i].4);
    }
    full.push_str(&error_tail);
    if full.len() <= max_bytes {
        return Some(full);
    }

    // Multiple resources exceeding budget: keep unhealthy resources first, then healthy,
    // folding overflow behind counts + exact `[stdout:A-B]` pointers.
    if rendered.len() > 1 {
        let mut out = String::with_capacity(max_bytes.min(full.len()));
        let unhealthy_count = rendered.iter().filter(|r| r.0).count();
        let _ = writeln!(
            out,
            "kubectl describe: {} resources ({} unhealthy)",
            rendered.len(),
            unhealthy_count
        );
        let reserve = error_tail.len() + 96;
        let mut omitted: Vec<(bool, usize, usize)> = Vec::new();
        for &i in &ordered {
            let (unhealthy, first, last, ref short_name, ref body) = rendered[i];
            let sep = usize::from(!out.is_empty());
            if out.len() + sep + body.len() + reserve <= max_bytes {
                out.push_str(body);
            } else if !unhealthy {
                let one_line = format!("  {short_name} {}\n", stdout_tag(first, last));
                if out.len() + one_line.len() + reserve <= max_bytes {
                    out.push_str(&one_line);
                } else {
                    omitted.push((unhealthy, first, last));
                }
            } else {
                // Keep at least a clipped prefix of an unhealthy resource rather than dropping it.
                let avail = max_bytes.saturating_sub(out.len() + reserve);
                if avail > 120 {
                    out.push_str(&fit_lines_with_tail(body, avail, first, last));
                } else {
                    omitted.push((unhealthy, first, last));
                }
            }
        }
        if !omitted.is_empty() {
            let first = omitted.iter().map(|o| o.1).min().unwrap_or(1);
            let last = omitted.iter().map(|o| o.2).max().unwrap_or(first);
            let _ = writeln!(
                out,
                "+{} more resources {}",
                omitted.len(),
                stdout_tag(first, last)
            );
        }
        out.push_str(&error_tail);
        if out.len() <= max_bytes {
            return Some(out);
        }
    }

    // Single huge resource still exceeding `max_bytes`: keep top identity + unhealthy
    // details and trim tail lines cleanly with `[stdout:A-B]`.
    let (_, first, last, _, _) = &rendered[ordered[0]];
    let avail = max_bytes.saturating_sub(error_tail.len());
    let mut trimmed = fit_lines_with_tail(&full, avail, *first, *last);
    trimmed.push_str(&error_tail);
    (trimmed.len() <= max_bytes).then_some(trimmed)
}

fn fit_lines_with_footer(
    body: &str,
    max_bytes: usize,
    label: &str,
    first: usize,
    last: usize,
) -> String {
    let footer = format!("... [truncated; {label} {}]\n", stdout_tag(first, last));
    if body.len() <= max_bytes {
        return body.to_owned();
    }
    let cap = max_bytes.saturating_sub(footer.len());
    let mut out = String::with_capacity(max_bytes);
    for line in body.split_inclusive('\n') {
        if out.len() + line.len() > cap {
            break;
        }
        out.push_str(line);
    }
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&footer);
    out
}

fn fit_lines_with_tail(body: &str, max_bytes: usize, first: usize, last: usize) -> String {
    fit_lines_with_footer(body, max_bytes, "full describe", first, last)
}

fn render_kube_resource(res: &KubeResource<'_>) -> (bool, String, String) {
    let mut out = String::with_capacity(res.sections.len().saturating_mul(64) + 128);
    let mut unhealthy = false;
    let mut name = "";
    let mut namespace = "";
    let mut status = "";

    for sec in &res.sections {
        match sec.key {
            "Name" => {
                name = sec.inline_value;
                let _ = writeln!(out, "Name: {}", sec.inline_value);
            }
            "Namespace" => {
                namespace = sec.inline_value;
                let _ = writeln!(out, "Namespace: {}", sec.inline_value);
            }
            "Status" | "Phase" => {
                status = sec.inline_value;
                if !matches!(
                    sec.inline_value,
                    "Running" | "Succeeded" | "Completed" | "Active" | "Bound" | "Ready"
                ) {
                    unhealthy = true;
                }
                let _ = writeln!(out, "{}: {}", sec.key, sec.inline_value);
            }
            "Node" | "IP" | "Controlled By" | "Replicas" | "StrategyType" | "Selector" | "Type"
            | "ClusterIP" | "External-IP" | "Port" | "TargetPort" | "Endpoints" | "Reason"
            | "Message" | "Nominated Node" | "Taints" => {
                if sec.key == "Reason"
                    || sec.key == "Message"
                    || (sec.key == "Replicas"
                        && contains_ascii_ci_str(sec.inline_value, "unavailable")
                        && !contains_ascii_ci_str(sec.inline_value, "0 unavailable"))
                {
                    unhealthy = true;
                }
                if sec.body.is_empty() {
                    let _ = writeln!(out, "{}: {}", sec.key, sec.inline_value);
                } else if sec.body.len() <= 3 {
                    let _ = writeln!(out, "{}: {}", sec.key, sec.inline_value);
                    for (_, line) in &sec.body {
                        let _ = writeln!(out, "  {}", collapse_single_spaces(line));
                    }
                } else {
                    let _ = writeln!(
                        out,
                        "{}: {} entries {}",
                        sec.key,
                        sec.body.len(),
                        stdout_tag(sec.first_line, sec.last_line)
                    );
                }
            }
            "IPs" => {
                let ips: Vec<&str> = sec
                    .body
                    .iter()
                    .filter_map(|(_, l)| l.trim().strip_prefix("IP:").map(str::trim))
                    .collect();
                if !ips.is_empty() {
                    let _ = writeln!(out, "IPs: {}", ips.join(", "));
                } else if !sec.inline_value.is_empty() {
                    let _ = writeln!(out, "IPs: {}", sec.inline_value);
                }
            }
            "Annotations" => {
                if sec.inline_value == "<none>" && sec.body.is_empty() {
                    continue;
                }
                let count = count_kv_entries(sec.inline_value, &sec.body);
                let has_last_applied = sec.inline_value.contains("last-applied-configuration")
                    || sec
                        .body
                        .iter()
                        .any(|(_, l)| l.contains("last-applied-configuration"));
                let note = if has_last_applied {
                    " (includes last-applied-configuration)"
                } else {
                    ""
                };
                let _ = writeln!(
                    out,
                    "Annotations: {count} {}{note} {}",
                    if count == 1 { "entry" } else { "entries" },
                    stdout_tag(sec.first_line, sec.last_line)
                );
            }
            "Labels" => {
                if sec.inline_value == "<none>" && sec.body.is_empty() {
                    continue;
                }
                let count = count_kv_entries(sec.inline_value, &sec.body);
                if count <= 2 && sec.body.len() <= 1 && sec.inline_value.len() <= 80 {
                    let mut items = Vec::new();
                    if !sec.inline_value.is_empty() {
                        items.push(sec.inline_value);
                    }
                    for (_, l) in &sec.body {
                        items.push(l.trim());
                    }
                    let _ = writeln!(out, "Labels: {}", items.join(", "));
                } else {
                    let _ = writeln!(
                        out,
                        "Labels: {count} {} {}",
                        if count == 1 { "entry" } else { "entries" },
                        stdout_tag(sec.first_line, sec.last_line)
                    );
                }
            }
            "Volumes" => {
                if sec.inline_value == "<none>" && sec.body.is_empty() {
                    continue;
                }
                let count = count_named_blocks(&sec.body, 2).max(1);
                let _ = writeln!(
                    out,
                    "Volumes: {count} {} {}",
                    if count == 1 { "volume" } else { "volumes" },
                    stdout_tag(sec.first_line, sec.last_line)
                );
            }
            "Containers" | "Init Containers" | "Ephemeral Containers" => {
                let (sec_unhealthy, rendered_sec) = render_kube_containers(sec.key, &sec.body, 2);
                unhealthy |= sec_unhealthy;
                out.push_str(&rendered_sec);
            }
            "Pod Template" => {
                let (tpl_unhealthy, rendered_tpl) = render_kube_pod_template(sec);
                unhealthy |= tpl_unhealthy;
                out.push_str(&rendered_tpl);
            }
            "Conditions" => {
                let (cond_unhealthy, rendered_cond) = render_kube_conditions(sec);
                unhealthy |= cond_unhealthy;
                out.push_str(&rendered_cond);
            }
            "Events" => {
                let (ev_unhealthy, rendered_ev) = render_kube_events(sec);
                unhealthy |= ev_unhealthy;
                out.push_str(&rendered_ev);
            }
            "Tolerations"
            | "Node-Selectors"
            | "System Info"
            | "Non-terminated Pods"
            | "Allocated resources"
            | "Images"
            | "Addresses" => {
                if sec.inline_value == "<none>" && sec.body.is_empty() {
                    continue;
                }
                let total_lines = usize::from(!sec.inline_value.is_empty()) + sec.body.len();
                if total_lines > 2 {
                    let _ = writeln!(
                        out,
                        "{}: {} lines {}",
                        sec.key,
                        total_lines,
                        stdout_tag(sec.first_line, sec.last_line)
                    );
                }
            }
            _ => {
                // Keep short unknown fields only if single-line; fold large multi-line sections.
                if sec.body.len() >= 4 {
                    let _ = writeln!(
                        out,
                        "{}: {} lines {}",
                        sec.key,
                        sec.body.len(),
                        stdout_tag(sec.first_line, sec.last_line)
                    );
                }
            }
        }
    }

    let summary_name = match (namespace.is_empty(), status.is_empty()) {
        (false, false) => format!("{namespace}/{name} ({status})"),
        (true, false) => format!("{name} ({status})"),
        (false, true) => format!("{namespace}/{name}"),
        (true, true) => name.to_owned(),
    };
    (unhealthy, summary_name, out)
}

fn count_kv_entries(inline: &str, body: &[(usize, &str)]) -> usize {
    let min_indent = body.iter().map(|(_, l)| indent_of(l)).min().unwrap_or(2);
    let body_entries = body
        .iter()
        .filter(|(_, l)| indent_of(l) == min_indent)
        .count();
    usize::from(!inline.is_empty() && inline != "<none>") + body_entries
}

fn count_named_blocks(body: &[(usize, &str)], target_indent: usize) -> usize {
    body.iter()
        .filter(|(_, l)| indent_of(l) == target_indent && l.trim_end().ends_with(':'))
        .count()
}

fn render_kube_pod_template(sec: &KubeSection<'_>) -> (bool, String) {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Pod Template: {}",
        stdout_tag(sec.first_line, sec.last_line)
    );
    let mut unhealthy = false;
    let mut i = 0;
    while i < sec.body.len() {
        let (line_no, line) = sec.body[i];
        let ind = indent_of(line);
        let trimmed = line.trim();
        if ind == 2
            && let Some((sub_key, sub_val)) = trimmed.split_once(':')
        {
            let sub_key = sub_key.trim();
            let sub_val = sub_val.trim();
            let mut j = i + 1;
            let mut sub_body = Vec::new();
            while j < sec.body.len() && indent_of(sec.body[j].1) > 2 {
                sub_body.push(sec.body[j]);
                j += 1;
            }
            let last_line = sub_body.last().map_or(line_no, |b| b.0);
            match sub_key {
                "Containers" | "Init Containers" => {
                    let (u, rendered) = render_kube_containers(sub_key, &sub_body, 4);
                    unhealthy |= u;
                    for rline in rendered.lines() {
                        let _ = writeln!(out, "  {rline}");
                    }
                }
                "Labels" | "Annotations" => {
                    let count = count_kv_entries(sub_val, &sub_body);
                    if count > 0 {
                        let _ = writeln!(
                            out,
                            "  {sub_key}: {count} {} {}",
                            if count == 1 { "entry" } else { "entries" },
                            stdout_tag(line_no, last_line)
                        );
                    }
                }
                "Volumes" => {
                    let count = count_named_blocks(&sub_body, 4).max(1);
                    let _ = writeln!(
                        out,
                        "  Volumes: {count} {} {}",
                        if count == 1 { "volume" } else { "volumes" },
                        stdout_tag(line_no, last_line)
                    );
                }
                _ => {}
            }
            i = j;
            continue;
        }
        i += 1;
    }
    (unhealthy, out)
}

fn render_kube_containers(
    section_name: &str,
    body: &[(usize, &str)],
    name_indent: usize,
) -> (bool, String) {
    // Split body into per-container blocks starting at `name_indent` ending with `:`.
    struct ContainerBlock<'a> {
        name: &'a str,
        first_line: usize,
        last_line: usize,
        lines: Vec<(usize, &'a str)>,
    }

    let mut blocks: Vec<ContainerBlock<'_>> = Vec::new();
    for &(line_no, line) in body {
        let ind = indent_of(line);
        let trimmed = line.trim();
        if ind == name_indent
            && let Some(cname) = trimmed.strip_suffix(':')
            && !cname.contains(' ')
        {
            blocks.push(ContainerBlock {
                name: cname,
                first_line: line_no,
                last_line: line_no,
                lines: Vec::new(),
            });
        } else if let Some(block) = blocks.last_mut() {
            block.last_line = line_no;
            block.lines.push((line_no, line));
        }
    }
    if blocks.is_empty() {
        return (false, String::new());
    }

    let field_indent = name_indent + 2;
    let mut out = String::with_capacity(blocks.len().saturating_mul(128) + 32);
    let _ = writeln!(out, "{section_name}:");
    let mut any_unhealthy = false;
    let mut healthy_summary_buf = String::new();

    for block in &blocks {
        let mut image = "";
        let mut state = "";
        let mut state_reason = "";
        let mut state_exit_code: Option<i64> = None;
        let mut has_last_state = false;
        let mut ready: Option<&str> = None;
        let mut started: Option<&str> = None;
        let mut restart_count: Option<u64> = None;
        let mut in_state_block = false;

        for &(_, line) in &block.lines {
            let ind = indent_of(line);
            let trimmed = line.trim();
            if ind == field_indent {
                in_state_block = false;
                if let Some((k, v)) = trimmed.split_once(':') {
                    let k = k.trim();
                    let v = v.trim();
                    match k {
                        "Image" => image = v,
                        "State" => {
                            state = v;
                            in_state_block = true;
                        }
                        "Last State" => has_last_state = true,
                        "Ready" => ready = Some(v),
                        "Started" => started = Some(v),
                        "Restart Count" => restart_count = v.parse::<u64>().ok(),
                        _ => {}
                    }
                }
            } else if in_state_block && let Some((k, v)) = trimmed.split_once(':') {
                let k = k.trim();
                let v = v.trim();
                if k == "Reason" {
                    state_reason = v;
                } else if k == "Exit Code" {
                    state_exit_code = v.parse::<i64>().ok();
                }
            }
        }

        let is_live = !state.is_empty() || ready.is_some() || restart_count.is_some();
        let completed_ok = state.eq_ignore_ascii_case("Terminated")
            && state_reason.eq_ignore_ascii_case("Completed")
            && state_exit_code == Some(0);
        let state_unhealthy =
            !state.is_empty() && !state.eq_ignore_ascii_case("Running") && !completed_ok;
        let ready_unhealthy =
            ready.is_some_and(|r| !r.eq_ignore_ascii_case("True")) && !completed_ok;
        let started_unhealthy = started.is_some_and(|s| s.eq_ignore_ascii_case("False"));
        let restarts_unhealthy = restart_count.is_some_and(|r| r > 0);
        let container_unhealthy = state_unhealthy
            || ready_unhealthy
            || started_unhealthy
            || restarts_unhealthy
            || has_last_state;
        any_unhealthy |= container_unhealthy;

        if is_live && !container_unhealthy {
            let state_label = if state.is_empty() { "Running" } else { state };
            let ready_label = ready.unwrap_or("True");
            let restarts = restart_count.unwrap_or(0);
            let _ = write!(
                healthy_summary_buf,
                "  {}: {state_label}, Ready={ready_label}, Restarts={restarts}",
                block.name
            );
            if !image.is_empty() {
                let _ = write!(healthy_summary_buf, " ({image})");
            }
            let _ = writeln!(
                healthy_summary_buf,
                " {}",
                stdout_tag(block.first_line, block.last_line)
            );
            continue;
        }

        // Unhealthy live container OR Pod Template container: preserve all critical state
        // fields verbatim at top and fold noisy Environment/Mounts/huge Args sections.
        let _ = writeln!(
            out,
            "  {}: {}",
            block.name,
            stdout_tag(block.first_line, block.last_line)
        );
        let mut i = 0;
        while i < block.lines.len() {
            let (line_no, line) = block.lines[i];
            let ind = indent_of(line);
            let trimmed = line.trim();
            if ind == field_indent
                && let Some((k, v)) = trimmed.split_once(':')
            {
                let k = k.trim();
                let v = v.trim();
                let mut j = i + 1;
                let mut sub = Vec::new();
                while j < block.lines.len() && indent_of(block.lines[j].1) > field_indent {
                    sub.push(block.lines[j]);
                    j += 1;
                }
                let last_line = sub.last().map_or(line_no, |s| s.0);
                match k {
                    "Environment" | "Environment Variables from" | "Mounts" => {
                        if v != "<none>" || !sub.is_empty() {
                            let count = sub.len().max(usize::from(!v.is_empty() && v != "<none>"));
                            let unit = match k {
                                "Mounts" => {
                                    if count == 1 {
                                        "mount"
                                    } else {
                                        "mounts"
                                    }
                                }
                                "Environment Variables from" => {
                                    if count == 1 {
                                        "source"
                                    } else {
                                        "sources"
                                    }
                                }
                                _ => {
                                    if count == 1 {
                                        "var"
                                    } else {
                                        "vars"
                                    }
                                }
                            };
                            let _ = writeln!(
                                out,
                                "    {k}: {count} {unit} {}",
                                stdout_tag(line_no, last_line)
                            );
                        }
                    }
                    "Args" if sub.len() > 6 => {
                        let _ = writeln!(
                            out,
                            "    Args: {} entries {}",
                            sub.len(),
                            stdout_tag(line_no, last_line)
                        );
                    }
                    "State" | "Last State" | "Ready" | "Started" | "Restart Count" | "Image"
                    | "Limits" | "Requests" | "Liveness" | "Readiness" | "Startup" | "Command"
                    | "Args" | "Port" | "Ports" => {
                        if v.is_empty() {
                            let _ = writeln!(out, "    {k}:");
                        } else {
                            let _ = writeln!(out, "    {k}: {v}");
                        }
                        for &(_, sline) in &sub {
                            let _ = writeln!(out, "      {}", collapse_single_spaces(sline));
                        }
                    }
                    _ => {
                        // Skip boilerplate container IDs / image IDs / Host Port unless unhealthy context needs them.
                    }
                }
                i = j;
                continue;
            }
            i += 1;
        }
    }
    out.push_str(&healthy_summary_buf);
    (any_unhealthy, out)
}

fn is_healthy_condition(cond_type: &str, status: &str) -> bool {
    const INVERTED: &[&str] = &[
        "MemoryPressure",
        "DiskPressure",
        "PIDPressure",
        "NetworkUnavailable",
        "DisruptionTarget",
        "ReplicaFailure",
    ];
    if INVERTED.contains(&cond_type) || cond_type.ends_with("Pressure") {
        status.eq_ignore_ascii_case("False")
    } else {
        status.eq_ignore_ascii_case("True")
    }
}

fn render_kube_conditions(sec: &KubeSection<'_>) -> (bool, String) {
    let mut healthy_first = 0usize;
    let mut healthy_last = 0usize;
    let mut healthy_count = 0usize;
    let mut unhealthy_rows: Vec<(usize, Cow<'_, str>)> = Vec::new();

    for &(line_no, line) in &sec.body {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with("Type ")
            || trimmed.starts_with("Type\t")
            || trimmed.starts_with("----")
        {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(ctype) = parts.next() else {
            continue;
        };
        let Some(cstatus) = parts.next() else {
            continue;
        };
        if is_healthy_condition(ctype, cstatus) {
            healthy_count += 1;
            if healthy_first == 0 {
                healthy_first = line_no;
            }
            healthy_last = line_no;
        } else {
            unhealthy_rows.push((line_no, tighten_spaces(trimmed)));
        }
    }

    let mut out = String::with_capacity(unhealthy_rows.len() * 64 + 48);
    if unhealthy_rows.is_empty() {
        if healthy_count > 0 {
            let _ = writeln!(
                out,
                "Conditions: {healthy_count} healthy {}",
                stdout_tag(sec.first_line, sec.last_line)
            );
        }
        return (false, out);
    }

    let _ = writeln!(out, "Conditions:");
    for (line_no, row) in &unhealthy_rows {
        let _ = writeln!(out, "  {row} {}", stdout_tag(*line_no, *line_no));
    }
    if healthy_count > 0 {
        let _ = writeln!(
            out,
            "  (+{healthy_count} healthy {})",
            stdout_tag(healthy_first, healthy_last)
        );
    }
    (true, out)
}

fn render_kube_events(sec: &KubeSection<'_>) -> (bool, String) {
    if sec.inline_value == "<none>" && sec.body.is_empty() {
        return (false, "Events: <none>\n".to_owned());
    }
    let mut normal_count = 0usize;
    let mut normal_first = 0usize;
    let mut normal_last = 0usize;
    let mut warnings: Vec<(usize, usize, Cow<'_, str>)> = Vec::new();
    let mut current_is_normal = false;

    for &(line_no, line) in &sec.body {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || (trimmed.starts_with("Type")
                && trimmed.contains("Reason")
                && trimmed.contains("Message"))
            || trimmed.starts_with("----")
        {
            continue;
        }
        if trimmed.starts_with("Normal ") || trimmed.starts_with("Normal\t") {
            current_is_normal = true;
            normal_count += 1;
            if normal_first == 0 {
                normal_first = line_no;
            }
            normal_last = line_no;
        } else if trimmed.starts_with("Warning ") || trimmed.starts_with("Warning\t") {
            current_is_normal = false;
            warnings.push((line_no, line_no, tighten_spaces(trimmed)));
        } else if current_is_normal {
            normal_last = line_no;
        } else if let Some(last) = warnings.last_mut() {
            last.1 = line_no;
            let buf = last.2.to_mut();
            buf.push(' ');
            buf.push_str(trimmed);
        } else {
            warnings.push((line_no, line_no, tighten_spaces(trimmed)));
        }
    }

    let mut out = String::with_capacity(warnings.len() * 96 + 48);
    if warnings.is_empty() && normal_count == 0 {
        return (false, out);
    }
    let _ = writeln!(out, "Events:");
    for (first, last, msg) in &warnings {
        let _ = writeln!(out, "  {msg} {}", stdout_tag(*first, *last));
    }
    if normal_count > 0 {
        let _ = writeln!(
            out,
            "  Normal events: {normal_count} {}",
            stdout_tag(normal_first, normal_last)
        );
    }
    (!warnings.is_empty(), out)
}

// ===========================================================================
// 2. gh / glab human views
// ===========================================================================

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum CheckState {
    Fail,
    Pending,
    Skipped,
    Pass,
}

fn parse_check_status_word(word: &str) -> Option<CheckState> {
    if any_eq_ascii_ci(word, &["pass", "passed", "success"]) {
        Some(CheckState::Pass)
    } else if any_eq_ascii_ci(
        word,
        &[
            "fail",
            "failed",
            "failure",
            "error",
            "timed_out",
            "startup_failure",
            "action_required",
        ],
    ) {
        Some(CheckState::Fail)
    } else if any_eq_ascii_ci(
        word,
        &[
            "pending",
            "queued",
            "in_progress",
            "expected",
            "waiting",
            "requested",
        ],
    ) {
        Some(CheckState::Pending)
    } else if any_eq_ascii_ci(
        word,
        &[
            "skipping",
            "skipped",
            "cancel",
            "cancelled",
            "canceled",
            "neutral",
            "stale",
        ],
    ) {
        Some(CheckState::Skipped)
    } else {
        None
    }
}

/// Classify a `gh pr checks` line. For `Pass` rows, returns `Cow::Borrowed("")`
/// without allocating/formatting the line since passing rows fold to a count.
fn classify_check_line(line: &str) -> Option<(CheckState, Cow<'_, str>)> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Format A: TTY icon prefix (`✓  name  34s  url`, `X  name  2m  url`, `*  ...`, `-  ...`).
    if let Some((icon, rest)) = trimmed.split_once(char::is_whitespace) {
        let state = match icon {
            "✓" | "✔" | "✅" => Some(CheckState::Pass),
            "X" | "✗" | "✘" | "✕" | "✖" | "×" | "!" | "❌" => Some(CheckState::Fail),
            "*" | "○" | "●" | "⏳" | "◐" | "◑" | "◒" | "◓" | "◌" => {
                Some(CheckState::Pending)
            }
            "-" | "⊘" | "–" => Some(CheckState::Skipped),
            _ => None,
        };
        if let Some(state) = state
            && !rest.trim().is_empty()
        {
            let formatted = if state == CheckState::Pass {
                Cow::Borrowed("")
            } else {
                tighten_spaces(trimmed)
            };
            return Some((state, formatted));
        }
    }
    // Format B: TSV (`name\tstatus\tduration\turl`) or multi-space columns.
    let cols: Vec<&str> = if trimmed.contains('\t') {
        trimmed.split('\t').map(str::trim).collect()
    } else {
        split_multi_space(trimmed)
    };
    if cols.len() >= 2
        && let Some(state) = parse_check_status_word(cols[1])
    {
        if state == CheckState::Pass {
            return Some((state, Cow::Borrowed("")));
        }
        let mut compact = String::with_capacity(trimmed.len());
        let mut first = true;
        for col in cols {
            if !col.is_empty() {
                if !first {
                    compact.push_str("  ");
                }
                compact.push_str(col);
                first = false;
            }
        }
        return Some((state, Cow::Owned(compact)));
    }
    None
}

fn split_multi_space(line: &str) -> Vec<&str> {
    let mut cols = Vec::new();
    let bytes = line.as_bytes();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b' ' {
            let run_start = i;
            while i < bytes.len() && bytes[i] == b' ' {
                i += 1;
            }
            if i - run_start >= 2 {
                let cell = line[start..run_start].trim();
                if !cell.is_empty() {
                    cols.push(cell);
                }
                start = i;
            }
        } else {
            i += 1;
        }
    }
    let tail = line[start..].trim();
    if !tail.is_empty() {
        cols.push(tail);
    }
    cols
}

fn format_gh_pr_checks(lines: &[Cow<'_, str>], raw_len: usize, max_bytes: usize) -> Option<String> {
    let mut header_lines: Vec<&str> = Vec::new();
    let mut passed_count = 0usize;
    let mut passed_first = 0usize;
    let mut passed_last = 0usize;
    let mut attention: Vec<(CheckState, usize, Cow<'_, str>)> = Vec::new();
    let mut parsed = 0usize;

    for (idx, cow) in lines.iter().enumerate() {
        let line_no = idx + 1;
        let trimmed = cow.as_ref().trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some((state, formatted)) = classify_check_line(trimmed) {
            parsed += 1;
            if state == CheckState::Pass {
                passed_count += 1;
                if passed_first == 0 {
                    passed_first = line_no;
                }
                passed_last = line_no;
            } else {
                attention.push((state, line_no, formatted));
            }
        } else if parsed == 0 && header_lines.len() < 3 {
            header_lines.push(trimmed);
        } else {
            // Unrecognized line mid-output: refuse to risk dropping unknown data.
            return None;
        }
    }

    if parsed == 0 || (passed_count == 0 && raw_len <= max_bytes) {
        return None;
    }

    attention.sort_by_key(|(state, line_no, _)| (*state, *line_no));

    let mut out = String::with_capacity(
        max_bytes.min(128 + header_lines.len() * 48 + attention.len().saturating_mul(96)),
    );
    for h in &header_lines {
        let _ = writeln!(out, "{h}");
    }
    if attention.is_empty() {
        let _ = writeln!(
            out,
            "gh pr checks: {passed_count} passed {}",
            stdout_tag(passed_first, passed_last)
        );
        return (out.len() <= max_bytes).then_some(out);
    }

    let pass_line = if passed_count > 0 {
        format!(
            "{passed_count} passed {}\n",
            stdout_tag(passed_first, passed_last)
        )
    } else {
        String::new()
    };
    let mut kept = 0usize;
    let reserve = pass_line.len() + 64;
    let mut line_buf = String::with_capacity(128);
    for (_, line_no, formatted) in &attention {
        line_buf.clear();
        let _ = writeln!(line_buf, "{formatted} {}", stdout_tag(*line_no, *line_no));
        if out.len() + line_buf.len() + reserve <= max_bytes {
            out.push_str(&line_buf);
            kept += 1;
        } else {
            break;
        }
    }
    if kept < attention.len() {
        let rest_first = attention[kept].1;
        let rest_last = attention.last().map_or(rest_first, |a| a.1);
        let _ = writeln!(
            out,
            "+{} more non-passing checks {}",
            attention.len() - kept,
            stdout_tag(rest_first, rest_last)
        );
    }
    out.push_str(&pass_line);
    (kept > 0 && out.len() <= max_bytes).then_some(out)
}

fn classify_status_icon_line(trimmed: &str) -> Option<CheckState> {
    let (icon, rest) = trimmed.split_once(char::is_whitespace)?;
    if rest.trim().is_empty() {
        return None;
    }
    match icon {
        "✓" | "✔" | "✅" => Some(CheckState::Pass),
        "X" | "✗" | "✘" | "✕" | "✖" | "×" | "!" | "❌" => Some(CheckState::Fail),
        "*" | "○" | "●" | "⏳" | "◐" | "◑" | "◒" | "◓" | "◌" => {
            Some(CheckState::Pending)
        }
        "-" | "⊘" | "–" => Some(CheckState::Skipped),
        _ => None,
    }
}

fn format_gh_run_view(lines: &[Cow<'_, str>], max_bytes: usize) -> Option<String> {
    struct RunJob<'a> {
        line_no: usize,
        last_line: usize,
        text: &'a str,
        state: CheckState,
        steps: Vec<(usize, &'a str, CheckState)>,
    }

    let mut lead: Vec<&str> = Vec::new();
    let mut jobs: Vec<RunJob<'_>> = Vec::new();
    let mut tail: Vec<&str> = Vec::new();
    let mut in_jobs = false;
    let mut saw_jobs_header = false;
    let mut after_jobs = false;

    for (idx, cow) in lines.iter().enumerate() {
        let line_no = idx + 1;
        let line = cow.as_ref();
        let trimmed = line.trim();
        if trimmed == "JOBS" {
            in_jobs = true;
            saw_jobs_header = true;
            continue;
        }
        if in_jobs
            && (trimmed == "ANNOTATIONS"
                || trimmed.starts_with("For more information")
                || trimmed.starts_with("View this run on GitHub:")
                || trimmed.starts_with("To see what failed"))
        {
            in_jobs = false;
            after_jobs = true;
            tail.push(trimmed);
            continue;
        }
        if after_jobs {
            if !trimmed.is_empty() {
                tail.push(trimmed);
            }
            continue;
        }
        if !in_jobs {
            if !trimmed.is_empty() {
                lead.push(trimmed);
            }
            continue;
        }
        if trimmed.is_empty() {
            continue;
        }
        let ind = indent_of(line);
        let Some(state) = classify_status_icon_line(trimmed) else {
            // Non-icon line inside JOBS (e.g. wrapped annotation or error detail): keep as failure detail.
            if let Some(job) = jobs.last_mut() {
                job.state = job.state.min(CheckState::Fail);
                job.last_line = line_no;
                job.steps.push((line_no, trimmed, CheckState::Fail));
            }
            continue;
        };
        if ind == 0 {
            jobs.push(RunJob {
                line_no,
                last_line: line_no,
                text: trimmed,
                state,
                steps: Vec::new(),
            });
        } else if let Some(job) = jobs.last_mut() {
            job.last_line = line_no;
            if state < job.state {
                job.state = state;
            }
            job.steps.push((line_no, trimmed, state));
        } else {
            jobs.push(RunJob {
                line_no,
                last_line: line_no,
                text: trimmed,
                state,
                steps: Vec::new(),
            });
        }
    }

    if !saw_jobs_header && jobs.len() < 2 {
        return None;
    }
    if jobs.is_empty() {
        return None;
    }

    let mut non_passing: Vec<&RunJob<'_>> = Vec::new();
    let mut passed_count = 0usize;
    let mut passed_first = usize::MAX;
    let mut passed_last = 0usize;
    for job in &jobs {
        if job.state == CheckState::Pass {
            passed_count += 1;
            passed_first = passed_first.min(job.line_no);
            passed_last = passed_last.max(job.last_line);
        } else {
            non_passing.push(job);
        }
    }
    // Pin failing jobs first, then pending/in-progress, then skipped/cancelled.
    non_passing.sort_by_key(|j| (j.state, j.line_no));

    let mut lead_block = String::with_capacity(lead.len() * 64 + 16);
    for line in &lead {
        let _ = writeln!(lead_block, "{line}");
    }
    if saw_jobs_header {
        lead_block.push_str("JOBS\n");
    }

    let mut tail_block = String::with_capacity(tail.len() * 64);
    for line in &tail {
        let _ = writeln!(tail_block, "{line}");
    }

    let passed_summary = if passed_count > 0 {
        let unit = if passed_count == 1 { "job" } else { "jobs" };
        format!(
            "✓ {passed_count} passed {unit} {}\n",
            stdout_tag(passed_first, passed_last)
        )
    } else {
        String::new()
    };

    let render_job = |dst: &mut String, job: &RunJob<'_>| {
        let _ = writeln!(
            dst,
            "{} {}",
            job.text,
            stdout_tag(job.line_no, job.last_line)
        );
        // Inside a non-passing job, collapse passing steps to counts + `[stdout:A-B]`
        // and keep 100% of failing/pending/cancelled/skipped steps verbatim.
        let mut step_pass = 0usize;
        let mut step_first = 0usize;
        let mut step_last = 0usize;
        let flush_steps = |out: &mut String, c: &mut usize, f: &mut usize, l: &mut usize| {
            if *c > 0 {
                let unit = if *c == 1 { "step" } else { "steps" };
                let _ = writeln!(out, "  ✓ {c} passed {unit} {}", stdout_tag(*f, *l));
                *c = 0;
                *f = 0;
                *l = 0;
            }
        };
        for &(sno, stext, sstate) in &job.steps {
            if sstate == CheckState::Pass {
                step_pass += 1;
                if step_first == 0 {
                    step_first = sno;
                }
                step_last = sno;
            } else {
                flush_steps(dst, &mut step_pass, &mut step_first, &mut step_last);
                let _ = writeln!(dst, "  {stext} {}", stdout_tag(sno, sno));
            }
        }
        flush_steps(dst, &mut step_pass, &mut step_first, &mut step_last);
    };

    let mut full = String::with_capacity(
        lead_block.len()
            + non_passing.len().saturating_mul(160)
            + passed_summary.len()
            + tail_block.len(),
    );
    full.push_str(&lead_block);
    for job in &non_passing {
        render_job(&mut full, job);
    }
    full.push_str(&passed_summary);
    full.push_str(&tail_block);

    if full.len() <= max_bytes {
        return Some(full);
    }

    // Over budget: preserve lead, failing/pending jobs first, passed summary, and tail ANNOTATIONS.
    let mut out = String::with_capacity(max_bytes);
    out.push_str(&lead_block);
    let fixed_tail = passed_summary.len() + tail_block.len();
    let reserve = fixed_tail + 64;
    let mut job_buf = String::with_capacity(256);
    let mut kept = 0usize;
    for job in &non_passing {
        job_buf.clear();
        render_job(&mut job_buf, job);
        if out.len() + job_buf.len() + reserve <= max_bytes {
            out.push_str(&job_buf);
            kept += 1;
        } else {
            break;
        }
    }
    if kept < non_passing.len() {
        let rest = &non_passing[kept..];
        let first = rest.iter().map(|j| j.line_no).min().unwrap_or(1);
        let last = rest.iter().map(|j| j.last_line).max().unwrap_or(first);
        let _ = writeln!(
            out,
            "+{} more non-passing jobs {}",
            rest.len(),
            stdout_tag(first, last)
        );
    }
    if out.len() + passed_summary.len() + tail_block.len() <= max_bytes {
        out.push_str(&passed_summary);
        out.push_str(&tail_block);
        return Some(out);
    }
    if out.len() + tail_block.len() <= max_bytes {
        out.push_str(&tail_block);
        return Some(out);
    }

    let first = jobs.first().map_or(1, |j| j.line_no);
    let last = lines.len();
    let trimmed = fit_lines_with_tail(&full, max_bytes, first, last);
    (trimmed.len() <= max_bytes).then_some(trimmed)
}

fn forge_row_priority(row: &str) -> u8 {
    let first = row
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim_matches(['(', ')']);
    if matches!(
        first,
        "X" | "✗"
            | "✘"
            | "✕"
            | "✖"
            | "×"
            | "!"
            | "❌"
            | "failure"
            | "failed"
            | "timed_out"
            | "action_required"
            | "startup_failure"
    ) || row.contains("  failure  ")
        || row.contains("  failed  ")
        || row.contains("  timed_out  ")
        || row.contains("  action_required  ")
        || row.contains("  startup_failure  ")
    {
        return 0;
    }
    if matches!(
        first,
        "*" | "○" | "●" | "⏳" | "in_progress" | "running" | "queued" | "pending" | "waiting"
    ) || row.contains("  in_progress  ")
        || row.contains("  running  ")
        || row.contains("  queued  ")
        || row.contains("  pending  ")
    {
        return 1;
    }
    2
}

fn format_forge_list(
    lines: &[Cow<'_, str>],
    raw_len: usize,
    label: &str,
    prioritize_failures: bool,
    max_bytes: usize,
) -> Option<String> {
    let mut preamble: Vec<&str> = Vec::new();
    let mut header: Option<Cow<'_, str>> = None;
    let mut rows: Vec<(usize, Cow<'_, str>)> = Vec::with_capacity(lines.len().min(512));

    for (idx, cow) in lines.iter().enumerate() {
        let line_no = idx + 1;
        let trimmed = cow.as_ref().trim();
        if trimmed.is_empty() {
            continue;
        }
        if rows.is_empty()
            && header.is_none()
            && (trimmed.starts_with("Showing ") || trimmed.starts_with("showing "))
        {
            preamble.push(trimmed);
            continue;
        }
        let tightened = tighten_spaces(trimmed);
        if rows.is_empty() && header.is_none() && is_upper_table_header(trimmed) {
            header = Some(tightened);
            continue;
        }
        rows.push((line_no, tightened));
    }

    if rows.len() < 3 {
        return None;
    }

    // First try keeping all tightened rows.
    let mut full = String::with_capacity(raw_len.min(max_bytes + 256));
    for p in &preamble {
        let _ = writeln!(full, "{p}");
    }
    if let Some(h) = &header {
        let _ = writeln!(full, "{h}");
    }
    for (_, row) in &rows {
        let _ = writeln!(full, "{row}");
    }
    if full.len() <= max_bytes {
        // Only replace an inline fitting list if tightening saved at least 10% (or raw exceeded budget).
        if raw_len > max_bytes || full.len() * 10 <= raw_len * 9 {
            return Some(full);
        }
        return None;
    }

    // Over budget: keep preamble, header, priority rows (failing runs when applicable),
    // and as many top rows as fit, folding the rest behind `+N more ... [stdout:A-B]`.
    let mut out = String::with_capacity(max_bytes);
    if preamble.is_empty() {
        let _ = writeln!(out, "{label}: {} items", rows.len());
    } else {
        for p in &preamble {
            let _ = writeln!(out, "{p}");
        }
    }
    if let Some(h) = &header {
        let _ = writeln!(out, "{h}");
    }

    let reserve = 72usize;
    let mut kept_indices = vec![false; rows.len()];
    let mut kept_count = 0usize;
    let mut line_buf = String::with_capacity(128);

    if prioritize_failures {
        for tier in [0u8, 1] {
            for (i, (line_no, row)) in rows.iter().enumerate() {
                if kept_indices[i] || forge_row_priority(row) != tier {
                    continue;
                }
                line_buf.clear();
                let _ = writeln!(line_buf, "{row} {}", stdout_tag(*line_no, *line_no));
                if out.len() + line_buf.len() + reserve <= max_bytes {
                    out.push_str(&line_buf);
                    kept_indices[i] = true;
                    kept_count += 1;
                }
            }
        }
    }
    for (i, (_, row)) in rows.iter().enumerate() {
        if kept_indices[i] {
            continue;
        }
        let needed = row.len() + 1;
        if out.len() + needed + reserve <= max_bytes {
            out.push_str(row);
            out.push('\n');
            kept_indices[i] = true;
            kept_count += 1;
        } else {
            break;
        }
    }

    let omitted_count = rows.len() - kept_count;
    if omitted_count > 0 {
        let mut first = usize::MAX;
        let mut last = 0usize;
        for (i, (line_no, _)) in rows.iter().enumerate() {
            if !kept_indices[i] {
                first = first.min(*line_no);
                last = last.max(*line_no);
            }
        }
        let _ = writeln!(
            out,
            "+{omitted_count} more {} {}",
            if omitted_count == 1 { "item" } else { "items" },
            stdout_tag(first, last)
        );
    }
    (kept_count > 0 && out.len() <= max_bytes).then_some(out)
}

fn is_upper_table_header(trimmed: &str) -> bool {
    let cols = if trimmed.contains('\t') {
        trimmed.split('\t').map(str::trim).collect::<Vec<_>>()
    } else {
        split_multi_space(trimmed)
    };
    cols.len() >= 3
        && cols.iter().all(|c| {
            !c.is_empty()
                && c.bytes()
                    .all(|b| b.is_ascii_uppercase() || matches!(b, b' ' | b'_' | b'-' | b'/'))
        })
}

// ===========================================================================
// 2b. gh pr/issue view & glab mr/issue view
// ===========================================================================

static HTML_TAG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"<[^>]+>").expect("valid html tag regex"));
static MD_LINKED_IMG_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\[!\[[^\]]*\]\([^)]*\)\]\([^)]*\)|\[!\[[^\]]*\]\[[^\]]*\]\]\[[^\]]*\]")
        .expect("valid markdown linked image regex")
});
static MD_IMG_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"!\[[^\]]*\]\([^)]*\)|!\[[^\]]*\]\[[^\]]*\]").expect("valid markdown image regex")
});
static HTML_LINKED_IMG_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)<a\b[^>]*>\s*(?:<picture\b[^>]*>.*?</picture>|<img\b[^>]*>)\s*</a>")
        .expect("valid html linked image regex")
});
static HTML_IMG_TAG_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)<(?:img|source)\b[^>]*>|(?:</?(?:p|div|span|picture|center|br|hr)\b[^>]*>)")
        .expect("valid html image/wrapper regex")
});
static MD_LINK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[([^\]]+)\]\([^)]+\)").expect("valid markdown link regex"));

struct ForgeComment<'a> {
    author: String,
    header_display: String,
    first_line: usize,
    last_line: usize,
    body_lines: Vec<(usize, &'a str)>,
}

struct FoldedEntry {
    first_line: usize,
    last_line: usize,
    text: String,
}

fn is_forge_meta_key(key: &str) -> bool {
    matches!(
        key.trim().to_ascii_lowercase().as_str(),
        "title"
            | "state"
            | "draft"
            | "author"
            | "labels"
            | "assignees"
            | "reviewers"
            | "projects"
            | "milestone"
            | "number"
            | "url"
            | "additions"
            | "deletions"
            | "comments"
            | "auto-merge"
            | "base"
            | "head"
            | "branch"
            | "branches"
            | "source"
            | "target"
            | "source branch"
            | "target branch"
            | "mergeable"
            | "locked"
            | "upvotes"
            | "downvotes"
            | "created"
            | "updated"
            | "merged"
            | "closed"
            | "time estimate"
            | "time spent"
            | "weight"
            | "epic"
            | "iteration"
    )
}

fn is_comment_meta_key(key: &str) -> bool {
    matches!(
        key.trim().to_ascii_lowercase().as_str(),
        "author"
            | "association"
            | "edited"
            | "status"
            | "created"
            | "updated"
            | "date"
            | "id"
            | "url"
    )
}

fn parse_kv_line(line: &str) -> Option<(&str, &str)> {
    let (key, rest) = line.split_once(':')?;
    if key.is_empty() || key.starts_with(char::is_whitespace) {
        return None;
    }
    if !rest.is_empty() && !rest.starts_with(['\t', ' ']) {
        return None;
    }
    Some((key.trim(), rest.trim()))
}

fn is_bot_author(author: &str) -> bool {
    let clean = author.trim().trim_start_matches('@').to_ascii_lowercase();
    if clean.is_empty() {
        return false;
    }
    if clean.ends_with("[bot]")
        || clean.ends_with("-bot")
        || clean.ends_with("_bot")
        || clean.ends_with("-robot")
    {
        return true;
    }
    matches!(
        clean.as_str(),
        "codecov"
            | "codecov-commenter"
            | "codecov-io"
            | "vercel"
            | "dependabot"
            | "dependabot-preview"
            | "github-actions"
            | "sonarcloud"
            | "sonarqubecloud"
            | "netlify"
            | "renovate"
            | "mergify"
            | "coveralls"
            | "circleci"
            | "netlify-cms"
            | "cloudflare-workers-and-pages"
            | "coderabbitai"
            | "sourcery-ai"
            | "deepsource-autofix"
            | "greenkeeper"
            | "allcontributors"
            | "size-limit"
            | "bundlewatch"
            | "danger"
            | "gitlab-qa"
            | "bot"
    )
}

fn is_valid_username_token(token: &str) -> bool {
    let u = token.trim().trim_start_matches('@');
    if u.is_empty() || u.len() > 64 {
        return false;
    }
    let Some(first) = u.bytes().next() else {
        return false;
    };
    if !first.is_ascii_alphabetic() {
        return false;
    }
    if !u
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'[' | b']'))
    {
        return false;
    }
    !matches!(
        u.to_ascii_lowercase().as_str(),
        "open"
            | "closed"
            | "merged"
            | "draft"
            | "view"
            | "labels"
            | "reviewers"
            | "assignees"
            | "milestone"
            | "projects"
            | "comments"
            | "state"
            | "source"
            | "target"
            | "title"
            | "author"
            | "url"
    )
}

fn parse_tty_comment_header(line: &str) -> Option<(String, String)> {
    let trimmed = line.trim();
    if trimmed.is_empty()
        || trimmed.starts_with(['#', '-', '*', '>', '|', '`', '<', '[', '+'])
        || trimmed.starts_with("View this ")
    {
        return None;
    }
    if let Some((left, right)) = trimmed
        .split_once(" • ")
        .or_else(|| trimmed.split_once(" · "))
    {
        let left = left.trim();
        let right = right.trim();
        let user = if let Some((u, role_rest)) = left.split_once(" (") {
            if !role_rest.ends_with(')') {
                return None;
            }
            u.trim()
        } else {
            left
        };
        if !is_valid_username_token(user) {
            return None;
        }
        let low = right.to_ascii_lowercase();
        let looks_like_comment_meta = low.contains("ago")
            || low.contains("yesterday")
            || low.contains("just now")
            || low.contains("edited")
            || low.contains("approved")
            || low.contains("changes requested")
            || low.contains("commented")
            || low.contains("202")
            || low.contains("201")
            || right.ends_with('•')
            || right.ends_with('·');
        if looks_like_comment_meta {
            let author = user.trim_start_matches('@').to_owned();
            let header = trimmed
                .trim_end_matches(|c: char| c == '•' || c == '·' || c.is_whitespace())
                .to_owned();
            return Some((author, header));
        }
    }
    if let Some((left, right)) = trimmed.split_once(" commented ") {
        let user = left.trim();
        if is_valid_username_token(user) && !right.trim().is_empty() {
            return Some((user.trim_start_matches('@').to_owned(), trimmed.to_owned()));
        }
    }
    None
}

fn is_divider_line(trimmed: &str) -> bool {
    !trimmed.is_empty()
        && trimmed.len() >= 3
        && trimmed
            .chars()
            .all(|c| matches!(c, '-' | '─' | '—' | '=' | '_'))
}

fn is_forge_footer_line(trimmed: &str) -> bool {
    trimmed.starts_with("View this pull request on ")
        || trimmed.starts_with("View this issue on ")
        || trimmed.starts_with("View this merge request on ")
}

fn is_badge_or_image_line(trimmed: &str) -> bool {
    if trimmed.is_empty() {
        return false;
    }
    // Markdown reference-style badge definition: `[ci-badge]: https://img.shields.io/...`
    if let Some((label, url)) = trimmed.split_once("]: ")
        && label.starts_with('[')
        && !label[1..].contains(']')
    {
        let low = url.to_ascii_lowercase();
        if low.contains("shields.io")
            || low.contains("badgen.net")
            || low.contains("badge.svg")
            || low.contains("badge.png")
            || low.contains("codecov.io")
            || low.contains("coveralls.io")
            || low.contains("sonarcloud.io/api/project_badges")
            || low.contains("vercel.com/button")
        {
            return true;
        }
    }
    let low = trimmed.to_ascii_lowercase();
    let has_img_marker = trimmed.contains("![")
        || low.contains("<img")
        || low.contains("<source")
        || low.contains("shields.io")
        || low.contains("badge.svg")
        || low.contains("badgen.net");
    if !has_img_marker {
        return false;
    }
    let stripped = MD_LINKED_IMG_RE.replace_all(trimmed, "");
    let stripped = MD_IMG_RE.replace_all(&stripped, "");
    let stripped = HTML_LINKED_IMG_RE.replace_all(&stripped, "");
    let stripped = HTML_IMG_TAG_RE.replace_all(&stripped, "");
    let residual = stripped.replace("&nbsp;", "");
    residual
        .trim()
        .chars()
        .all(|c| c.is_whitespace() || matches!(c, '|' | '•' | '·' | '-' | '/'))
}

fn is_unchecked_checkbox(trimmed: &str) -> bool {
    trimmed.starts_with("- [ ] ")
        || trimmed.starts_with("* [ ] ")
        || trimmed.starts_with("+ [ ] ")
        || matches!(trimmed, "- [ ]" | "* [ ]" | "+ [ ]")
}

fn is_checked_checkbox(trimmed: &str) -> bool {
    trimmed.starts_with("- [x] ")
        || trimmed.starts_with("- [X] ")
        || trimmed.starts_with("* [x] ")
        || trimmed.starts_with("* [X] ")
        || trimmed.starts_with("+ [x] ")
        || trimmed.starts_with("+ [X] ")
}

fn count_tag_occurrences(lower: &str, needle: &str) -> usize {
    let mut count = 0usize;
    let mut rest = lower;
    while let Some(pos) = rest.find(needle) {
        let after = &rest[pos + needle.len()..];
        if needle == "<details" {
            if after.is_empty() || after.starts_with(['>', ' ', '\t', '/']) {
                count += 1;
            }
        } else {
            count += 1;
        }
        rest = after;
    }
    count
}

fn extract_details_summary(slice: &[(usize, &str)]) -> Option<String> {
    let mut capturing = false;
    let mut raw = String::new();
    for &(_, line) in slice {
        let low = line.to_ascii_lowercase();
        if !capturing {
            if let Some(open_pos) = low.find("<summary")
                && let Some(gt_rel) = low[open_pos..].find('>')
            {
                let start = open_pos + gt_rel + 1;
                if let Some(close_rel) = low[start..].find("</summary>") {
                    raw.push_str(&line[start..start + close_rel]);
                    break;
                }
                raw.push_str(&line[start..]);
                raw.push(' ');
                capturing = true;
            }
        } else if let Some(close_pos) = low.find("</summary>") {
            raw.push_str(&line[..close_pos]);
            break;
        } else {
            raw.push_str(line);
            raw.push(' ');
        }
    }
    let no_tags = HTML_TAG_RE.replace_all(&raw, " ");
    let cleaned = collapse_single_spaces(&no_tags);
    if cleaned.is_empty() {
        return None;
    }
    let clipped = clip(&cleaned, 60).trim_end();
    if clipped.len() < cleaned.len() {
        Some(format!("{clipped}..."))
    } else {
        Some(clipped.to_owned())
    }
}

fn fence_marker(trimmed: &str) -> Option<(char, usize)> {
    let first = trimmed.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let len = trimmed.chars().take_while(|&c| c == first).count();
    (len >= 3).then_some((first, len))
}

fn fold_markdown_lines(items: &[(usize, &str)]) -> (Vec<FoldedEntry>, bool) {
    let mut out: Vec<FoldedEntry> = Vec::new();
    let mut did_fold = false;
    let mut in_fence: Option<(char, usize)> = None;
    let mut i = 0usize;

    let push_blank_if_needed = |out: &mut Vec<FoldedEntry>, line_no: usize| {
        if out.last().is_some_and(|e| !e.text.is_empty()) {
            out.push(FoldedEntry {
                first_line: line_no,
                last_line: line_no,
                text: String::new(),
            });
        }
    };

    while i < items.len() {
        let (line_no, raw_line) = items[i];
        let trimmed = raw_line.trim();

        if let Some((fch, flen)) = in_fence {
            out.push(FoldedEntry {
                first_line: line_no,
                last_line: line_no,
                text: raw_line.trim_end().to_owned(),
            });
            if let Some((c, len)) = fence_marker(trimmed)
                && c == fch
                && len >= flen
                && trimmed.chars().skip(len).all(char::is_whitespace)
            {
                in_fence = None;
            }
            i += 1;
            continue;
        }

        if let Some(fence) = fence_marker(trimmed) {
            in_fence = Some(fence);
            out.push(FoldedEntry {
                first_line: line_no,
                last_line: line_no,
                text: raw_line.trim_end().to_owned(),
            });
            i += 1;
            continue;
        }

        if trimmed.is_empty() {
            push_blank_if_needed(&mut out, line_no);
            i += 1;
            continue;
        }

        // 1. Collapsible `<details>...</details>` blocks (supports nested `<details>`).
        let low = trimmed.to_ascii_lowercase();
        if low.starts_with("<details>") || low.starts_with("<details ") {
            let mut depth = 0isize;
            let mut end = None;
            for (j, &(_, candidate)) in items.iter().enumerate().skip(i) {
                let clow = candidate.to_ascii_lowercase();
                depth += count_tag_occurrences(&clow, "<details") as isize;
                depth -= count_tag_occurrences(&clow, "</details>") as isize;
                if depth <= 0 {
                    end = Some(j);
                    break;
                }
            }
            if let Some(end_idx) = end {
                let first_no = items[i].0;
                let last_no = items[end_idx].0;
                let count = end_idx - i + 1;
                let raw_bytes: usize = items[i..=end_idx].iter().map(|(_, s)| s.len() + 1).sum();
                let summary = extract_details_summary(&items[i..=end_idx]);
                let unit = if count == 1 { "line" } else { "lines" };
                let folded = match summary {
                    Some(s) => format!(
                        "[folded <details>: \"{s}\" ({count} {unit}) {}]",
                        stdout_tag(first_no, last_no)
                    ),
                    None => format!(
                        "[folded <details> ({count} {unit}) {}]",
                        stdout_tag(first_no, last_no)
                    ),
                };
                if end_idx > i || folded.len() < raw_bytes {
                    out.push(FoldedEntry {
                        first_line: first_no,
                        last_line: last_no,
                        text: folded,
                    });
                    did_fold = true;
                    i = end_idx + 1;
                    continue;
                }
            }
        }

        // 2. HTML comments `<!-- ... -->` (single-line or multi-line; merges adjacent comment blocks).
        if trimmed.starts_with("<!--") {
            let start_i = i;
            let mut end_i = None;
            let mut cursor = i;
            let mut comment_lines = 0usize;
            while cursor < items.len() {
                let cur_trim = items[cursor].1.trim();
                if cur_trim.is_empty() {
                    // Look ahead to see if another HTML comment follows immediately.
                    let mut next = cursor + 1;
                    while next < items.len() && items[next].1.trim().is_empty() {
                        next += 1;
                    }
                    if next < items.len() && items[next].1.trim().starts_with("<!--") {
                        cursor = next;
                        continue;
                    }
                    break;
                }
                if !cur_trim.starts_with("<!--") {
                    break;
                }
                let mut found_close = None;
                for (j, &(_, cand)) in items.iter().enumerate().skip(cursor) {
                    let ct = cand.trim();
                    if let Some(close_pos) = ct.rfind("-->") {
                        if ct[close_pos + 3..].trim().is_empty() {
                            found_close = Some(j);
                        }
                        break;
                    }
                }
                let Some(close_idx) = found_close else {
                    break;
                };
                comment_lines += close_idx - cursor + 1;
                end_i = Some(close_idx);
                cursor = close_idx + 1;
            }
            if let Some(end_idx) = end_i {
                let first_no = items[start_i].0;
                let last_no = items[end_idx].0;
                let raw_bytes: usize = items[start_i..=end_idx]
                    .iter()
                    .map(|(_, s)| s.len() + 1)
                    .sum();
                let unit = if comment_lines == 1 { "line" } else { "lines" };
                let folded = format!(
                    "[folded HTML comment ({comment_lines} {unit}) {}]",
                    stdout_tag(first_no, last_no)
                );
                if comment_lines >= 2 || folded.len() < raw_bytes {
                    out.push(FoldedEntry {
                        first_line: first_no,
                        last_line: last_no,
                        text: folded,
                    });
                    did_fold = true;
                    i = end_idx + 1;
                    continue;
                }
            }
        }

        // 3. Markdown badge / image shield walls.
        if is_badge_or_image_line(trimmed) {
            let start_i = i;
            let mut last_badge_i = i;
            let mut badge_count = 1usize;
            let mut j = i + 1;
            while j < items.len() {
                let jt = items[j].1.trim();
                if jt.is_empty() {
                    j += 1;
                    continue;
                }
                if is_badge_or_image_line(jt) {
                    last_badge_i = j;
                    badge_count += 1;
                    j += 1;
                } else {
                    break;
                }
            }
            let first_no = items[start_i].0;
            let last_no = items[last_badge_i].0;
            let raw_bytes: usize = items[start_i..=last_badge_i]
                .iter()
                .map(|(_, s)| s.len() + 1)
                .sum();
            let unit = if badge_count == 1 { "line" } else { "lines" };
            let folded = format!(
                "[folded {badge_count} badge/image {unit} {}]",
                stdout_tag(first_no, last_no)
            );
            if folded.len() < raw_bytes && (badge_count >= 2 || raw_bytes > 100) {
                out.push(FoldedEntry {
                    first_line: first_no,
                    last_line: last_no,
                    text: folded,
                });
                did_fold = true;
                i = last_badge_i + 1;
                continue;
            }
        }

        // 4. Long runs of unchecked PR template checklist items (`- [ ] ...`).
        //    Checked items (`- [x]`) are NEVER folded.
        if is_unchecked_checkbox(trimmed) {
            let start_i = i;
            let base_indent = indent_of(raw_line);
            let mut last_item_i = i;
            let mut item_count = 1usize;
            let mut j = i + 1;
            while j < items.len() {
                let (_, jraw) = items[j];
                let jt = jraw.trim();
                if jt.is_empty() {
                    j += 1;
                    continue;
                }
                if is_checked_checkbox(jt) {
                    break;
                }
                if is_unchecked_checkbox(jt) {
                    last_item_i = j;
                    item_count += 1;
                    j += 1;
                    continue;
                }
                // Allow indented continuation lines belonging to the current unchecked item.
                if indent_of(jraw) > base_indent
                    && !jt.starts_with('#')
                    && !jt.starts_with("```")
                    && !jt.starts_with("~~~")
                {
                    last_item_i = j;
                    j += 1;
                    continue;
                }
                break;
            }
            if item_count >= 3 {
                let first_no = items[start_i].0;
                let last_no = items[last_item_i].0;
                let raw_bytes: usize = items[start_i..=last_item_i]
                    .iter()
                    .map(|(_, s)| s.len() + 1)
                    .sum();
                let folded = format!(
                    "[folded {item_count} unchecked checklist items {}]",
                    stdout_tag(first_no, last_no)
                );
                if folded.len() < raw_bytes {
                    out.push(FoldedEntry {
                        first_line: first_no,
                        last_line: last_no,
                        text: folded,
                    });
                    did_fold = true;
                    i = last_item_i + 1;
                    continue;
                }
            }
        }

        out.push(FoldedEntry {
            first_line: line_no,
            last_line: line_no,
            text: raw_line.trim_end().to_owned(),
        });
        i += 1;
    }

    while out.last().is_some_and(|e| e.text.is_empty()) {
        out.pop();
    }
    (out, did_fold)
}

fn clean_bot_snippet_line(raw: &str) -> String {
    let stripped = MD_LINKED_IMG_RE.replace_all(raw, "");
    let stripped = MD_IMG_RE.replace_all(&stripped, "");
    let stripped = MD_LINK_RE.replace_all(&stripped, "$1");
    let stripped = HTML_TAG_RE.replace_all(&stripped, " ");
    let no_md = stripped
        .replace("**", "")
        .replace("__", "")
        .replace('`', "");
    let trimmed = no_md
        .trim()
        .trim_start_matches(['#', '>', '-', '*', '|', ' ', '\t'])
        .trim_end_matches(['|', ' ', '\t']);
    collapse_single_spaces(trimmed).into_owned()
}

fn is_md_table_separator(trimmed: &str) -> bool {
    trimmed.contains('-')
        && trimmed
            .chars()
            .all(|c| matches!(c, '|' | '-' | ':' | ' ' | '\t'))
}

fn extract_bot_snippet(body_lines: &[(usize, &str)]) -> Option<String> {
    let mut fallback: Option<String> = None;
    let mut in_comment = false;
    let mut details_depth = 0isize;
    let mut scanned = 0usize;

    for (idx, &(_, raw)) in body_lines.iter().enumerate() {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if in_comment {
            if trimmed.contains("-->") {
                in_comment = false;
            }
            continue;
        }
        if trimmed.starts_with("<!--") {
            if !trimmed.contains("-->") {
                in_comment = true;
            }
            continue;
        }
        let low = trimmed.to_ascii_lowercase();
        if details_depth > 0 {
            details_depth += count_tag_occurrences(&low, "<details") as isize;
            details_depth -= count_tag_occurrences(&low, "</details>") as isize;
            continue;
        }
        if low.starts_with("<details>") || low.starts_with("<details ") {
            details_depth = count_tag_occurrences(&low, "<details") as isize
                - count_tag_occurrences(&low, "</details>") as isize;
            continue;
        }
        if is_badge_or_image_line(trimmed)
            || is_divider_line(trimmed)
            || is_md_table_separator(trimmed)
            || (trimmed.contains('|')
                && body_lines
                    .get(idx + 1)
                    .is_some_and(|(_, next)| is_md_table_separator(next.trim())))
        {
            continue;
        }
        scanned += 1;
        if scanned > 40 {
            break;
        }
        let cleaned = clean_bot_snippet_line(trimmed);
        if cleaned.len() < 4 {
            continue;
        }
        let clow = cleaned.to_ascii_lowercase();
        let high_signal = clow.contains("fail")
            || clow.contains("error")
            || clow.contains("blocked")
            || clow.contains("vulnerab")
            || clow.contains("coverage")
            || clow.contains("deploy")
            || clow.contains("preview")
            || clow.contains("ready")
            || clow.contains("passed")
            || clow.contains("status")
            || clow.contains("quality gate")
            || clow.contains("warning");
        if high_signal {
            let clipped = clip(&cleaned, 72).trim_end();
            return Some(if clipped.len() < cleaned.len() {
                format!("{clipped}...")
            } else {
                clipped.to_owned()
            });
        }
        if fallback.is_none() {
            let clipped = clip(&cleaned, 72).trim_end();
            fallback = Some(if clipped.len() < cleaned.len() {
                format!("{clipped}...")
            } else {
                clipped.to_owned()
            });
        }
    }
    fallback
}

/// Checks whether `lines[idx..]` starts a `gh`/`glab` non-TTY comment metadata block:
/// `author: ...`, optional `association:`/`edited:`/`status:`/... lines, then `--`.
/// Returns `(author, optional_status, body_start_idx)`.
fn parse_non_tty_comment_header(
    lines: &[Cow<'_, str>],
    idx: usize,
) -> Option<(String, Option<String>, usize)> {
    let (k, v) = parse_kv_line(lines.get(idx)?.as_ref())?;
    if !k.eq_ignore_ascii_case("author") || v.is_empty() {
        return None;
    }
    let author = v.trim_start_matches('@').to_owned();
    let mut status: Option<String> = None;
    let mut j = idx + 1;
    let max_j = (idx + 12).min(lines.len());
    while j < max_j {
        let t = lines[j].trim();
        if t == "--" {
            return Some((author, status, j + 1));
        }
        let (mk, mv) = parse_kv_line(lines[j].as_ref())?;
        if !is_comment_meta_key(mk) {
            return None;
        }
        if mk.eq_ignore_ascii_case("status") && !mv.is_empty() && !mv.eq_ignore_ascii_case("none") {
            status = Some(mv.to_owned());
        }
        j += 1;
    }
    None
}

fn split_non_tty_body_and_comments<'a>(
    lines: &'a [Cow<'a, str>],
    start: usize,
) -> (Vec<(usize, &'a str)>, Vec<ForgeComment<'a>>) {
    let mut body: Vec<(usize, &'a str)> = Vec::new();
    let mut comments: Vec<ForgeComment<'a>> = Vec::new();
    let mut i = start;

    while i < lines.len() {
        // Check for `--` followed by a comment header block, or a direct comment header block.
        let mut header_start = None;
        if lines[i].trim() == "--" {
            let mut next = i + 1;
            while next < lines.len() && lines[next].trim().is_empty() {
                next += 1;
            }
            if parse_non_tty_comment_header(lines, next).is_some() {
                header_start = Some(next);
            }
        } else if parse_non_tty_comment_header(lines, i).is_some() {
            header_start = Some(i);
        }

        if let Some(hstart) = header_start
            && let Some((author, status, body_start)) = parse_non_tty_comment_header(lines, hstart)
        {
            let mut cbody: Vec<(usize, &'a str)> = Vec::new();
            let mut j = body_start;
            while j < lines.len() {
                if lines[j].trim() == "--" {
                    let mut next = j + 1;
                    while next < lines.len() && lines[next].trim().is_empty() {
                        next += 1;
                    }
                    if parse_non_tty_comment_header(lines, next).is_some() {
                        break;
                    }
                } else if parse_non_tty_comment_header(lines, j).is_some() {
                    break;
                }
                cbody.push((j + 1, lines[j].as_ref()));
                j += 1;
            }
            while cbody.last().is_some_and(|(_, s)| s.trim().is_empty()) {
                cbody.pop();
            }
            let first_line = hstart + 1;
            let last_line = cbody.last().map_or(body_start, |(ln, _)| *ln);
            let header_display = match status {
                Some(st) => format!("{author} ({st})"),
                None => author.clone(),
            };
            comments.push(ForgeComment {
                author,
                header_display,
                first_line,
                last_line,
                body_lines: cbody,
            });
            i = j;
            continue;
        }

        body.push((i + 1, lines[i].as_ref()));
        i += 1;
    }

    while body.last().is_some_and(|(_, s)| s.trim().is_empty()) {
        body.pop();
    }
    (body, comments)
}

struct TtyForgeSections<'a> {
    header: Vec<String>,
    body: Vec<(usize, &'a str)>,
    comments: Vec<ForgeComment<'a>>,
    footer: Vec<String>,
}

fn split_tty_sections<'a>(lines: &'a [Cow<'a, str>]) -> Option<TtyForgeSections<'a>> {
    let mut recognized = false;
    for line in lines.iter().take(15) {
        let t = line.trim();
        if (t.contains(" • ") || t.contains(" · "))
            && (t.contains("Open")
                || t.contains("open")
                || t.contains("Closed")
                || t.contains("closed")
                || t.contains("Merged")
                || t.contains("merged")
                || t.contains("Draft")
                || t.contains("draft")
                || t.contains("wants to merge")
                || t.contains("opened "))
        {
            recognized = true;
            break;
        }
    }
    if !recognized {
        recognized = lines.iter().any(|l| is_forge_footer_line(l.trim()));
    }
    if !recognized {
        return None;
    }

    // Collect trailing footer lines (`View this ...` and glab trailing metadata block).
    let mut end_idx = lines.len();
    let mut footer_rev: Vec<String> = Vec::new();
    while end_idx > 0 {
        let t = lines[end_idx - 1].trim();
        if t.is_empty() {
            end_idx -= 1;
            continue;
        }
        if is_forge_footer_line(t)
            || (!footer_rev.is_empty()
                && (parse_kv_line(t).is_some_and(|(k, _)| is_forge_meta_key(k))
                    || (t.contains(" • ") && t.contains("comment"))))
        {
            footer_rev.push(t.to_owned());
            end_idx -= 1;
        } else {
            break;
        }
    }
    footer_rev.reverse();

    // Collect top metadata header block until first blank line (or body start).
    let mut header: Vec<String> = Vec::new();
    let mut idx = 0usize;
    while idx < end_idx && lines[idx].trim().is_empty() {
        idx += 1;
    }
    let mut saw_header_lines = 0usize;
    while idx < end_idx {
        let t = lines[idx].trim();
        if t.is_empty() {
            idx += 1;
            break;
        }
        if saw_header_lines >= 2
            && (t.starts_with('#')
                || t.starts_with("<!--")
                || t.to_ascii_lowercase().starts_with("<details")
                || is_badge_or_image_line(t)
                || is_unchecked_checkbox(t)
                || parse_tty_comment_header(t).is_some())
        {
            break;
        }
        header.push(t.to_owned());
        saw_header_lines += 1;
        idx += 1;
        if saw_header_lines >= 12 {
            break;
        }
    }

    if header.is_empty() {
        return None;
    }

    // Split middle region into body + TTY comments.
    let mut body: Vec<(usize, &'a str)> = Vec::new();
    let mut comments: Vec<ForgeComment<'a>> = Vec::new();
    let mut cur_comment: Option<ForgeComment<'a>> = None;
    let mut in_fence: Option<(char, usize)> = None;

    for (k, cow) in lines.iter().enumerate().take(end_idx).skip(idx) {
        let line_no = k + 1;
        let raw = cow.as_ref();
        let t = raw.trim();

        if let Some((fch, flen)) = in_fence {
            if let Some(c) = cur_comment.as_mut() {
                c.body_lines.push((line_no, raw));
                c.last_line = line_no;
            } else {
                body.push((line_no, raw));
            }
            if let Some((c, len)) = fence_marker(t)
                && c == fch
                && len >= flen
                && t.chars().skip(len).all(char::is_whitespace)
            {
                in_fence = None;
            }
            continue;
        }
        if let Some(fence) = fence_marker(t) {
            in_fence = Some(fence);
            if let Some(c) = cur_comment.as_mut() {
                c.body_lines.push((line_no, raw));
                c.last_line = line_no;
            } else {
                body.push((line_no, raw));
            }
            continue;
        }

        if let Some((author, display)) = parse_tty_comment_header(raw) {
            if let Some(mut prev) = cur_comment.take() {
                while prev.body_lines.last().is_some_and(|(_, s)| {
                    let st = s.trim();
                    st.is_empty() || is_divider_line(st)
                }) {
                    prev.body_lines.pop();
                }
                prev.last_line = prev
                    .body_lines
                    .last()
                    .map_or(prev.first_line, |(ln, _)| *ln);
                comments.push(prev);
            } else {
                // Trim trailing section divider / "Comments:" label before the first comment.
                while body.last().is_some_and(|(_, s)| {
                    let st = s.trim();
                    st.is_empty()
                        || is_divider_line(st)
                        || st.eq_ignore_ascii_case("comments:")
                        || st.eq_ignore_ascii_case("comments/notes:")
                }) {
                    body.pop();
                }
            }
            cur_comment = Some(ForgeComment {
                author,
                header_display: display,
                first_line: line_no,
                last_line: line_no,
                body_lines: Vec::new(),
            });
            continue;
        }

        if let Some(c) = cur_comment.as_mut() {
            c.body_lines.push((line_no, raw));
            c.last_line = line_no;
        } else {
            body.push((line_no, raw));
        }
    }

    if let Some(mut prev) = cur_comment.take() {
        while prev.body_lines.last().is_some_and(|(_, s)| {
            let st = s.trim();
            st.is_empty() || is_divider_line(st)
        }) {
            prev.body_lines.pop();
        }
        prev.last_line = prev
            .body_lines
            .last()
            .map_or(prev.first_line, |(ln, _)| *ln);
        comments.push(prev);
    }
    while body.last().is_some_and(|(_, s)| s.trim().is_empty()) {
        body.pop();
    }
    Some(TtyForgeSections {
        header,
        body,
        comments,
        footer: footer_rev,
    })
}

fn fit_forge_lines(body: &str, max_bytes: usize, first: usize, last: usize) -> String {
    fit_lines_with_footer(body, max_bytes, "full view", first, last)
}

fn format_forge_view(
    lines: &[Cow<'_, str>],
    raw_len: usize,
    _label: &str,
    max_bytes: usize,
) -> Option<String> {
    let first_non_empty = lines.iter().map(|l| l.trim()).find(|l| !l.is_empty())?;
    // Refuse JSON / machine-structured output.
    if first_non_empty.starts_with('{') || first_non_empty.starts_with('[') {
        return None;
    }

    // Try Format A: non-TTY `key:\tvalue` header + `--` separator.
    let mut header: Vec<String> = Vec::new();
    let mut body: Vec<(usize, &str)> = Vec::new();
    let mut comments: Vec<ForgeComment<'_>> = Vec::new();
    let mut footer: Vec<String> = Vec::new();
    let mut did_fold = false;

    let sep_idx = lines.iter().take(35).position(|l| l.trim() == "--");
    let mut parsed_non_tty = false;
    if let Some(sep) = sep_idx {
        let mut saw_title = false;
        let mut meta_count = 0usize;
        let mut all_valid = true;
        let mut temp_header = Vec::new();
        for line in &lines[..sep] {
            if line.trim().is_empty() {
                continue;
            }
            if let Some((k, v)) = parse_kv_line(line.as_ref())
                && is_forge_meta_key(k)
            {
                if k.eq_ignore_ascii_case("title") {
                    saw_title = true;
                }
                meta_count += 1;
                if !v.is_empty() {
                    temp_header.push(format!("{k}: {v}"));
                } else {
                    did_fold = true;
                }
            } else {
                all_valid = false;
                break;
            }
        }
        if all_valid && saw_title && meta_count >= 2 {
            header = temp_header;
            let (b, c) = split_non_tty_body_and_comments(lines, sep + 1);
            body = b;
            comments = c;
            parsed_non_tty = true;
        }
    }

    if !parsed_non_tty {
        let sections = split_tty_sections(lines)?;
        header = sections.header;
        body = sections.body;
        comments = sections.comments;
        footer = sections.footer;
    }

    let (folded_body, body_folded) = fold_markdown_lines(&body);
    did_fold |= body_folded;

    // Render comments: collapse bot comments to 1 summary line with `[stdout:A-B]`,
    // keep human review comments intact (folding only inner boilerplate).
    struct RenderedComment {
        first_line: usize,
        last_line: usize,
        is_bot: bool,
        text: String,
    }
    let mut rendered_comments: Vec<RenderedComment> = Vec::new();
    for comment in &comments {
        if is_bot_author(&comment.author) {
            let line_count = comment.last_line.saturating_sub(comment.first_line) + 1;
            let unit = if line_count == 1 { "line" } else { "lines" };
            let tag = stdout_tag(comment.first_line, comment.last_line);
            let line = match extract_bot_snippet(&comment.body_lines) {
                Some(snippet) => {
                    format!(
                        "- bot: {} — {snippet} ({line_count} {unit}) {tag}",
                        comment.author
                    )
                }
                None => format!("- bot: {} ({line_count} {unit}) {tag}", comment.author),
            };
            rendered_comments.push(RenderedComment {
                first_line: comment.first_line,
                last_line: comment.last_line,
                is_bot: true,
                text: line,
            });
            did_fold = true;
        } else {
            let (c_entries, c_folded) = fold_markdown_lines(&comment.body_lines);
            did_fold |= c_folded;
            let mut block = String::new();
            let _ = writeln!(block, "{}", comment.header_display);
            for entry in &c_entries {
                if entry.text.is_empty() {
                    block.push('\n');
                } else {
                    let _ = writeln!(block, "  {}", entry.text);
                }
            }
            rendered_comments.push(RenderedComment {
                first_line: comment.first_line,
                last_line: comment.last_line,
                is_bot: false,
                text: block.trim_end_matches('\n').to_owned(),
            });
        }
    }

    let mut header_block = String::new();
    for line in &header {
        let _ = writeln!(header_block, "{line}");
    }

    let mut footer_block = String::new();
    for line in &footer {
        let _ = writeln!(footer_block, "{line}");
    }

    let mut body_block = String::new();
    if !folded_body.is_empty() {
        body_block.push_str("--\n");
        for entry in &folded_body {
            let _ = writeln!(body_block, "{}", entry.text);
        }
    }

    let mut comments_block = String::new();
    if !rendered_comments.is_empty() {
        comments_block.push_str("-- Comments --\n");
        for rc in &rendered_comments {
            let _ = writeln!(comments_block, "{}", rc.text);
        }
    }

    let mut full = String::with_capacity(
        header_block.len() + body_block.len() + comments_block.len() + footer_block.len(),
    );
    full.push_str(&header_block);
    full.push_str(&body_block);
    full.push_str(&comments_block);
    full.push_str(&footer_block);

    if full.len() <= max_bytes {
        if did_fold || raw_len > max_bytes || full.len() * 10 <= raw_len * 9 {
            return Some(full);
        }
        return None;
    }

    // Over budget: preserve header, footer, and human review comments first,
    // then fit as much body + bot comment summaries as budget allows with exact `[stdout:A-B]`.
    let fixed_len = header_block.len() + footer_block.len();
    if fixed_len >= max_bytes {
        let trimmed = fit_forge_lines(&full, max_bytes, 1, lines.len());
        return (trimmed.len() <= max_bytes).then_some(trimmed);
    }

    let mut kept_comments = String::new();
    let mut omitted_comments_first = usize::MAX;
    let mut omitted_comments_last = 0usize;
    let mut omitted_comments_count = 0usize;
    let comment_budget = (max_bytes - fixed_len) * 2 / 3;

    if !rendered_comments.is_empty() {
        kept_comments.push_str("-- Comments --\n");
        // Prioritize human comments before bot summaries if comments overflow.
        let mut keep_flags = vec![false; rendered_comments.len()];
        let mut used = kept_comments.len();
        let reserve = 64usize;
        for pass_bot in [false, true] {
            for (idx, rc) in rendered_comments.iter().enumerate() {
                if rc.is_bot != pass_bot {
                    continue;
                }
                let needed = rc.text.len() + 1;
                if used + needed + reserve <= comment_budget {
                    keep_flags[idx] = true;
                    used += needed;
                }
            }
        }
        for (idx, rc) in rendered_comments.iter().enumerate() {
            if keep_flags[idx] {
                let _ = writeln!(kept_comments, "{}", rc.text);
            } else {
                omitted_comments_count += 1;
                omitted_comments_first = omitted_comments_first.min(rc.first_line);
                omitted_comments_last = omitted_comments_last.max(rc.last_line);
            }
        }
        if omitted_comments_count > 0 {
            let unit = if omitted_comments_count == 1 {
                "comment"
            } else {
                "comments"
            };
            let _ = writeln!(
                kept_comments,
                "+{omitted_comments_count} more {unit} {}",
                stdout_tag(omitted_comments_first, omitted_comments_last)
            );
        }
    }

    let body_budget = max_bytes.saturating_sub(fixed_len + kept_comments.len());
    let mut kept_body = String::new();
    if !folded_body.is_empty() && body_budget > 48 {
        kept_body.push_str("--\n");
        let reserve = 56usize;
        let mut cut_idx = folded_body.len();
        for (idx, entry) in folded_body.iter().enumerate() {
            let needed = entry.text.len() + 1;
            if kept_body.len() + needed + reserve <= body_budget {
                let _ = writeln!(kept_body, "{}", entry.text);
            } else {
                cut_idx = idx;
                break;
            }
        }
        if cut_idx < folded_body.len() {
            let first_omitted = folded_body[cut_idx].first_line;
            let last_omitted = folded_body.last().map_or(first_omitted, |e| e.last_line);
            let _ = writeln!(
                kept_body,
                "... [truncated body {}]",
                stdout_tag(first_omitted, last_omitted)
            );
        }
    } else if !folded_body.is_empty() {
        let first_omitted = folded_body.first().map_or(1, |e| e.first_line);
        let last_omitted = folded_body.last().map_or(first_omitted, |e| e.last_line);
        let note = format!(
            "--\n... [truncated body {}]\n",
            stdout_tag(first_omitted, last_omitted)
        );
        if note.len() <= body_budget {
            kept_body.push_str(&note);
        }
    }

    let mut out = String::with_capacity(
        header_block.len() + kept_body.len() + kept_comments.len() + footer_block.len(),
    );
    out.push_str(&header_block);
    out.push_str(&kept_body);
    out.push_str(&kept_comments);
    out.push_str(&footer_block);

    if out.len() > max_bytes {
        out = fit_forge_lines(&out, max_bytes, 1, lines.len());
    }
    (out.len() <= max_bytes).then_some(out)
}

// ===========================================================================
// 3. Security audits (npm / pnpm / yarn / cargo audit)
// ===========================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Severity {
    Critical,
    High,
    Moderate,
    Low,
    Info,
    Warning,
}

impl Severity {
    /// Strict match for a standalone severity cell (e.g. box-art left column),
    /// avoiding false positives on field labels such as `"More info"`.
    fn parse_exact(raw: &str) -> Option<Self> {
        let t = raw.trim();
        if t.eq_ignore_ascii_case("critical") {
            Some(Self::Critical)
        } else if t.eq_ignore_ascii_case("high") {
            Some(Self::High)
        } else if t.eq_ignore_ascii_case("moderate") || t.eq_ignore_ascii_case("medium") {
            Some(Self::Moderate)
        } else if t.eq_ignore_ascii_case("low") {
            Some(Self::Low)
        } else if t.eq_ignore_ascii_case("info") {
            Some(Self::Info)
        } else {
            None
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        let t = raw.trim();
        if let Some(exact) = Self::parse_exact(t) {
            return Some(exact);
        }
        if contains_ascii_ci_str(t, "critical") {
            Some(Self::Critical)
        } else if contains_ascii_ci_str(t, "high") {
            Some(Self::High)
        } else if contains_ascii_ci_str(t, "moderate") || contains_ascii_ci_str(t, "medium") {
            Some(Self::Moderate)
        } else if contains_ascii_ci_str(t, "low") {
            Some(Self::Low)
        } else if any_contains_ascii_ci(t, &["warn", "unmaintained", "yanked", "unsound"]) {
            Some(Self::Warning)
        } else if let Some(score) = t
            .split_whitespace()
            .next()
            .and_then(|tok| tok.parse::<f32>().ok())
            && score.is_finite()
            && score > 0.0
        {
            if score >= 9.0 {
                Some(Self::Critical)
            } else if score >= 7.0 {
                Some(Self::High)
            } else if score >= 4.0 {
                Some(Self::Moderate)
            } else {
                Some(Self::Low)
            }
        } else {
            None
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Critical => "critical",
            Self::High => "high",
            Self::Moderate => "moderate",
            Self::Low => "low",
            Self::Info => "info",
            Self::Warning => "warning",
        }
    }
}

#[derive(Clone, Debug)]
struct Advisory {
    severity: Severity,
    severity_tag: String,
    package: String,
    id: String,
    title: String,
    patched: String,
    first_line: usize,
    last_line: usize,
}

static ADVISORY_ID_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\b(GHSA-[a-z0-9]{4}-[a-z0-9]{4}-[a-z0-9]{4}|CVE-\d{4}-\d{4,}|RUSTSEC-\d{4}-\d{4}|PYSEC-\d{4}-\d+|OSV-\d{4}-\d+|OSVDB-\d+)\b",
    )
    .unwrap()
});

fn extract_advisory_id(text: &str) -> Option<&str> {
    ADVISORY_ID_RE.find(text).map(|m| m.as_str())
}

fn format_security_audit(lines: &[Cow<'_, str>], label: &str, max_bytes: usize) -> Option<String> {
    let (advisories, summary_tail) = match label {
        "cargo audit" => parse_cargo_audit(lines),
        "pip-audit" => parse_pip_audit(lines),
        "bundle-audit" => parse_bundle_audit(lines),
        _ => {
            let box_parsed = parse_box_audit(lines);
            if !box_parsed.0.is_empty() {
                box_parsed
            } else {
                parse_npm_v7_audit(lines)
            }
        }
    };

    if advisories.is_empty() {
        return None;
    }

    // Deduplicate identical advisories appearing across multiple dependency paths.
    #[derive(PartialEq, Eq, PartialOrd, Ord)]
    struct GroupKey {
        severity: Severity,
        package: String,
        id: String,
        title: String,
        patched: String,
        severity_tag: String,
    }

    struct Grouped {
        count: usize,
        first_line: usize,
        last_line: usize,
    }

    let mut groups: BTreeMap<GroupKey, Grouped> = BTreeMap::new();
    for adv in advisories {
        let key = GroupKey {
            severity: adv.severity,
            package: adv.package,
            id: adv.id,
            title: adv.title,
            patched: adv.patched,
            severity_tag: adv.severity_tag,
        };
        groups
            .entry(key)
            .and_modify(|g| {
                g.count += 1;
                g.first_line = g.first_line.min(adv.first_line);
                g.last_line = g.last_line.max(adv.last_line);
            })
            .or_insert(Grouped {
                count: 1,
                first_line: adv.first_line,
                last_line: adv.last_line,
            });
    }

    let mut counts = [0usize; 6];
    let mut total_occurrences = 0usize;
    for (k, g) in &groups {
        counts[k.severity as usize] += 1;
        total_occurrences += g.count;
    }
    let breakdown: Vec<String> = [
        (Severity::Critical, counts[0]),
        (Severity::High, counts[1]),
        (Severity::Moderate, counts[2]),
        (Severity::Low, counts[3]),
        (Severity::Info, counts[4]),
        (Severity::Warning, counts[5]),
    ]
    .into_iter()
    .filter(|(_, c)| *c > 0)
    .map(|(s, c)| format!("{c} {}", s.label()))
    .collect();

    let mut out = String::with_capacity(max_bytes.min(groups.len().saturating_mul(128) + 256));
    let distinct = groups.len();
    if total_occurrences > distinct {
        let _ = writeln!(
            out,
            "{label}: {distinct} distinct advisories across {total_occurrences} paths ({})",
            breakdown.join(", ")
        );
    } else {
        let _ = writeln!(
            out,
            "{label}: {distinct} {} ({})",
            if distinct == 1 {
                "advisory"
            } else {
                "advisories"
            },
            breakdown.join(", ")
        );
    }

    let mut footer = String::with_capacity(summary_tail.len() * 48);
    for s in &summary_tail {
        footer.push_str(s);
        footer.push('\n');
    }
    let reserve = footer.len() + 72;

    let mut kept = 0usize;
    let mut omitted_count = 0usize;
    let mut omitted_first = usize::MAX;
    let mut omitted_last = 0usize;
    let mut omitted_has_high_or_crit = false;
    let mut line_buf = String::with_capacity(192);
    let total_groups = groups.len();

    for (idx, (k, g)) in groups.into_iter().enumerate() {
        if omitted_count > 0 {
            omitted_count += 1;
            omitted_first = omitted_first.min(g.first_line);
            omitted_last = omitted_last.max(g.last_line);
            if matches!(k.severity, Severity::Critical | Severity::High) {
                omitted_has_high_or_crit = true;
            }
            continue;
        }
        line_buf.clear();
        let _ = write!(line_buf, "[{}] {}", k.severity_tag, k.package);
        if !k.id.is_empty() {
            let _ = write!(line_buf, " ({})", k.id);
        }
        if !k.title.is_empty() {
            let _ = write!(line_buf, ": {}", clip(&k.title, 120));
        }
        if !k.patched.is_empty() {
            let _ = write!(line_buf, " · fix: {}", clip(&k.patched, 64));
        }
        if g.count > 1 {
            let _ = write!(line_buf, " (×{} paths)", g.count);
        }
        let _ = writeln!(line_buf, " {}", stdout_tag(g.first_line, g.last_line));

        // When this is the final group, no folding note is needed so only reserve `footer.len()`.
        let needed_reserve = if idx + 1 == total_groups {
            footer.len()
        } else {
            reserve
        };
        if out.len() + line_buf.len() + needed_reserve <= max_bytes {
            out.push_str(&line_buf);
            kept += 1;
        } else {
            omitted_count = 1;
            omitted_first = g.first_line;
            omitted_last = g.last_line;
            if matches!(k.severity, Severity::Critical | Severity::High) {
                omitted_has_high_or_crit = true;
            }
        }
    }
    if omitted_count > 0 {
        let kind_label = if omitted_has_high_or_crit {
            "more advisories"
        } else {
            "lower-severity advisories"
        };
        let _ = writeln!(
            out,
            "+{omitted_count} {kind_label} {}",
            stdout_tag(omitted_first, omitted_last)
        );
    }
    if out.len() + footer.len() <= max_bytes {
        out.push_str(&footer);
    }
    (kept > 0 && out.len() <= max_bytes).then_some(out)
}

fn parse_box_row(line: &str) -> Option<(&str, &str)> {
    let trimmed = line.trim();
    let sep = if trimmed.starts_with('│') && trimmed.ends_with('│') {
        '│'
    } else if trimmed.starts_with('|') && trimmed.ends_with('|') {
        '|'
    } else {
        return None;
    };
    let inner = trimmed.strip_prefix(sep)?.strip_suffix(sep)?;
    let (left, right) = inner.split_once(sep)?;
    Some((left.trim(), right.trim()))
}

fn is_box_border(line: &str) -> bool {
    let trimmed = line.trim();
    !trimmed.is_empty()
        && (trimmed.starts_with(['┌', '├', '└'])
            || (trimmed.starts_with('+') && trimmed.ends_with('+') && trimmed.contains("---")))
}

#[derive(Default)]
struct AuditBox {
    in_box: bool,
    first_line: usize,
    last_line: usize,
    severity: Option<Severity>,
    title: String,
    package: String,
    patched: String,
    id: String,
    last_field: &'static str,
}

impl AuditBox {
    fn flush(&mut self, advisories: &mut Vec<Advisory>, end_line: usize) {
        if let Some(s) = self.severity.take()
            && !self.package.is_empty()
        {
            advisories.push(Advisory {
                severity: s,
                severity_tag: s.label().to_owned(),
                package: std::mem::take(&mut self.package),
                id: std::mem::take(&mut self.id),
                title: std::mem::take(&mut self.title),
                patched: std::mem::take(&mut self.patched),
                first_line: self.first_line,
                last_line: end_line,
            });
        }
        self.in_box = false;
        self.title.clear();
        self.package.clear();
        self.patched.clear();
        self.id.clear();
        self.last_field = "";
    }
}

fn parse_box_audit(lines: &[Cow<'_, str>]) -> (Vec<Advisory>, Vec<String>) {
    let mut advisories = Vec::new();
    let mut tail = Vec::new();
    let mut b = AuditBox::default();

    for (idx, cow) in lines.iter().enumerate() {
        let line_no = idx + 1;
        let trimmed = cow.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with('┌')
            || (!b.in_box
                && trimmed.starts_with('+')
                && trimmed.ends_with('+')
                && trimmed.contains("---"))
        {
            if b.in_box {
                b.flush(&mut advisories, b.last_line);
            }
            b.in_box = true;
            b.first_line = line_no;
            b.last_line = line_no;
            continue;
        }
        if b.in_box && trimmed.starts_with('└') {
            b.last_line = line_no;
            b.flush(&mut advisories, line_no);
            continue;
        }
        if b.in_box && is_box_border(trimmed) {
            b.last_line = line_no;
            continue;
        }
        if let Some((left, right)) = parse_box_row(trimmed) {
            // Back-to-back ASCII `+---+` boxes share the same border character for
            // top/middle/bottom; start a new box when a fresh severity row arrives
            // after `Package` was already seen.
            if b.in_box
                && b.severity.is_some()
                && !b.package.is_empty()
                && Severity::parse_exact(left).is_some()
            {
                let prev_end = line_no.saturating_sub(2).max(b.first_line);
                b.flush(&mut advisories, prev_end);
                b.in_box = true;
                b.first_line = line_no.saturating_sub(1).max(1);
            }
            if !b.in_box {
                b.in_box = true;
                b.first_line = line_no;
            }
            b.last_line = line_no;
            if b.severity.is_none()
                && let Some(sev) = Severity::parse_exact(left)
            {
                b.severity = Some(sev);
                b.title = right.to_owned();
                b.last_field = "title";
                if let Some(found) = extract_advisory_id(right) {
                    b.id = found.to_owned();
                }
                continue;
            }
            match left {
                "Package" => {
                    b.package = right.to_owned();
                    b.last_field = "package";
                }
                "Patched in" | "Patched versions" => {
                    b.patched = right.to_owned();
                    b.last_field = "patched";
                }
                "More info" => {
                    if let Some(found) = extract_advisory_id(right) {
                        b.id = found.to_owned();
                    } else if b.id.is_empty() && !right.is_empty() {
                        b.id = right.to_owned();
                    }
                    b.last_field = "more_info";
                }
                "" => match b.last_field {
                    "title" if !right.is_empty() => {
                        b.title.push(' ');
                        b.title.push_str(right);
                    }
                    "patched" if !right.is_empty() => {
                        b.patched.push(' ');
                        b.patched.push_str(right);
                    }
                    "more_info" if b.id.is_empty() => {
                        if let Some(found) = extract_advisory_id(right) {
                            b.id = found.to_owned();
                        }
                    }
                    _ => {}
                },
                _ => b.last_field = "",
            }
            continue;
        }
        if b.in_box {
            b.flush(&mut advisories, b.last_line);
        }
        if trimmed.contains("vulnerabilities found")
            || trimmed.contains("vulnerability found")
            || trimmed.starts_with("found ")
        {
            tail.push(trimmed.to_owned());
        }
    }
    if b.in_box {
        b.flush(&mut advisories, b.last_line);
    }
    (advisories, tail)
}

fn parse_npm_v7_audit(lines: &[Cow<'_, str>]) -> (Vec<Advisory>, Vec<String>) {
    let mut advisories = Vec::new();
    let mut tail = Vec::new();
    let mut i = 0;

    while i < lines.len() {
        let trimmed = lines[i].trim();
        if trimmed.is_empty() || trimmed == "# npm audit report" {
            i += 1;
            continue;
        }
        if (trimmed.contains("vulnerabilities") || trimmed.contains("vulnerability"))
            && trimmed.starts_with(|c: char| c.is_ascii_digit())
        {
            tail.push(trimmed.to_owned());
            i += 1;
            continue;
        }
        // An npm v7 package block has `<pkg>  <range>` (at indent 0) followed by `Severity: <level>`.
        if indent_of(lines[i].as_ref()) == 0
            && i + 1 < lines.len()
            && let Some(sev_raw) = lines[i + 1].trim().strip_prefix("Severity:")
            && let Some(severity) = Severity::parse(sev_raw)
        {
            let first_line = i + 1;
            let pkg_header = collapse_single_spaces(trimmed).into_owned();
            let mut last_line = i + 2;
            let mut titles: Vec<(String, String)> = Vec::new();
            let mut fix = String::new();
            let mut j = i + 2;
            while j < lines.len() {
                let raw_j = lines[j].as_ref();
                let t = raw_j.trim();
                if t.is_empty() {
                    break;
                }
                last_line = j + 1;
                if let Some(id_found) = extract_advisory_id(t) {
                    let title = t.split(" - http").next().unwrap_or(t).trim().to_owned();
                    titles.push((id_found.to_owned(), title));
                } else if t.starts_with("fix available") || t.starts_with("No fix available") {
                    fix = t.to_owned();
                } else if t.starts_with("Depends on vulnerable versions of ") && titles.is_empty() {
                    titles.push((String::new(), t.to_owned()));
                }
                j += 1;
            }
            if titles.is_empty() {
                advisories.push(Advisory {
                    severity,
                    severity_tag: severity.label().to_owned(),
                    package: pkg_header,
                    id: String::new(),
                    title: String::new(),
                    patched: fix,
                    first_line,
                    last_line,
                });
            } else {
                for (adv_id, title) in titles {
                    advisories.push(Advisory {
                        severity,
                        severity_tag: severity.label().to_owned(),
                        package: pkg_header.clone(),
                        id: adv_id,
                        title,
                        patched: fix.clone(),
                        first_line,
                        last_line,
                    });
                }
            }
            i = j;
            continue;
        }
        i += 1;
    }

    (advisories, tail)
}

fn parse_cargo_audit(lines: &[Cow<'_, str>]) -> (Vec<Advisory>, Vec<String>) {
    let mut advisories = Vec::new();
    let mut tail = Vec::new();

    let mut active = false;
    let mut first_line = 0usize;
    let mut last_line = 0usize;
    let mut crate_name = String::new();
    let mut version = String::new();
    let mut id = String::new();
    let mut title = String::new();
    let mut severity: Option<Severity> = None;
    let mut warning_kind = String::new();
    let mut solution = String::new();

    let flush = |advisories: &mut Vec<Advisory>,
                 active: &mut bool,
                 first: usize,
                 last: usize,
                 crate_name: &mut String,
                 version: &mut String,
                 id: &mut String,
                 title: &mut String,
                 severity: &mut Option<Severity>,
                 warning_kind: &mut String,
                 solution: &mut String| {
        if *active && !crate_name.is_empty() {
            let pkg = if version.is_empty() {
                std::mem::take(crate_name)
            } else {
                format!("{} {}", std::mem::take(crate_name), std::mem::take(version))
            };
            let (sev, sev_tag) = if let Some(s) = severity.take() {
                (s, s.label().to_owned())
            } else if !warning_kind.is_empty() {
                (
                    Severity::Warning,
                    format!("warning:{}", std::mem::take(warning_kind)),
                )
            } else {
                // Vulnerability without explicit CVSS score: rank as High so it is never hidden.
                (Severity::High, "vulnerability".to_owned())
            };
            advisories.push(Advisory {
                severity: sev,
                severity_tag: sev_tag,
                package: pkg,
                id: std::mem::take(id),
                title: std::mem::take(title),
                patched: std::mem::take(solution),
                first_line: first,
                last_line: last,
            });
        }
        *active = false;
        crate_name.clear();
        version.clear();
        id.clear();
        title.clear();
        *severity = None;
        warning_kind.clear();
        solution.clear();
    };

    for (idx, cow) in lines.iter().enumerate() {
        let line_no = idx + 1;
        let trimmed = cow.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("Crate:") {
            flush(
                &mut advisories,
                &mut active,
                first_line,
                last_line,
                &mut crate_name,
                &mut version,
                &mut id,
                &mut title,
                &mut severity,
                &mut warning_kind,
                &mut solution,
            );
            active = true;
            first_line = line_no;
            last_line = line_no;
            crate_name = rest.trim().to_owned();
            continue;
        }
        if trimmed.starts_with("error:") || trimmed.starts_with("warning:") {
            flush(
                &mut advisories,
                &mut active,
                first_line,
                last_line,
                &mut crate_name,
                &mut version,
                &mut id,
                &mut title,
                &mut severity,
                &mut warning_kind,
                &mut solution,
            );
            tail.push(trimmed.to_owned());
            continue;
        }
        if !active {
            continue;
        }
        last_line = line_no;
        if let Some(rest) = trimmed.strip_prefix("Version:") {
            version = rest.trim().to_owned();
        } else if let Some(rest) = trimmed.strip_prefix("Title:") {
            title = rest.trim().to_owned();
        } else if let Some(rest) = trimmed.strip_prefix("ID:") {
            id = rest.trim().to_owned();
        } else if let Some(rest) = trimmed.strip_prefix("Severity:") {
            severity = Severity::parse(rest);
        } else if let Some(rest) = trimmed.strip_prefix("Warning:") {
            warning_kind = rest.trim().to_owned();
        } else if let Some(rest) = trimmed.strip_prefix("Solution:") {
            solution = rest.trim().to_owned();
        }
    }
    flush(
        &mut advisories,
        &mut active,
        first_line,
        last_line,
        &mut crate_name,
        &mut version,
        &mut id,
        &mut title,
        &mut severity,
        &mut warning_kind,
        &mut solution,
    );
    (advisories, tail)
}

fn parse_pip_audit(lines: &[Cow<'_, str>]) -> (Vec<Advisory>, Vec<String>) {
    let mut advisories: Vec<Advisory> = Vec::new();
    let mut tail: Vec<String> = Vec::new();
    let mut header: Vec<(String, usize)> = Vec::new();
    let mut in_table = false;

    let col = |hdr: &[(String, usize)], names: &[&str]| {
        hdr.iter()
            .position(|(h, _)| names.iter().any(|n| h.eq_ignore_ascii_case(n)))
    };

    for (idx, cow) in lines.iter().enumerate() {
        let line_no = idx + 1;
        let raw = cow.as_ref().trim_end();
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if (trimmed.starts_with("Found ") && trimmed.contains("vulnerabilit"))
            || trimmed.starts_with("No known vulnerabilities")
        {
            if trimmed.starts_with("Found ") {
                tail.push(trimmed.to_owned());
            }
            continue;
        }
        if trimmed.bytes().all(|b| matches!(b, b'-' | b' ' | b'\t')) {
            continue;
        }
        // Detect table headers (`Name  Version  ID  Fix Versions ...` vs trailing `Name  Skip Reason`).
        let parsed_hdr = parse_stats_header(raw);
        if let (Some(_), Some(_)) = (
            col(&parsed_hdr, &["Name"]),
            col(&parsed_hdr, &["Skip Reason"]),
        ) {
            in_table = false;
            continue;
        }
        if col(&parsed_hdr, &["Name"]).is_some()
            && col(&parsed_hdr, &["Version"]).is_some()
            && col(&parsed_hdr, &["ID"]).is_some()
        {
            header = parsed_hdr;
            in_table = true;
            continue;
        }
        if !in_table {
            continue;
        }
        let Some(name_i) = col(&header, &["Name"]) else {
            continue;
        };
        let Some(ver_i) = col(&header, &["Version"]) else {
            continue;
        };
        let Some(id_i) = col(&header, &["ID"]) else {
            continue;
        };
        let fix_i = col(&header, &["Fix Versions", "Fix Version"]);
        let alias_i = col(&header, &["Aliases", "Alias"]);
        let desc_i = col(&header, &["Description"]);
        let sev_i = col(&header, &["Severity"]);

        let slice_opt = |ci: Option<usize>| -> Option<&str> {
            let i = ci?;
            slice_stats_col(raw, &header, i)
        };
        let name = slice_opt(Some(name_i)).unwrap_or("");
        let version = slice_opt(Some(ver_i)).unwrap_or("");
        let id = slice_opt(Some(id_i)).unwrap_or("");

        // Wrapped continuation line (empty Name/Version/ID, text in Fix/Aliases/Description).
        if name.is_empty() && version.is_empty() && id.is_empty() {
            if let Some(last) = advisories.last_mut() {
                if let Some(d) = slice_opt(desc_i).filter(|s| !s.is_empty()) {
                    if !last.title.is_empty() {
                        last.title.push(' ');
                    }
                    last.title.push_str(d);
                    last.last_line = line_no;
                } else if let Some(f) = slice_opt(fix_i).filter(|s| !s.is_empty()) {
                    if !last.patched.is_empty() {
                        last.patched.push_str(", ");
                    }
                    last.patched.push_str(f);
                    last.last_line = line_no;
                }
            }
            continue;
        }

        let (name, version, id, fix, aliases, desc, sev_raw) =
            if !name.is_empty() && !version.is_empty() && !id.is_empty() {
                (
                    name,
                    version,
                    id,
                    slice_opt(fix_i).unwrap_or(""),
                    slice_opt(alias_i).unwrap_or(""),
                    slice_opt(desc_i).unwrap_or(""),
                    slice_opt(sev_i).unwrap_or(""),
                )
            } else {
                let toks: Vec<&str> = trimmed.split_whitespace().collect();
                if toks.len() < 3 {
                    continue;
                }
                let fix = if fix_i.is_some() {
                    toks.get(3).copied().unwrap_or("")
                } else {
                    ""
                };
                (toks[0], toks[1], toks[2], fix, "", "", "")
            };

        let mut combined_id = id.to_owned();
        if let Some(cve) = extract_advisory_id(aliases)
            && !combined_id.contains(cve)
        {
            combined_id.push_str(", ");
            combined_id.push_str(cve);
        }
        let (severity, severity_tag) = if let Some(s) = Severity::parse_exact(sev_raw) {
            (s, s.label().to_owned())
        } else {
            (Severity::High, "vulnerability".to_owned())
        };
        advisories.push(Advisory {
            severity,
            severity_tag,
            package: format!("{name} {version}"),
            id: combined_id,
            title: desc.to_owned(),
            patched: fix.to_owned(),
            first_line: line_no,
            last_line: line_no,
        });
    }
    (advisories, tail)
}

fn parse_bundle_audit(lines: &[Cow<'_, str>]) -> (Vec<Advisory>, Vec<String>) {
    let mut advisories: Vec<Advisory> = Vec::new();
    let mut tail: Vec<String> = Vec::new();

    let mut active = false;
    let mut first_line = 0usize;
    let mut last_line = 0usize;
    let mut name = String::new();
    let mut version = String::new();
    let mut ids: Vec<String> = Vec::new();
    let mut title = String::new();
    let mut severity: Option<Severity> = None;
    let mut solution = String::new();

    let flush = |advisories: &mut Vec<Advisory>,
                 active: &mut bool,
                 first: usize,
                 last: usize,
                 name: &mut String,
                 version: &mut String,
                 ids: &mut Vec<String>,
                 title: &mut String,
                 severity: &mut Option<Severity>,
                 solution: &mut String| {
        if *active && !name.is_empty() {
            let pkg = if version.is_empty() {
                std::mem::take(name)
            } else {
                format!("{} {}", std::mem::take(name), std::mem::take(version))
            };
            let (sev, sev_tag) = match severity.take() {
                Some(s) => (s, s.label().to_owned()),
                None => (Severity::High, "vulnerability".to_owned()),
            };
            advisories.push(Advisory {
                severity: sev,
                severity_tag: sev_tag,
                package: pkg,
                id: ids.join(", "),
                title: std::mem::take(title),
                patched: std::mem::take(solution),
                first_line: first,
                last_line: last,
            });
        }
        *active = false;
        name.clear();
        version.clear();
        ids.clear();
        title.clear();
        *severity = None;
        solution.clear();
    };

    for (idx, cow) in lines.iter().enumerate() {
        let line_no = idx + 1;
        let trimmed = cow.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("Name:") {
            flush(
                &mut advisories,
                &mut active,
                first_line,
                last_line,
                &mut name,
                &mut version,
                &mut ids,
                &mut title,
                &mut severity,
                &mut solution,
            );
            active = true;
            first_line = line_no;
            last_line = line_no;
            name = rest.trim().to_owned();
            continue;
        }
        if let Some(uri) = trimmed.strip_prefix("Insecure Source URI found:") {
            flush(
                &mut advisories,
                &mut active,
                first_line,
                last_line,
                &mut name,
                &mut version,
                &mut ids,
                &mut title,
                &mut severity,
                &mut solution,
            );
            advisories.push(Advisory {
                severity: Severity::High,
                severity_tag: "insecure-source".to_owned(),
                package: uri.trim().to_owned(),
                id: String::new(),
                title: "Insecure Source URI".to_owned(),
                patched: "use https://".to_owned(),
                first_line: line_no,
                last_line: line_no,
            });
            continue;
        }
        if trimmed == "Vulnerabilities found!" || trimmed == "Unpatched versions found!" {
            flush(
                &mut advisories,
                &mut active,
                first_line,
                last_line,
                &mut name,
                &mut version,
                &mut ids,
                &mut title,
                &mut severity,
                &mut solution,
            );
            tail.push(trimmed.to_owned());
            continue;
        }
        if !active {
            continue;
        }
        last_line = line_no;
        if let Some(rest) = trimmed.strip_prefix("Version:") {
            version = rest.trim().to_owned();
        } else if let Some(rest) = trimmed
            .strip_prefix("Advisory:")
            .or_else(|| trimmed.strip_prefix("CVE:"))
            .or_else(|| trimmed.strip_prefix("GHSA:"))
            .or_else(|| trimmed.strip_prefix("OSVDB:"))
        {
            let val = rest.trim();
            if !val.is_empty() && !ids.iter().any(|existing| existing == val) {
                ids.push(val.to_owned());
            }
        } else if let Some(rest) = trimmed.strip_prefix("Criticality:") {
            severity = Severity::parse_exact(rest);
        } else if let Some(rest) = trimmed.strip_prefix("Title:") {
            title = rest.trim().to_owned();
        } else if let Some(rest) = trimmed.strip_prefix("Solution:") {
            solution = rest.trim().to_owned();
        } else if let Some(rest) = trimmed.strip_prefix("URL:")
            && ids.is_empty()
            && let Some(found) = extract_advisory_id(rest)
        {
            ids.push(found.to_owned());
        }
    }
    flush(
        &mut advisories,
        &mut active,
        first_line,
        last_line,
        &mut name,
        &mut version,
        &mut ids,
        &mut title,
        &mut severity,
        &mut solution,
    );
    (advisories, tail)
}

// ===========================================================================
// 4. Package & state inventories
// ===========================================================================

fn is_terraform_address(line: &str) -> bool {
    if line.is_empty() || line.contains(char::is_whitespace) || !line.contains('.') {
        return false;
    }
    line.bytes().all(|b| {
        b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'_' | b'-' | b'.' | b'[' | b']' | b'"' | b'\'' | b'/' | b':'
            )
    })
}

/// Split a Terraform address into dot-separated segments outside `[...]`,
/// then build the `(module_prefix, resource_type)` group key.
fn terraform_state_group(addr: &str) -> Option<String> {
    let mut segs: Vec<&str> = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (i, b) in addr.bytes().enumerate() {
        match b {
            b'[' => depth += 1,
            b']' => depth = depth.saturating_sub(1),
            b'.' if depth == 0 => {
                segs.push(&addr[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    segs.push(&addr[start..]);
    if segs.len() < 2 {
        return None;
    }

    let mut prefix = Vec::new();
    let mut i = 0;
    while i + 1 < segs.len() && segs[i] == "module" {
        prefix.push("module");
        // Strip index `[...]` from module instances so `module.net[0].aws_subnet.a` groups cleanly.
        let mod_name = segs[i + 1].split('[').next().unwrap_or(segs[i + 1]);
        prefix.push(mod_name);
        i += 2;
    }
    if i >= segs.len() {
        return None;
    }
    if segs[i] == "data" && i + 1 < segs.len() {
        prefix.push("data");
        prefix.push(segs[i + 1]);
    } else {
        prefix.push(segs[i]);
    }
    Some(prefix.join("."))
}

fn format_terraform_state_list(
    lines: &[Cow<'_, str>],
    label: &str,
    max_bytes: usize,
) -> Option<String> {
    struct StateGroup<'a> {
        count: usize,
        first: usize,
        last: usize,
        single_addr: &'a str,
    }

    let mut groups: BTreeMap<String, StateGroup<'_>> = BTreeMap::new();
    let mut total = 0usize;

    for (idx, cow) in lines.iter().enumerate() {
        let line_no = idx + 1;
        let trimmed = cow.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !is_terraform_address(trimmed) {
            return None;
        }
        let group = terraform_state_group(trimmed)?;
        total += 1;
        groups
            .entry(group)
            .and_modify(|g| {
                g.count += 1;
                g.first = g.first.min(line_no);
                g.last = g.last.max(line_no);
            })
            .or_insert(StateGroup {
                count: 1,
                first: line_no,
                last: line_no,
                single_addr: trimmed,
            });
    }

    if total < 4 {
        return None;
    }

    let mut ranked: Vec<(String, StateGroup<'_>)> = groups.into_iter().collect();
    ranked.sort_by(|a, b| b.1.count.cmp(&a.1.count).then_with(|| a.0.cmp(&b.0)));

    let mut out = String::with_capacity(max_bytes.min(ranked.len().saturating_mul(56) + 64));
    let _ = writeln!(
        out,
        "{label}: {total} resources across {} {}",
        ranked.len(),
        if ranked.len() == 1 { "type" } else { "types" }
    );
    let reserve = 72usize;
    let mut kept = 0usize;
    let mut line_buf = String::with_capacity(96);
    for (group, info) in &ranked {
        line_buf.clear();
        if info.count == 1 {
            let _ = writeln!(
                line_buf,
                "  {} {}",
                info.single_addr,
                stdout_tag(info.first, info.last)
            );
        } else {
            let _ = writeln!(
                line_buf,
                "  {group} ×{} {}",
                info.count,
                stdout_tag(info.first, info.last)
            );
        }
        if out.len() + line_buf.len() + reserve <= max_bytes {
            out.push_str(&line_buf);
            kept += 1;
        } else {
            break;
        }
    }
    if kept < ranked.len() {
        let rest_resources: usize = ranked[kept..].iter().map(|(_, g)| g.count).sum();
        let first = ranked[kept..]
            .iter()
            .map(|(_, g)| g.first)
            .min()
            .unwrap_or(1);
        let last = ranked[kept..]
            .iter()
            .map(|(_, g)| g.last)
            .max()
            .unwrap_or(first);
        let _ = writeln!(
            out,
            "  +{} more types ({rest_resources} resources) {}",
            ranked.len() - kept,
            stdout_tag(first, last)
        );
    }
    (kept > 0 && out.len() <= max_bytes).then_some(out)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum BumpKind {
    Major,
    Minor,
    Patch,
}

fn parse_semver(raw: &str) -> Option<(u64, u64, u64)> {
    let cleaned = raw.trim().trim_start_matches('v');
    let core = cleaned.split(['-', '+', ' ']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts
        .next()
        .and_then(|p| p.parse::<u64>().ok())
        .unwrap_or(0);
    let patch = parts
        .next()
        .and_then(|p| p.parse::<u64>().ok())
        .unwrap_or(0);
    Some((major, minor, patch))
}

fn classify_bump(current: &str, latest: &str) -> BumpKind {
    let (Some((cmaj, cmin, _)), Some((lmaj, lmin, _))) =
        (parse_semver(current), parse_semver(latest))
    else {
        return BumpKind::Major;
    };
    if lmaj > cmaj || (cmaj == 0 && lmin > cmin) {
        BumpKind::Major
    } else if lmaj == cmaj && lmin > cmin {
        BumpKind::Minor
    } else {
        BumpKind::Patch
    }
}

fn split_table_cells(line: &str) -> Vec<&str> {
    let trimmed = line.trim();
    if (trimmed.starts_with('│') && trimmed.ends_with('│'))
        || (trimmed.starts_with('|') && trimmed.ends_with('|'))
    {
        let sep = if trimmed.starts_with('│') {
            '│'
        } else {
            '|'
        };
        return trimmed
            .strip_prefix(sep)
            .and_then(|s| s.strip_suffix(sep))
            .unwrap_or(trimmed)
            .split(sep)
            .map(str::trim)
            .collect();
    }
    if trimmed.contains('\t') {
        trimmed.split('\t').map(str::trim).collect()
    } else {
        trimmed.split_whitespace().collect()
    }
}

fn format_outdated(lines: &[Cow<'_, str>], label: &str, max_bytes: usize) -> Option<String> {
    struct OutdatedRow<'a> {
        name: &'a str,
        current: &'a str,
        latest: &'a str,
        bump: BumpKind,
        line_no: usize,
    }

    let mut header_cols: Option<(usize, usize, usize)> = None; // (name_idx, current_idx, latest_idx)
    let mut rows: Vec<OutdatedRow<'_>> = Vec::with_capacity(lines.len().min(512));

    for (idx, cow) in lines.iter().enumerate() {
        let line_no = idx + 1;
        let trimmed = cow.as_ref().trim();
        if trimmed.is_empty()
            || is_box_border(trimmed)
            || trimmed
                .bytes()
                .all(|b| matches!(b, b'-' | b'=' | b' ' | b'\t'))
            || trimmed.starts_with("Color legend")
            || trimmed.starts_with("info ")
        {
            continue;
        }
        let cells = split_table_cells(trimmed);
        if cells.len() < 3 {
            continue;
        }
        if header_cols.is_none() {
            let name_i = cells
                .iter()
                .position(|c| c.eq_ignore_ascii_case("package") || c.eq_ignore_ascii_case("name"));
            let cur_i = cells.iter().position(|c| {
                c.eq_ignore_ascii_case("current")
                    || c.eq_ignore_ascii_case("project")
                    || c.eq_ignore_ascii_case("version")
            });
            let lat_i = cells.iter().position(|c| c.eq_ignore_ascii_case("latest"));
            if let (Some(n), Some(c), Some(l)) = (name_i, cur_i, lat_i) {
                header_cols = Some((n, c, l));
                continue;
            }
            // Ignore leading banner lines like `=== Crate ===` in cargo-outdated workspace output.
            continue;
        }
        let (ni, ci, li) = header_cols?;
        if cells.len() <= ni.max(ci).max(li) {
            continue;
        }
        let name = cells[ni];
        let current = cells[ci];
        let latest = cells[li];
        // Skip repeated headers in multi-workspace `cargo outdated`.
        if name.eq_ignore_ascii_case("name") || name.eq_ignore_ascii_case("package") {
            continue;
        }
        if name.is_empty() || current.is_empty() || latest.is_empty() {
            continue;
        }
        let bump = classify_bump(current, latest);
        rows.push(OutdatedRow {
            name,
            current,
            latest,
            bump,
            line_no,
        });
    }

    if rows.len() < 3 {
        return None;
    }

    let major: Vec<&OutdatedRow<'_>> = rows.iter().filter(|r| r.bump == BumpKind::Major).collect();
    let minor: Vec<&OutdatedRow<'_>> = rows.iter().filter(|r| r.bump == BumpKind::Minor).collect();
    let patch: Vec<&OutdatedRow<'_>> = rows.iter().filter(|r| r.bump == BumpKind::Patch).collect();

    let mut out = String::with_capacity(max_bytes.min(rows.len().saturating_mul(36) + 128));
    let _ = writeln!(
        out,
        "{label}: {} packages ({} major, {} minor, {} patch)",
        rows.len(),
        major.len(),
        minor.len(),
        patch.len()
    );
    let reserve = 72usize;

    // 1. Highlight 100% of major bumps first.
    if !major.is_empty() {
        let _ = writeln!(out, "Major ({}):", major.len());
        let mut kept_major = 0usize;
        let mut line_buf = String::with_capacity(96);
        for row in &major {
            line_buf.clear();
            let _ = writeln!(
                line_buf,
                "  {} {} -> {} {}",
                row.name,
                row.current,
                row.latest,
                stdout_tag(row.line_no, row.line_no)
            );
            if out.len() + line_buf.len() + reserve <= max_bytes {
                out.push_str(&line_buf);
                kept_major += 1;
            } else {
                break;
            }
        }
        if kept_major < major.len() {
            let first = major[kept_major].line_no;
            let last = major.last().map_or(first, |r| r.line_no);
            let _ = writeln!(
                out,
                "  +{} more major {}",
                major.len() - kept_major,
                stdout_tag(first, last)
            );
        }
    }

    // 2. Pack minor and patch bumps compactly, folding overflow with exact `[stdout:A-B]`.
    let append_packed = |out: &mut String, title: &str, group: &[&OutdatedRow<'_>]| {
        if group.is_empty() {
            return;
        }
        let first_all = group.first().map_or(1, |r| r.line_no);
        let last_all = group.last().map_or(first_all, |r| r.line_no);
        let heading = format!(
            "{title} ({}) {}:\n",
            group.len(),
            stdout_tag(first_all, last_all)
        );
        if out.len() + heading.len() + 64 > max_bytes {
            let summary = format!(
                "{title}: {} updates {}\n",
                group.len(),
                stdout_tag(first_all, last_all)
            );
            if out.len() + summary.len() <= max_bytes {
                out.push_str(&summary);
            }
            return;
        }
        out.push_str(&heading);
        let mut current_line = String::with_capacity(104);
        current_line.push_str("  ");
        let mut kept = 0usize;
        for row in group {
            let token_len = row.name.len() + 1 + row.current.len() + 2 + row.latest.len();
            let sep = if current_line.len() > 2 { ", " } else { "" };
            if current_line.len() + sep.len() + token_len > 96 && current_line.len() > 2 {
                current_line.push('\n');
                if out.len() + current_line.len() + reserve <= max_bytes {
                    out.push_str(&current_line);
                    current_line.clear();
                    let _ = write!(
                        current_line,
                        "  {} {}->{}",
                        row.name, row.current, row.latest
                    );
                    kept += 1;
                } else {
                    current_line.clear();
                    break;
                }
            } else if out.len() + current_line.len() + sep.len() + token_len + 1 + reserve
                <= max_bytes
            {
                current_line.push_str(sep);
                let _ = write!(current_line, "{} {}->{}", row.name, row.current, row.latest);
                kept += 1;
            } else {
                break;
            }
        }
        if current_line.len() > 2 {
            current_line.push('\n');
            if out.len() + current_line.len() + 64 <= max_bytes {
                out.push_str(&current_line);
            }
        }
        if kept < group.len() {
            let first = group[kept].line_no;
            let last = group.last().map_or(first, |r| r.line_no);
            let _ = writeln!(
                out,
                "  +{} more {} {}",
                group.len() - kept,
                title.to_ascii_lowercase(),
                stdout_tag(first, last)
            );
        }
    };

    append_packed(&mut out, "Minor", &minor);
    append_packed(&mut out, "Patch", &patch);

    (out.len() <= max_bytes).then_some(out)
}

fn format_pip_list(lines: &[Cow<'_, str>], raw_len: usize, max_bytes: usize) -> Option<String> {
    let mut saw_header = false;
    let mut editable: Vec<(usize, Cow<'_, str>)> = Vec::new();
    let mut packages: Vec<(usize, Cow<'_, str>)> = Vec::with_capacity(lines.len().min(512));

    for (idx, cow) in lines.iter().enumerate() {
        let line_no = idx + 1;
        let trimmed = cow.as_ref().trim();
        if trimmed.is_empty() {
            continue;
        }
        if !saw_header {
            let mut parts = trimmed.split_whitespace();
            let first = parts.next().unwrap_or("");
            let second = parts.next().unwrap_or("");
            if first.eq_ignore_ascii_case("package") && second.eq_ignore_ascii_case("version") {
                saw_header = true;
                continue;
            }
            return None;
        }
        if trimmed.bytes().all(|b| matches!(b, b'-' | b' ')) {
            continue;
        }
        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        if parts.len() < 2 {
            return None;
        }
        if parts.len() >= 3 {
            // Editable install with local path: preserve verbatim at top.
            editable.push((
                line_no,
                Cow::Owned(format!(
                    "{}=={} ({})",
                    parts[0],
                    parts[1],
                    parts[2..].join(" ")
                )),
            ));
        } else {
            packages.push((line_no, Cow::Owned(format!("{}=={}", parts[0], parts[1]))));
        }
    }

    if !saw_header || packages.len() + editable.len() < 6 {
        return None;
    }

    pack_package_list("pip list", &editable, &packages, raw_len, max_bytes)
}

fn format_pip_freeze(lines: &[Cow<'_, str>], raw_len: usize, max_bytes: usize) -> Option<String> {
    let mut editable: Vec<(usize, Cow<'_, str>)> = Vec::new();
    let mut packages: Vec<(usize, Cow<'_, str>)> = Vec::with_capacity(lines.len().min(512));

    for (idx, cow) in lines.iter().enumerate() {
        let line_no = idx + 1;
        let trimmed = cow.as_ref().trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed.starts_with("-e ") || trimmed.contains(" @ ") {
            editable.push((line_no, Cow::Borrowed(trimmed)));
        } else if let Some((name, ver)) = trimmed.split_once("==")
            && !name.is_empty()
            && !ver.is_empty()
            && !name.contains(char::is_whitespace)
            && !ver.contains(char::is_whitespace)
        {
            packages.push((line_no, Cow::Borrowed(trimmed)));
        } else {
            return None;
        }
    }

    if packages.len() + editable.len() < 6 {
        return None;
    }

    pack_package_list("pip freeze", &editable, &packages, raw_len, max_bytes)
}

fn pack_package_list(
    label: &str,
    editable: &[(usize, Cow<'_, str>)],
    packages: &[(usize, Cow<'_, str>)],
    raw_len: usize,
    max_bytes: usize,
) -> Option<String> {
    let total = editable.len() + packages.len();
    let mut out = String::with_capacity(max_bytes.min(raw_len));
    if editable.is_empty() {
        let _ = writeln!(out, "{label}: {total} packages");
    } else {
        let _ = writeln!(
            out,
            "{label}: {total} packages ({} editable/local)",
            editable.len()
        );
    }
    let reserve = 72usize;
    let mut line_buf = String::with_capacity(128);
    for (line_no, entry) in editable {
        line_buf.clear();
        let _ = writeln!(line_buf, "  {entry} {}", stdout_tag(*line_no, *line_no));
        if out.len() + line_buf.len() + reserve <= max_bytes {
            out.push_str(&line_buf);
        }
    }

    // Build wrapped lines (~96 chars each) tracking first/last stdout line per packed row.
    let mut packed_rows: Vec<(usize, usize, String)> = Vec::new();
    let mut cur = String::with_capacity(104);
    let mut cur_first = 0usize;
    let mut cur_last = 0usize;
    for (line_no, pkg) in packages {
        let sep = if cur.is_empty() { "" } else { ", " };
        if !cur.is_empty() && cur.len() + sep.len() + pkg.len() > 96 {
            packed_rows.push((cur_first, cur_last, std::mem::take(&mut cur)));
            cur.reserve(104);
            cur_first = *line_no;
            cur_last = *line_no;
            cur.push_str(pkg);
        } else {
            if cur.is_empty() {
                cur_first = *line_no;
            }
            cur_last = *line_no;
            cur.push_str(sep);
            cur.push_str(pkg);
        }
    }
    if !cur.is_empty() {
        packed_rows.push((cur_first, cur_last, cur));
    }

    // Check if all packed rows fit.
    let all_rows_bytes: usize = packed_rows.iter().map(|(_, _, r)| r.len() + 1).sum();
    if out.len() + all_rows_bytes <= max_bytes {
        for (_, _, r) in &packed_rows {
            out.push_str(r);
            out.push('\n');
        }
        // When raw already fit in budget, require >=15% savings so we don't churn tiny lists.
        if raw_len > max_bytes || out.len() * 20 <= raw_len * 17 {
            return Some(out);
        }
        return None;
    }

    // Over budget: keep head rows + tail row and fold the middle with exact `[stdout:A-B]`.
    let tail_row = packed_rows.last().cloned();
    let tail_reserve = tail_row.as_ref().map_or(0, |(_, _, r)| r.len() + 1);
    let mut kept_head = 0usize;
    for (_, _, r) in packed_rows.iter().take(packed_rows.len().saturating_sub(1)) {
        if out.len() + r.len() + 1 + reserve + tail_reserve <= max_bytes {
            out.push_str(r);
            out.push('\n');
            kept_head += 1;
        } else {
            break;
        }
    }
    let has_tail = tail_row.as_ref().is_some_and(|(_, _, r)| {
        packed_rows.len() > kept_head + 1 && out.len() + r.len() + 1 + reserve <= max_bytes
    });
    let omitted_end = if has_tail {
        packed_rows.len() - 1
    } else {
        packed_rows.len()
    };
    if kept_head < omitted_end {
        let first_line = packed_rows[kept_head].0;
        let last_line = packed_rows[omitted_end - 1].1;
        let omitted_pkgs = packages
            .iter()
            .filter(|(n, _)| *n >= first_line && *n <= last_line)
            .count();
        let _ = writeln!(
            out,
            "+{omitted_pkgs} more packages {}",
            stdout_tag(first_line, last_line)
        );
    }
    if has_tail && let Some((_, _, r)) = tail_row {
        out.push_str(&r);
        out.push('\n');
    }
    (out.len() <= max_bytes).then_some(out)
}

// ===========================================================================
// 8. kubectl top / oc top (pods & nodes)
// ===========================================================================

/// Parse Kubernetes CPU metric strings (`450m`, `1200m`, `2`, `1.5`, `500000n`)
/// into millicores. `<unknown>` returns `Ok(None)`; unrecognized text returns `Err(())`.
fn parse_kube_cpu_millicores(raw: &str) -> Result<Option<u64>, ()> {
    let s = raw.trim();
    if s == "<unknown>" {
        return Ok(None);
    }
    if s.is_empty() {
        return Err(());
    }
    let num_end = s
        .bytes()
        .take_while(|b| b.is_ascii_digit() || *b == b'.')
        .count();
    if num_end == 0 {
        return Err(());
    }
    let val: f64 = s[..num_end].parse().map_err(|_| ())?;
    if !val.is_finite() || val < 0.0 {
        return Err(());
    }
    let millicores = match &s[num_end..] {
        "" => val * 1_000.0,
        "m" => val,
        "u" => val / 1_000.0,
        "n" => val / 1_000_000.0,
        _ => return Err(()),
    };
    Ok(Some(millicores.round() as u64))
}

fn format_kube_cpu_millicores(m: u64) -> String {
    if m >= 1000 {
        if m.is_multiple_of(1000) {
            format!("{} cores", m / 1000)
        } else if m.is_multiple_of(100) {
            format!("{:.1} cores", m as f64 / 1000.0)
        } else {
            format!("{:.2} cores", m as f64 / 1000.0)
        }
    } else {
        format!("{m}m")
    }
}

/// Parse Kubernetes memory metric strings (`1024Mi`, `2Gi`, `512Ki`, `100M`, `4096`)
/// into bytes. `<unknown>` returns `Ok(None)`; unrecognized text returns `Err(())`.
fn parse_kube_mem_bytes(raw: &str) -> Result<Option<u64>, ()> {
    let s = raw.trim();
    if s == "<unknown>" {
        return Ok(None);
    }
    if s.is_empty() {
        return Err(());
    }
    let num_end = s
        .bytes()
        .take_while(|b| b.is_ascii_digit() || *b == b'.')
        .count();
    if num_end == 0 {
        return Err(());
    }
    let val: f64 = s[..num_end].parse().map_err(|_| ())?;
    if !val.is_finite() || val < 0.0 {
        return Err(());
    }
    let mult: f64 = match &s[num_end..] {
        "" | "B" => 1.0,
        "Ki" | "KiB" => 1024.0,
        "Mi" | "MiB" => 1024.0 * 1024.0,
        "Gi" | "GiB" => 1024.0 * 1024.0 * 1024.0,
        "Ti" | "TiB" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        "Pi" | "PiB" => 1024.0 * 1024.0 * 1024.0 * 1024.0 * 1024.0,
        "k" | "K" | "kB" | "KB" => 1_000.0,
        "M" | "MB" => 1_000_000.0,
        "G" | "GB" => 1_000_000_000.0,
        "T" | "TB" => 1_000_000_000_000.0,
        _ => return Err(()),
    };
    Ok(Some((val * mult).round() as u64))
}

fn format_binary_bytes(bytes: u64, iec_b_suffix: bool) -> String {
    const TI: u64 = 1024 * 1024 * 1024 * 1024;
    const GI: u64 = 1024 * 1024 * 1024;
    const MI: u64 = 1024 * 1024;
    const KI: u64 = 1024;
    let sfx = if iec_b_suffix { "B" } else { "" };
    if bytes >= TI {
        if bytes.is_multiple_of(TI) {
            format!("{}Ti{sfx}", bytes / TI)
        } else {
            format!("{:.2}Ti{sfx}", bytes as f64 / TI as f64)
        }
    } else if bytes >= GI {
        if bytes.is_multiple_of(GI) {
            format!("{}Gi{sfx}", bytes / GI)
        } else {
            format!("{:.2}Gi{sfx}", bytes as f64 / GI as f64)
        }
    } else if bytes >= MI {
        if bytes.is_multiple_of(MI) || bytes >= 10 * MI {
            format!("{}Mi{sfx}", bytes / MI)
        } else {
            format!("{:.1}Mi{sfx}", bytes as f64 / MI as f64)
        }
    } else if bytes >= KI {
        format!("{}Ki{sfx}", bytes / KI)
    } else {
        format!("{bytes}B")
    }
}

fn parse_pct_token(raw: &str) -> Result<Option<f64>, ()> {
    let s = raw.trim();
    if s == "<unknown>" || s == "--" {
        return Ok(None);
    }
    let num = s.strip_suffix('%').ok_or(())?;
    let val: f64 = num.parse().map_err(|_| ())?;
    if !val.is_finite() || val < 0.0 {
        return Err(());
    }
    Ok(Some(val))
}

/// Rank row indices so BOTH the top CPU consumers and top Memory consumers are
/// pinned first without duplicates (interleaving `#1 CPU`, `#1 MEM`, `#2 CPU`,
/// `#2 MEM`, etc.), keeping any `pin_first` entries (e.g. `<unknown>`) at the very top.
fn dual_top_order(
    n: usize,
    cpu_key: impl Fn(usize) -> u64,
    mem_key: impl Fn(usize) -> u64,
    pin_first: impl Fn(usize) -> bool,
    line_of: impl Fn(usize) -> usize,
) -> Vec<usize> {
    let mut by_cpu: Vec<usize> = (0..n).collect();
    by_cpu.sort_by(|&a, &b| {
        cpu_key(b)
            .cmp(&cpu_key(a))
            .then_with(|| mem_key(b).cmp(&mem_key(a)))
            .then_with(|| line_of(a).cmp(&line_of(b)))
    });
    let mut cpu_rank = vec![0usize; n];
    for (rank, &idx) in by_cpu.iter().enumerate() {
        cpu_rank[idx] = rank;
    }

    let mut by_mem: Vec<usize> = (0..n).collect();
    by_mem.sort_by(|&a, &b| {
        mem_key(b)
            .cmp(&mem_key(a))
            .then_with(|| cpu_key(b).cmp(&cpu_key(a)))
            .then_with(|| line_of(a).cmp(&line_of(b)))
    });
    let mut mem_rank = vec![0usize; n];
    for (rank, &idx) in by_mem.iter().enumerate() {
        mem_rank[idx] = rank;
    }

    let mut ordered: Vec<usize> = (0..n).collect();
    ordered.sort_by_key(|&i| {
        let cr = cpu_rank[i];
        let mr = mem_rank[i];
        (
            !pin_first(i),
            cr.min(mr),
            usize::from(cr > mr),
            cr.saturating_add(mr),
            line_of(i),
        )
    });
    ordered
}

/// Byte offsets where the columns of a `kubectl events` / `oc events` header start.
struct KubeEventColumns {
    namespaced: bool,
    kind: usize,
    reason: usize,
    object: usize,
    message: usize,
}

/// One parsed `kubectl events` row; the key identifies repeats of one event.
struct KubeEventRow<'a> {
    namespace: &'a str,
    kind: &'a str,
    reason: &'a str,
    object: &'a str,
    message: &'a str,
}

fn kube_event_columns(header: &str) -> Option<KubeEventColumns> {
    let col = |name: &str| {
        header.match_indices(name).map(|(at, _)| at).find(|&at| {
            (at == 0 || header[..at].ends_with(' '))
                && header[at + name.len()..]
                    .chars()
                    .next()
                    .is_none_or(|c| c == ' ')
        })
    };
    let namespace = col("NAMESPACE");
    let columns = KubeEventColumns {
        namespaced: namespace.is_some(),
        kind: col("TYPE")?,
        reason: col("REASON")?,
        object: col("OBJECT")?,
        message: col("MESSAGE")?,
    };
    let last_seen = col("LAST SEEN")?;
    (namespace.is_none_or(|at| at == 0)
        && (last_seen == 0 || namespace.is_some())
        && last_seen < columns.kind
        && columns.kind < columns.reason
        && columns.reason < columns.object
        && columns.object < columns.message)
        .then_some(columns)
}

/// Split a row at its header's columns. A cell must start exactly at its column,
/// after padding, or the row is left unparsed (and is then pinned verbatim).
fn parse_kube_event_row<'a>(row: &'a str, columns: &KubeEventColumns) -> Option<KubeEventRow<'a>> {
    let bytes = row.as_bytes();
    let starts_cell = |at: usize| {
        bytes.get(at).is_some_and(|b| *b != b' ') && (at == 0 || bytes.get(at - 1) == Some(&b' '))
    };
    if !(starts_cell(columns.kind) && starts_cell(columns.reason) && starts_cell(columns.object)) {
        return None;
    }
    let message = if row.len() > columns.message {
        if !starts_cell(columns.message) {
            return None;
        }
        row.get(columns.message..)?.trim()
    } else {
        ""
    };
    Some(KubeEventRow {
        namespace: if columns.namespaced {
            row.split_whitespace().next()?
        } else {
            ""
        },
        kind: row.get(columns.kind..columns.reason)?.trim(),
        reason: row.get(columns.reason..columns.object)?.trim(),
        object: row.get(columns.object..columns.message)?.trim(),
        message,
    })
}

/// `kubectl events` / `oc events`: every row that is not `Normal` (warnings, other
/// types and rows that do not fit the header's columns) stays verbatim with its
/// `[stdout:N]` line, repeats of one event keep their latest row plus a count and
/// `[stdout:A-B]` span, and `Normal` rows fold by reason into `[stdout:A-B]` spans.
fn format_kube_events(lines: &[Cow<'_, str>], label: &str, max_bytes: usize) -> Option<String> {
    struct Pinned<'a> {
        row: &'a str,
        first: usize,
        line: usize,
        count: usize,
    }
    struct Fold<'a> {
        reason: &'a str,
        count: usize,
        first: usize,
        last: usize,
    }

    let (header_idx, header) = lines
        .iter()
        .enumerate()
        .find(|(_, line)| !line.trim().is_empty())?;
    let header = header.trim_end();
    let columns = kube_event_columns(header)?;

    type EventKey<'a> = (&'a str, &'a str, &'a str, &'a str, &'a str);
    let mut pinned: Vec<Pinned<'_>> = Vec::new();
    let mut pin_index: BTreeMap<EventKey<'_>, usize> = BTreeMap::new();
    let mut folds: Vec<Fold<'_>> = Vec::new();
    let mut fold_index: BTreeMap<&str, usize> = BTreeMap::new();
    let (mut rows, mut pinned_rows, mut normal) = (0usize, 0usize, 0usize);
    let (mut normal_first, mut normal_last) = (0usize, 0usize);

    for (idx, line) in lines.iter().enumerate().skip(header_idx + 1) {
        let row = line.trim_end();
        if row.trim().is_empty() {
            continue;
        }
        let line_no = idx + 1;
        rows += 1;
        let parsed = parse_kube_event_row(row, &columns);
        if let Some(event) = parsed.as_ref().filter(|event| event.kind == "Normal") {
            normal += 1;
            if normal_first == 0 {
                normal_first = line_no;
            }
            normal_last = line_no;
            if let Some(&at) = fold_index.get(event.reason) {
                folds[at].count += 1;
                folds[at].last = line_no;
            } else {
                fold_index.insert(event.reason, folds.len());
                folds.push(Fold {
                    reason: event.reason,
                    count: 1,
                    first: line_no,
                    last: line_no,
                });
            }
            continue;
        }
        pinned_rows += 1;
        let key = parsed.map(|event| {
            (
                event.namespace,
                event.kind,
                event.reason,
                event.object,
                event.message,
            )
        });
        if let Some(key) = key
            && let Some(&at) = pin_index.get(&key)
        {
            let entry = &mut pinned[at];
            entry.row = row;
            entry.line = line_no;
            entry.count += 1;
            continue;
        }
        if let Some(key) = key {
            pin_index.insert(key, pinned.len());
        }
        pinned.push(Pinned {
            row,
            first: line_no,
            line: line_no,
            count: 1,
        });
    }
    if normal == 0 {
        return None;
    }

    let mut head = String::new();
    let _ = writeln!(
        head,
        "{label}: {rows} rows, {pinned_rows} not Normal kept verbatim ({} unique), {normal} Normal folded",
        pinned.len()
    );
    let _ = writeln!(
        head,
        "{header} {}",
        stdout_tag(header_idx + 1, header_idx + 1)
    );
    for entry in &pinned {
        let _ = write!(head, "{} {}", entry.row, stdout_tag(entry.line, entry.line));
        if entry.count > 1 {
            let _ = write!(
                head,
                " (×{} rows of this event {})",
                entry.count,
                stdout_tag(entry.first, entry.line)
            );
        }
        head.push('\n');
    }

    let mut full = head.clone();
    let _ = writeln!(
        full,
        "Normal ×{normal} in {} reasons {}:",
        folds.len(),
        stdout_tag(normal_first, normal_last)
    );
    for fold in &folds {
        let _ = writeln!(
            full,
            "  {} ×{} {}",
            fold.reason,
            fold.count,
            stdout_tag(fold.first, fold.last)
        );
    }
    if full.len() <= max_bytes {
        return Some(full);
    }
    let _ = writeln!(
        head,
        "Normal ×{normal} in {} reasons folded {}",
        folds.len(),
        stdout_tag(normal_first, normal_last)
    );
    (head.len() <= max_bytes).then_some(head)
}

fn format_kube_top(lines: &[Cow<'_, str>], label: &str, max_bytes: usize) -> Option<String> {
    let mut header_idx = None;
    let mut headers: Vec<&str> = Vec::new();
    for (idx, cow) in lines.iter().enumerate() {
        let trimmed = cow.as_ref().trim();
        if trimmed.is_empty() {
            continue;
        }
        headers = trimmed.split_ascii_whitespace().collect();
        header_idx = Some(idx);
        break;
    }
    let header_idx = header_idx?;
    let col = |name: &str| headers.iter().position(|&h| h == name);
    let name_idx = col("NAME")?;
    let cpu_idx = col("CPU(cores)")?;
    let mem_idx = col("MEMORY(bytes)")?;
    let ns_idx = col("NAMESPACE");
    let pod_idx = col("POD");
    let cpu_pct_idx = col("CPU%");
    let mem_pct_idx = col("MEMORY%");

    struct TopRow<'a> {
        line: usize,
        ns: Option<&'a str>,
        pod: Option<&'a str>,
        name: &'a str,
        cpu_raw: &'a str,
        cpu_m: Option<u64>,
        cpu_pct: Option<&'a str>,
        cpu_pct_val: Option<f64>,
        mem_raw: &'a str,
        mem_bytes: Option<u64>,
        mem_pct: Option<&'a str>,
        mem_pct_val: Option<f64>,
    }

    let mut rows: Vec<TopRow<'_>> = Vec::with_capacity(lines.len().saturating_sub(header_idx + 1));
    let mut total_cpu_m = 0u64;
    let mut total_mem_bytes = 0u64;
    let mut unknown_count = 0usize;

    for (idx, cow) in lines.iter().enumerate().skip(header_idx + 1) {
        let line_no = idx + 1;
        let trimmed = cow.as_ref().trim();
        if trimmed.is_empty() {
            continue;
        }
        let cols: Vec<&str> = trimmed.split_ascii_whitespace().collect();
        if cols.len() != headers.len() {
            return None;
        }
        let name = cols[name_idx];
        let cpu_raw = cols[cpu_idx];
        let mem_raw = cols[mem_idx];
        let cpu_m = parse_kube_cpu_millicores(cpu_raw).ok()?;
        let mem_bytes = parse_kube_mem_bytes(mem_raw).ok()?;
        let (cpu_pct, cpu_pct_val) = match cpu_pct_idx {
            Some(i) => (Some(cols[i]), parse_pct_token(cols[i]).ok()?),
            None => (None, None),
        };
        let (mem_pct, mem_pct_val) = match mem_pct_idx {
            Some(i) => (Some(cols[i]), parse_pct_token(cols[i]).ok()?),
            None => (None, None),
        };
        if let Some(m) = cpu_m {
            total_cpu_m = total_cpu_m.saturating_add(m);
        }
        if let Some(b) = mem_bytes {
            total_mem_bytes = total_mem_bytes.saturating_add(b);
        }
        if cpu_m.is_none() || mem_bytes.is_none() {
            unknown_count += 1;
        }
        rows.push(TopRow {
            line: line_no,
            ns: ns_idx.map(|i| cols[i]),
            pod: pod_idx.map(|i| cols[i]),
            name,
            cpu_raw,
            cpu_m,
            cpu_pct,
            cpu_pct_val,
            mem_raw,
            mem_bytes,
            mem_pct,
            mem_pct_val,
        });
    }

    if rows.len() < 2 {
        return None;
    }

    let ordered = dual_top_order(
        rows.len(),
        |i| match rows[i].cpu_pct_val {
            Some(pct) => {
                (pct * 100.0).round().max(0.0) as u64 * 1_000_000 + rows[i].cpu_m.unwrap_or(0)
            }
            None => rows[i].cpu_m.unwrap_or(0),
        },
        |i| match rows[i].mem_pct_val {
            Some(pct) => {
                (pct * 100.0).round().max(0.0) as u64 * 1_000_000
                    + rows[i].mem_bytes.unwrap_or(0) / (1024 * 1024)
            }
            None => rows[i].mem_bytes.unwrap_or(0),
        },
        |i| rows[i].cpu_m.is_none() || rows[i].mem_bytes.is_none(),
        |i| rows[i].line,
    );

    let (unit_sg, unit_pl) = if label.ends_with("nodes") {
        ("node", "nodes")
    } else if pod_idx.is_some() {
        ("container", "containers")
    } else {
        ("pod", "pods")
    };

    let mut out = String::with_capacity(max_bytes.min(rows.len().saturating_mul(64) + 96));
    let _ = write!(
        out,
        "{label}: {} {} (total CPU: {}, total MEM: {}",
        rows.len(),
        if rows.len() == 1 { unit_sg } else { unit_pl },
        format_kube_cpu_millicores(total_cpu_m),
        format_binary_bytes(total_mem_bytes, false)
    );
    if unknown_count > 0 {
        let _ = write!(out, ", {unknown_count} unknown");
    }
    out.push_str(")\n");
    if out.len() >= max_bytes {
        return None;
    }

    let mut shown = 0usize;
    let mut line_buf = String::with_capacity(128);
    for (pos, &idx) in ordered.iter().enumerate() {
        let row = &rows[idx];
        line_buf.clear();
        match (row.ns, row.pod) {
            (Some(ns), Some(pod)) => {
                let _ = write!(line_buf, "{ns}/{pod}/{}", row.name);
            }
            (Some(ns), None) => {
                let _ = write!(line_buf, "{ns}/{}", row.name);
            }
            (None, Some(pod)) => {
                let _ = write!(line_buf, "{pod}/{}", row.name);
            }
            (None, None) => line_buf.push_str(row.name),
        }
        if row.cpu_raw == "<unknown>" && row.mem_raw == "<unknown>" {
            let _ = writeln!(line_buf, "  <unknown> {}", stdout_tag(row.line, row.line));
        } else {
            match row.cpu_pct {
                Some(cp) if cp != row.cpu_raw => {
                    let _ = write!(line_buf, "  {} ({cp})", row.cpu_raw);
                }
                _ => {
                    let _ = write!(line_buf, "  {}", row.cpu_raw);
                }
            }
            match row.mem_pct {
                Some(mp) if mp != row.mem_raw => {
                    let _ = write!(line_buf, "  {} ({mp})", row.mem_raw);
                }
                _ => {
                    let _ = write!(line_buf, "  {}", row.mem_raw);
                }
            }
            let _ = writeln!(line_buf, " {}", stdout_tag(row.line, row.line));
        }
        let has_more = pos + 1 < ordered.len();
        let reserve = if has_more { 56 } else { 0 };
        if out.len() + line_buf.len() + reserve <= max_bytes {
            out.push_str(&line_buf);
            shown += 1;
        } else {
            break;
        }
    }

    if shown == 0 {
        return None;
    }
    if shown < ordered.len() {
        let omitted = &ordered[shown..];
        let first = omitted.iter().map(|&i| rows[i].line).min().unwrap_or(1);
        let last = omitted.iter().map(|&i| rows[i].line).max().unwrap_or(first);
        let _ = writeln!(
            out,
            "+{} more {} {}",
            omitted.len(),
            if omitted.len() == 1 { unit_sg } else { unit_pl },
            stdout_tag(first, last)
        );
    }

    (out.len() <= max_bytes).then_some(out)
}

// ===========================================================================
// 9. docker stats --no-stream / podman stats --no-stream
// ===========================================================================

static STATS_COLUMN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\S(?:[^\t ]| [^\t ])*").unwrap());

fn parse_stats_header(line: &str) -> Vec<(String, usize)> {
    STATS_COLUMN
        .find_iter(line)
        .map(|m| {
            let col = if line.is_ascii() {
                m.start()
            } else {
                line[..m.start()].chars().count()
            };
            (m.as_str().to_owned(), col)
        })
        .collect()
}

fn slice_stats_col<'a>(line: &'a str, header: &[(String, usize)], idx: usize) -> Option<&'a str> {
    let start = header.get(idx)?.1;
    let end = header.get(idx + 1).map(|(_, col)| *col);
    let clean_boundary = |col: usize| -> bool {
        if col == 0 {
            return true;
        }
        if line.is_ascii() {
            line.as_bytes()
                .get(col - 1)
                .is_none_or(|b| b.is_ascii_whitespace())
        } else {
            line.chars().nth(col - 1).is_none_or(char::is_whitespace)
        }
    };
    if !clean_boundary(start) || end.is_some_and(|e| !clean_boundary(e)) {
        return None;
    }
    if line.is_ascii() {
        let e = end.map_or(line.len(), |c| c.min(line.len()));
        return Some(line.get(start..e).map_or("", str::trim));
    }
    let byte_start = line.char_indices().nth(start).map(|(b, _)| b)?;
    let byte_end = match end {
        Some(c) => line.char_indices().nth(c).map_or(line.len(), |(b, _)| b),
        None => line.len(),
    };
    Some(line.get(byte_start..byte_end).map_or("", str::trim))
}

fn parse_stats_mem_used_bytes(raw: &str) -> Option<u64> {
    let used = raw.split(" / ").next()?.trim();
    if used.is_empty() || used == "--" {
        return None;
    }
    let num_end = used
        .bytes()
        .take_while(|b| b.is_ascii_digit() || *b == b'.')
        .count();
    if num_end == 0 {
        return None;
    }
    let val: f64 = used[..num_end].parse().ok()?;
    if !val.is_finite() || val < 0.0 {
        return None;
    }
    let mult: f64 = match used[num_end..].trim() {
        "B" | "b" => 1.0,
        "KiB" | "kib" => 1024.0,
        "MiB" | "mib" => 1024.0 * 1024.0,
        "GiB" | "gib" => 1024.0 * 1024.0 * 1024.0,
        "TiB" | "tib" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        "kB" | "KB" | "kb" => 1_000.0,
        "MB" | "mb" => 1_000_000.0,
        "GB" | "gb" => 1_000_000_000.0,
        "TB" | "tb" => 1_000_000_000_000.0,
        _ => return None,
    };
    Some((val * mult).round() as u64)
}

fn format_container_stats(
    lines: &[Cow<'_, str>],
    raw_len: usize,
    label: &str,
    max_bytes: usize,
) -> Option<String> {
    let mut header_idx = None;
    let mut header: Vec<(String, usize)> = Vec::new();
    for (idx, cow) in lines.iter().enumerate() {
        let trimmed = cow.as_ref().trim_end();
        if trimmed.is_empty() {
            continue;
        }
        header = parse_stats_header(trimmed);
        header_idx = Some(idx);
        break;
    }
    let header_idx = header_idx?;
    let col = |name: &str| header.iter().position(|(h, _)| h == name);
    let id_idx = col("CONTAINER ID").or_else(|| col("ID"))?;
    let name_idx = col("NAME")?;
    let cpu_idx = col("CPU %")?;
    let mem_usage_idx = col("MEM USAGE / LIMIT")?;
    let mem_pct_idx = col("MEM %")?;
    let pids_idx = col("PIDS");

    struct StatRow<'a> {
        line: usize,
        display_name: &'a str,
        cpu_raw: &'a str,
        cpu_pct: Option<f64>,
        mem_used: &'a str,
        mem_used_bytes: u64,
        mem_pct_raw: &'a str,
        mem_pct: Option<f64>,
        pids: Option<&'a str>,
    }

    let mut rows: Vec<StatRow<'_>> = Vec::with_capacity(lines.len().saturating_sub(header_idx + 1));
    let mut total_cpu = 0.0f64;
    let mut total_mem_bytes = 0u64;
    let mut peak_mem_pct: Option<f64> = None;

    for (idx, cow) in lines.iter().enumerate().skip(header_idx + 1) {
        let line_no = idx + 1;
        let line = cow.as_ref().trim_end();
        if line.is_empty() {
            continue;
        }
        fn get_col<'a>(
            line: &'a str,
            header: &[(String, usize)],
            ci: usize,
            fallback_cells: &mut Option<Vec<&'a str>>,
        ) -> Option<&'a str> {
            if let Some(val) = slice_stats_col(line, header, ci)
                && !val.is_empty()
            {
                return Some(val);
            }
            let cells = fallback_cells
                .get_or_insert_with(|| STATS_COLUMN.find_iter(line).map(|m| m.as_str()).collect());
            if cells.len() == header.len() {
                return cells.get(ci).copied();
            }
            None
        }
        let mut fallback_cells: Option<Vec<&str>> = None;
        let id = get_col(line, &header, id_idx, &mut fallback_cells)?;
        let name = get_col(line, &header, name_idx, &mut fallback_cells)?;
        let cpu_raw = get_col(line, &header, cpu_idx, &mut fallback_cells)?;
        let mem_usage_raw = get_col(line, &header, mem_usage_idx, &mut fallback_cells)?;
        let mem_pct_raw = get_col(line, &header, mem_pct_idx, &mut fallback_cells)?;
        let pids = pids_idx.and_then(|pi| get_col(line, &header, pi, &mut fallback_cells));

        if id.is_empty() || id.contains(char::is_whitespace) {
            return None;
        }
        let cpu_pct = parse_pct_token(cpu_raw).ok()?;
        let mem_pct = parse_pct_token(mem_pct_raw).ok()?;
        let mem_used = mem_usage_raw
            .split(" / ")
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(mem_usage_raw);
        let mem_used_bytes = parse_stats_mem_used_bytes(mem_usage_raw).unwrap_or(0);
        if mem_usage_raw != "--" && parse_stats_mem_used_bytes(mem_usage_raw).is_none() {
            return None;
        }

        if let Some(c) = cpu_pct {
            total_cpu += c;
        }
        total_mem_bytes = total_mem_bytes.saturating_add(mem_used_bytes);
        if let Some(m) = mem_pct {
            peak_mem_pct = Some(peak_mem_pct.map_or(m, |cur| cur.max(m)));
        }

        let display_name = if !name.is_empty() && name != "--" {
            name
        } else {
            id
        };
        rows.push(StatRow {
            line: line_no,
            display_name,
            cpu_raw,
            cpu_pct,
            mem_used,
            mem_used_bytes,
            mem_pct_raw,
            mem_pct,
            pids,
        });
    }

    if rows.is_empty() || (rows.len() < 2 && raw_len <= max_bytes) {
        return None;
    }

    let ordered = dual_top_order(
        rows.len(),
        |i| (rows[i].cpu_pct.unwrap_or(0.0) * 100.0).round() as u64,
        |i| {
            let pct_bp = (rows[i].mem_pct.unwrap_or(0.0) * 100.0).round() as u64;
            pct_bp
                .saturating_mul(1_000_000)
                .saturating_add(rows[i].mem_used_bytes / 1024)
        },
        |_| false,
        |i| rows[i].line,
    );

    let mut out = String::with_capacity(max_bytes.min(rows.len().saturating_mul(72) + 96));
    let _ = write!(
        out,
        "{label}: {} {} (total CPU: {total_cpu:.2}%",
        rows.len(),
        if rows.len() == 1 {
            "container"
        } else {
            "containers"
        }
    );
    if total_mem_bytes > 0 {
        let _ = write!(
            out,
            ", total MEM: {}",
            format_binary_bytes(total_mem_bytes, true)
        );
    }
    if let Some(peak) = peak_mem_pct {
        let _ = write!(out, ", peak MEM: {peak:.2}%");
    }
    out.push_str(")\n");
    if out.len() >= max_bytes {
        return None;
    }

    let mut shown = 0usize;
    let mut line_buf = String::with_capacity(128);
    for (pos, &idx) in ordered.iter().enumerate() {
        let row = &rows[idx];
        line_buf.clear();
        let _ = write!(
            line_buf,
            "{}  {}  {} ({})",
            row.display_name, row.cpu_raw, row.mem_used, row.mem_pct_raw
        );
        if let Some(pids) = row.pids.filter(|p| !p.is_empty() && *p != "--") {
            let _ = write!(line_buf, "  pids={pids}");
        }
        let _ = writeln!(line_buf, " {}", stdout_tag(row.line, row.line));

        let has_more = pos + 1 < ordered.len();
        let reserve = if has_more { 56 } else { 0 };
        if out.len() + line_buf.len() + reserve <= max_bytes {
            out.push_str(&line_buf);
            shown += 1;
        } else {
            break;
        }
    }

    if shown == 0 {
        return None;
    }
    if shown < ordered.len() {
        let omitted = &ordered[shown..];
        let first = omitted.iter().map(|&i| rows[i].line).min().unwrap_or(1);
        let last = omitted.iter().map(|&i| rows[i].line).max().unwrap_or(first);
        let _ = writeln!(
            out,
            "+{} more {} {}",
            omitted.len(),
            if omitted.len() == 1 {
                "container"
            } else {
                "containers"
            },
            stdout_tag(first, last)
        );
    }

    (out.len() <= max_bytes).then_some(out)
}

// ===========================================================================
// 10. docker compose ps / podman compose ps
// ===========================================================================

enum ComposeHealth {
    Healthy(&'static str),
    Attention(u8),
}

fn classify_compose_status(status: &str) -> Option<ComposeHealth> {
    let trimmed = status.trim();
    if trimmed.is_empty() {
        return None;
    }
    let is_up = trimmed.eq_ignore_ascii_case("up") || starts_with_ascii_ci(trimmed, "up ");
    let is_running =
        trimmed.eq_ignore_ascii_case("running") || starts_with_ascii_ci(trimmed, "running ");
    if is_up || is_running {
        if let Some((_, paren)) = trimmed.split_once('(') {
            let health = paren.trim_end_matches(')').trim();
            if health.eq_ignore_ascii_case("healthy") {
                return Some(ComposeHealth::Healthy(if is_running {
                    "running (healthy)"
                } else {
                    "Up (healthy)"
                }));
            }
            return Some(ComposeHealth::Attention(0));
        }
        return Some(ComposeHealth::Healthy(if is_running {
            "running"
        } else {
            "Up"
        }));
    }
    if any_contains_ascii_ci(
        trimmed,
        &[
            "unhealthy",
            "restarting",
            "dead",
            "oomkilled",
            "crashloopbackoff",
            "error",
            "failed",
        ],
    ) {
        return Some(ComposeHealth::Attention(0));
    }
    if starts_with_ascii_ci(trimmed, "exited") || starts_with_ascii_ci(trimmed, "exit ") {
        let zero_exit = starts_with_ascii_ci(trimmed, "exited (0)")
            || trimmed.eq_ignore_ascii_case("exit 0")
            || starts_with_ascii_ci(trimmed, "exit 0 ");
        return Some(ComposeHealth::Attention(u8::from(zero_exit)));
    }
    if starts_with_ascii_ci(trimmed, "created")
        || starts_with_ascii_ci(trimmed, "paused")
        || starts_with_ascii_ci(trimmed, "removing")
        || starts_with_ascii_ci(trimmed, "removal")
    {
        return Some(ComposeHealth::Attention(1));
    }
    None
}

fn compose_replica_group(name: &str, service: Option<&str>) -> String {
    if let Some(svc) = service.filter(|s| !s.is_empty()) {
        return svc.to_owned();
    }
    if let Some((base, suffix)) = name.rsplit_once('-')
        && !base.is_empty()
        && !suffix.is_empty()
        && suffix.bytes().all(|b| b.is_ascii_digit())
    {
        return format!("{base}-*");
    }
    if let Some((base, suffix)) = name.rsplit_once('_')
        && !base.is_empty()
        && !suffix.is_empty()
        && suffix.bytes().all(|b| b.is_ascii_digit())
    {
        return format!("{base}_*");
    }
    name.to_owned()
}

fn format_compose_ps(lines: &[Cow<'_, str>], label: &str, max_bytes: usize) -> Option<String> {
    // Reject JSON/YAML outright (fail closed).
    if let Some(first) = lines.iter().map(|l| l.trim()).find(|l| !l.is_empty())
        && (first.starts_with('{') || first.starts_with('[') || first == "---")
    {
        return None;
    }

    let mut header_idx = None;
    let mut header: Vec<(String, usize)> = Vec::new();
    let mut use_tabs = false;
    for (idx, cow) in lines.iter().enumerate() {
        let raw = cow.as_ref().trim_end();
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        use_tabs = raw.contains('\t');
        header = if use_tabs {
            raw.split('\t')
                .enumerate()
                .map(|(i, h)| (h.trim().to_ascii_uppercase(), i))
                .collect()
        } else {
            parse_stats_header(raw)
                .into_iter()
                .map(|(h, pos)| (h.to_ascii_uppercase(), pos))
                .collect()
        };
        header_idx = Some(idx);
        break;
    }
    let header_idx = header_idx?;
    let col = |names: &[&str]| {
        header
            .iter()
            .position(|(h, _)| names.iter().any(|n| h == n))
    };
    let name_idx = col(&["NAME", "NAMES"])?;
    let status_idx = col(&["STATUS", "STATE"])?;
    let service_idx = col(&["SERVICE"]);

    struct ComposeAttention<'a> {
        tier: u8,
        line: usize,
        name: &'a str,
        service: Option<&'a str>,
        status: &'a str,
    }
    struct ComposeHealthy<'a> {
        line: usize,
        name: &'a str,
        service: Option<&'a str>,
        status_label: &'static str,
    }

    let mut attention: Vec<ComposeAttention<'_>> = Vec::new();
    let mut healthy: Vec<ComposeHealthy<'_>> = Vec::new();

    for (idx, cow) in lines.iter().enumerate().skip(header_idx + 1) {
        let line_no = idx + 1;
        let raw = cow.as_ref().trim_end();
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.bytes().all(|b| matches!(b, b'-' | b' ' | b'\t')) {
            continue;
        }
        let field = |ci: usize| -> Option<&str> {
            if use_tabs && raw.contains('\t') {
                return raw.split('\t').nth(ci).map(str::trim);
            }
            let start = header.get(ci)?.1;
            let end = header.get(ci + 1).map(|(_, col)| *col);
            if raw.is_ascii() {
                let s = start.min(raw.len());
                let e = end.map_or(raw.len(), |c| c.min(raw.len()));
                raw.get(s..e).map(str::trim)
            } else {
                let s = raw.char_indices().nth(start).map(|(b, _)| b)?;
                let e = match end {
                    Some(c) => raw.char_indices().nth(c).map_or(raw.len(), |(b, _)| b),
                    None => raw.len(),
                };
                raw.get(s..e).map(str::trim)
            }
        };

        let name = field(name_idx)?;
        let status = field(status_idx)?;
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        {
            return None;
        }
        let service = service_idx.and_then(field).filter(|s| !s.is_empty());
        match classify_compose_status(status)? {
            ComposeHealth::Healthy(status_label) => healthy.push(ComposeHealthy {
                line: line_no,
                name,
                service,
                status_label,
            }),
            ComposeHealth::Attention(tier) => attention.push(ComposeAttention {
                tier,
                line: line_no,
                name,
                service,
                status,
            }),
        }
    }

    let total = attention.len() + healthy.len();
    if total < 2 {
        return None;
    }

    attention.sort_by_key(|a| (a.tier, a.line));

    let mut out = String::with_capacity(max_bytes.min(160 + attention.len() * 88 + 256));
    let _ = writeln!(
        out,
        "{label}: {total} containers ({} need attention, {} healthy) {}",
        attention.len(),
        healthy.len(),
        stdout_tag(1, lines.len())
    );
    if out.len() >= max_bytes {
        return None;
    }

    let healthy_reserve = if healthy.is_empty() { 48 } else { 180 };
    if !attention.is_empty() {
        let _ = writeln!(out, "Attention ({}):", attention.len());
        let mut shown = 0usize;
        let mut line_buf = String::with_capacity(128);
        for item in &attention {
            line_buf.clear();
            let _ = write!(line_buf, "  {}", item.name);
            if let Some(svc) = item.service
                && svc != item.name
            {
                let _ = write!(line_buf, " ({svc})");
            }
            let _ = writeln!(
                line_buf,
                "  {} {}",
                collapse_single_spaces(item.status),
                stdout_tag(item.line, item.line)
            );
            if out.len() + line_buf.len() + healthy_reserve > max_bytes {
                break;
            }
            out.push_str(&line_buf);
            shown += 1;
        }
        if shown < attention.len() {
            let rem = &attention[shown..];
            let first = rem.iter().map(|r| r.line).min().unwrap_or(1);
            let last = rem.iter().map(|r| r.line).max().unwrap_or(first);
            let note = format!(
                "  ... +{} more attention container(s) {}\n",
                rem.len(),
                stdout_tag(first, last)
            );
            if out.len() + note.len() <= max_bytes {
                out.push_str(&note);
            }
        }
    }

    if !healthy.is_empty() {
        struct HealthyGroup<'a> {
            count: usize,
            first: usize,
            last: usize,
            samples: Vec<&'a str>,
        }
        let mut groups: BTreeMap<(String, &'static str), HealthyGroup<'_>> = BTreeMap::new();
        for h in &healthy {
            let key = (compose_replica_group(h.name, h.service), h.status_label);
            groups
                .entry(key)
                .and_modify(|g| {
                    g.count += 1;
                    g.first = g.first.min(h.line);
                    g.last = g.last.max(h.line);
                    if g.samples.len() < 2 {
                        g.samples.push(h.name);
                    }
                })
                .or_insert_with(|| HealthyGroup {
                    count: 1,
                    first: h.line,
                    last: h.line,
                    samples: vec![h.name],
                });
        }

        let mut multi: Vec<((String, &'static str), HealthyGroup<'_>)> = Vec::new();
        let mut singles_by_status: BTreeMap<&'static str, HealthyGroup<'_>> = BTreeMap::new();
        for (key, group) in groups {
            if group.count >= 2 {
                multi.push((key, group));
            } else {
                let sample = group.samples[0];
                singles_by_status
                    .entry(key.1)
                    .and_modify(|sg| {
                        sg.count += 1;
                        sg.first = sg.first.min(group.first);
                        sg.last = sg.last.max(group.last);
                        if sg.samples.len() < 3 {
                            sg.samples.push(sample);
                        }
                    })
                    .or_insert_with(|| HealthyGroup {
                        count: 1,
                        first: group.first,
                        last: group.last,
                        samples: vec![sample],
                    });
            }
        }
        multi.sort_by(|a, b| b.1.count.cmp(&a.1.count).then_with(|| a.0.cmp(&b.0)));

        let _ = writeln!(out, "Healthy ({}):", healthy.len());
        let mut shown = 0usize;
        for ((group_name, status), g) in &multi {
            let line = format!(
                "  {group_name} ×{} · {status} (e.g. {}) {}\n",
                g.count,
                g.samples.join(", "),
                stdout_tag(g.first, g.last)
            );
            if out.len() + line.len() + 64 > max_bytes {
                break;
            }
            out.push_str(&line);
            shown += 1;
        }
        if shown < multi.len() {
            let rem = &multi[shown..];
            let rem_count: usize = rem.iter().map(|(_, g)| g.count).sum();
            let first = rem.iter().map(|(_, g)| g.first).min().unwrap_or(1);
            let last = rem.iter().map(|(_, g)| g.last).max().unwrap_or(first);
            let note = format!(
                "  ... +{} more healthy group(s) ({rem_count} containers) {}\n",
                rem.len(),
                stdout_tag(first, last)
            );
            if out.len() + note.len() <= max_bytes {
                out.push_str(&note);
            }
        }
        for (status, sg) in &singles_by_status {
            let line = if sg.count == 1 {
                format!(
                    "  {} · {status} {}\n",
                    sg.samples[0],
                    stdout_tag(sg.first, sg.last)
                )
            } else {
                let ellipsis = if sg.count > sg.samples.len() {
                    ", …"
                } else {
                    ""
                };
                format!(
                    "  {} ×{} ({}{ellipsis}) {}\n",
                    status,
                    sg.count,
                    sg.samples.join(", "),
                    stdout_tag(sg.first, sg.last)
                )
            };
            if out.len() + line.len() <= max_bytes {
                out.push_str(&line);
            }
        }
    }

    (out.len() <= max_bytes).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kubectl_describe_preserves_unhealthy_state_and_folds_boilerplate() {
        let last_applied = format!(
            "{{\"apiVersion\":\"v1\",\"kind\":\"Pod\",\"metadata\":{{\"name\":\"api-7f8d\"}},\"spec\":{{\"containers\":[{{\"name\":\"app\",\"env\":[{}]}}]}}}}",
            (0..60)
                .map(|i| format!("{{\"name\":\"VAR_{i}\",\"value\":\"payload-value-{i:04}\"}}"))
                .collect::<Vec<_>>()
                .join(",")
        );
        let mut raw = format!(
            "\
Name:             api-7f8d9c6b5-abcde
Namespace:        prod
Priority:         0
Service Account:  api-sa
Node:             worker-node-03/10.0.1.42
Start Time:       Wed, 25 Nov 2026 10:00:00 +0000
Labels:           app=api
                  pod-template-hash=7f8d9c6b5
                  tier=backend
                  version=v2.4.1
Annotations:      cni.projectcalico.org/podIP: 10.244.1.5/32
                  kubectl.kubernetes.io/last-applied-configuration: {last_applied}
                  prometheus.io/port: 9090
                  prometheus.io/scrape: true
Status:           Running
IP:               10.244.1.5
IPs:
  IP:           10.244.1.5
Controlled By:    ReplicaSet/api-7f8d9c6b5
Containers:
  app:
    Container ID:   containerd://1234567890abcdef
    Image:          ghcr.io/acme/api:v2.4.1
    Port:           8080/TCP
    State:          Waiting
      Reason:       CrashLoopBackOff
    Last State:     Terminated
      Reason:       OOMKilled
      Exit Code:    137
      Started:      Wed, 25 Nov 2026 10:04:00 +0000
      Finished:     Wed, 25 Nov 2026 10:04:12 +0000
    Ready:          False
    Restart Count:  7
    Limits:
      memory:  256Mi
    Environment:
"
        );
        for i in 0..40 {
            let _ = writeln!(raw, "      APP_SETTING_{i:02}:  value-{i:04}");
        }
        raw.push_str(
            "    Mounts:
      /etc/config from app-config (ro)
      /var/run/secrets/kubernetes.io/serviceaccount from kube-api-access-xyz (ro)
  sidecar:
    Container ID:   containerd://abcdef1234567890
    Image:          envoyproxy/envoy:v1.31.0
    State:          Running
      Started:      Wed, 25 Nov 2026 10:00:05 +0000
    Ready:          True
    Restart Count:  0
    Environment:
      ENVOY_LOG_LEVEL:  info
    Mounts:
      /etc/envoy from envoy-cfg (ro)
Conditions:
  Type                        Status
  PodReadyToStartContainers   True 
  Initialized                 True 
  Ready                       False 
  ContainersReady             False 
  PodScheduled                True 
Volumes:
  app-config:
    Type:      ConfigMap (a volume populated by a ConfigMap)
    Name:      api-config
  envoy-cfg:
    Type:      ConfigMap (a volume populated by a ConfigMap)
    Name:      envoy-config
  kube-api-access-xyz:
    Type:                    Projected (a volume that contains injected data)
    TokenExpirationSeconds:  3607
Events:
  Type     Reason     Age                From               Message
  ----     ------     ----               ----               -------
  Normal   Scheduled  10m                default-scheduler  Successfully assigned prod/api-7f8d9c6b5-abcde to worker-node-03
  Normal   Pulled     9m                 kubelet            Container image \"ghcr.io/acme/api:v2.4.1\" already present on machine
  Normal   Created    9m                 kubelet            Created container app
  Normal   Started    9m                 kubelet            Started container app
  Warning  BackOff    2m (x18 over 8m)   kubelet            Back-off restarting failed container app in pod api-7f8d9c6b5-abcde
",
        );

        let view = format(
            &["kubectl", "describe", "pod", "api-7f8d9c6b5-abcde"],
            &raw,
            4096,
        )
        .expect("kubectl describe compacted");
        let reduction_pct = (raw.len() - view.len()) * 100 / raw.len();
        assert!(
            reduction_pct >= 70,
            "expected >=70% reduction, got {reduction_pct}% ({} -> {})\n{view}",
            raw.len(),
            view.len()
        );
        // Identity preserved.
        assert!(view.contains("Name: api-7f8d9c6b5-abcde"), "{view}");
        assert!(view.contains("Namespace: prod"), "{view}");
        assert!(
            view.contains("Controlled By: ReplicaSet/api-7f8d9c6b5"),
            "{view}"
        );
        // Unhealthy container preserved verbatim (Wait/CrashLoopBackOff/OOMKilled/Exit Code 137/Restart Count 7).
        assert!(view.contains("CrashLoopBackOff"), "{view}");
        assert!(view.contains("OOMKilled"), "{view}");
        assert!(view.contains("Exit Code: 137"), "{view}");
        assert!(view.contains("Restart Count: 7"), "{view}");
        // Healthy container collapsed to 1 line.
        assert!(
            view.contains("sidecar: Running, Ready=True, Restarts=0 (envoyproxy/envoy:v1.31.0)"),
            "{view}"
        );
        // Boilerplate folded with exact pointers.
        assert!(
            view.contains(
                "Annotations: 4 entries (includes last-applied-configuration) [stdout:11-14]"
            ),
            "{view}"
        );
        assert!(view.contains("Environment: 40 vars [stdout:"), "{view}");
        assert!(view.contains("Volumes: 3 volumes [stdout:"), "{view}");
        // Non-True conditions kept verbatim; True conditions folded.
        assert!(view.contains("Ready  False"), "{view}");
        assert!(view.contains("ContainersReady  False"), "{view}");
        assert!(view.contains("(+3 healthy [stdout:"), "{view}");
        // Warning event verbatim; Normal events folded.
        assert!(view.contains("Warning  BackOff"), "{view}");
        assert!(view.contains("Normal events: 4 [stdout:"), "{view}");
        assert!(!view.contains("APP_SETTING_20"), "{view}");

        // Error output from kubectl is declined so it stays verbatim.
        let err = "Error from server (NotFound): pods \"missing\" not found\n";
        assert!(format(&["kubectl", "describe", "pod", "missing"], err, 4096).is_none());
    }

    #[test]
    fn gh_pr_checks_and_run_view_and_lists_compact_with_zero_failure_loss() {
        // 1. `gh pr checks`
        let mut checks = String::new();
        for i in 1..=32 {
            let _ = writeln!(
                checks,
                "ci / check-{i:02}\tpass\t{}s\thttps://github.com/acme/repo/actions/runs/99/job/{i}",
                10 + i
            );
        }
        checks.push_str(
            "ci / unit-tests\tfail\t2m14s\thttps://github.com/acme/repo/actions/runs/99/job/33\n",
        );
        checks.push_str(
            "ci / build-macos\tpending\t0\thttps://github.com/acme/repo/actions/runs/99/job/34\n",
        );
        checks.push_str("ci / deploy-preview\tskipping\t0\thttps://github.com/acme/repo/actions/runs/99/job/35\n");

        let checks_view = format(&["gh", "pr", "checks", "42"], &checks, 2048).unwrap();
        let checks_pct = (checks.len() - checks_view.len()) * 100 / checks.len();
        assert!(
            checks_pct >= 80,
            "expected >=80% reduction, got {checks_pct}% ({} -> {})\n{checks_view}",
            checks.len(),
            checks_view.len()
        );
        assert!(
            checks_view.contains("32 passed [stdout:1-32]"),
            "{checks_view}"
        );
        assert!(checks_view.contains("ci / unit-tests  fail  2m14s  https://github.com/acme/repo/actions/runs/99/job/33 [stdout:33]"), "{checks_view}");
        assert!(
            checks_view.contains("ci / build-macos  pending"),
            "{checks_view}"
        );
        assert!(
            checks_view.contains("ci / deploy-preview  skipping"),
            "{checks_view}"
        );
        assert!(
            format(
                &["gh", "pr", "checks", "42", "--json", "name"],
                &checks,
                2048
            )
            .is_none()
        );

        // 2. `gh run view`
        let mut run_view_raw = String::from(
            "X main CI · 1234567890\nTriggered via push about 5 minutes ago\n\nJOBS\n",
        );
        for i in 1..=14 {
            let _ = writeln!(run_view_raw, "✓ build-target-{i:02} in 1m10s (ID {i}00)");
            let _ = writeln!(run_view_raw, "  ✓ Set up job");
            let _ = writeln!(run_view_raw, "  ✓ Run actions/checkout@v4");
            let _ = writeln!(run_view_raw, "  ✓ Build");
            let _ = writeln!(run_view_raw, "  ✓ Complete job");
        }
        run_view_raw.push_str(
            "\
X test (ubuntu-latest) in 2m45s (ID 9999)
  ✓ Set up job
  ✓ Run actions/checkout@v4
  ✓ Install dependencies
  X Run integration tests
  - Upload coverage
  ✓ Post Run actions/checkout@v4
  ✓ Complete job

ANNOTATIONS
X Process completed with exit code 1.
test (ubuntu-latest): .github#L1

View this run on GitHub: https://github.com/acme/repo/actions/runs/1234567890
",
        );
        let rv = format(&["gh", "run", "view", "1234567890"], &run_view_raw, 2048).unwrap();
        let rv_pct = (run_view_raw.len() - rv.len()) * 100 / run_view_raw.len();
        assert!(
            rv_pct >= 70,
            "expected >=70% reduction, got {rv_pct}% ({} -> {})\n{rv}",
            run_view_raw.len(),
            rv.len()
        );
        assert!(rv.contains("✓ 14 passed jobs [stdout:5-74]"), "{rv}");
        assert!(
            rv.contains("X test (ubuntu-latest) in 2m45s (ID 9999) [stdout:75-82]"),
            "{rv}"
        );
        assert!(rv.contains("  ✓ 3 passed steps [stdout:76-78]"), "{rv}");
        assert!(rv.contains("  X Run integration tests [stdout:79]"), "{rv}");
        assert!(rv.contains("  - Upload coverage [stdout:80]"), "{rv}");
        assert!(rv.contains("X Process completed with exit code 1."), "{rv}");
        assert!(
            format(
                &["gh", "run", "view", "1234567890", "--log-failed"],
                &run_view_raw,
                2048
            )
            .is_none()
        );

        // 3. `gh pr list` / `glab mr list`
        let mut prs = String::from(
            "Showing 50 of 120 open pull requests in acme/widget\n\nID      TITLE                                                      BRANCH                          CREATED AT\n",
        );
        for i in 1..=50 {
            let _ = writeln!(
                prs,
                "#{:<6} {:<58} {:<31} about {} hours ago",
                500 + i,
                format!("feat(api): add paginated cursor support step {i}"),
                format!("feat/cursor-page-{i:02}"),
                i
            );
        }
        let pr_view = format(&["gh", "pr", "list"], &prs, 1200).unwrap();
        assert!(pr_view.len() <= 1200, "len={}: {pr_view}", pr_view.len());
        assert!(
            pr_view.contains("#501  feat(api): add paginated cursor support step 1"),
            "{pr_view}"
        );
        assert!(pr_view.contains("more items [stdout:"), "{pr_view}");
    }

    #[test]
    fn security_audits_group_and_compact_npm_pnpm_yarn_and_cargo_with_zero_loss() {
        // 1. pnpm/yarn box-art audit with repeated dependency paths for the same advisory.
        let mut pnpm_raw = String::new();
        for i in 0..10 {
            let _ = write!(
                pnpm_raw,
                "\
┌───────────────┬──────────────────────────────────────────────────────────────┐
│ high          │ Prototype Pollution in lodash                                │
├───────────────┼──────────────────────────────────────────────────────────────┤
│ Package       │ lodash                                                       │
├───────────────┼──────────────────────────────────────────────────────────────┤
│ Patched in    │ >=4.17.21                                                    │
├───────────────┼──────────────────────────────────────────────────────────────┤
│ Dependency of │ service-{i:02}                                                   │
├───────────────┼──────────────────────────────────────────────────────────────┤
│ Path          │ service-{i:02} > express > body-parser > lodash                  │
├───────────────┼──────────────────────────────────────────────────────────────┤
│ More info     │ https://github.com/advisories/GHSA-jf85-cpcp-j695            │
└───────────────┴──────────────────────────────────────────────────────────────┘
"
            );
        }
        pnpm_raw.push_str(
            "\
┌───────────────┬──────────────────────────────────────────────────────────────┐
│ critical      │ Remote Code Execution in minimist                            │
├───────────────┼──────────────────────────────────────────────────────────────┤
│ Package       │ minimist                                                     │
├───────────────┼──────────────────────────────────────────────────────────────┤
│ Patched in    │ >=1.2.6                                                      │
├───────────────┼──────────────────────────────────────────────────────────────┤
│ Dependency of │ cli-core                                                     │
├───────────────┼──────────────────────────────────────────────────────────────┤
│ Path          │ cli-core > optimist > minimist                               │
├───────────────┼──────────────────────────────────────────────────────────────┤
│ More info     │ https://github.com/advisories/GHSA-xvch-5gv4-984h            │
└───────────────┴──────────────────────────────────────────────────────────────┘
11 vulnerabilities found
",
        );
        let pnpm_view = format(&["pnpm", "audit"], &pnpm_raw, 2048).unwrap();
        let ratio = pnpm_raw.len() / pnpm_view.len().max(1);
        assert!(
            ratio >= 20,
            "expected >=20x cut on pnpm box audit, got {ratio}x ({} -> {})\n{pnpm_view}",
            pnpm_raw.len(),
            pnpm_view.len()
        );
        let crit_pos = pnpm_view
            .find("[critical] minimist (GHSA-xvch-5gv4-984h)")
            .unwrap();
        let high_pos = pnpm_view
            .find("[high] lodash (GHSA-jf85-cpcp-j695)")
            .unwrap();
        assert!(
            crit_pos < high_pos,
            "critical must sort before high: {pnpm_view}"
        );
        assert!(pnpm_view.contains("(×10 paths)"), "{pnpm_view}");
        assert!(pnpm_view.contains("fix: >=4.17.21"), "{pnpm_view}");
        assert!(pnpm_view.contains("fix: >=1.2.6"), "{pnpm_view}");
        assert!(format(&["pnpm", "audit", "--fix"], &pnpm_raw, 2048).is_none());

        // 2. npm v7+ block format
        let npm_raw = "\
# npm audit report

minimist  <1.2.6
Severity: critical
Prototype Pollution in minimist - https://github.com/advisories/GHSA-xvch-5gv4-984h
fix available via `npm audit fix --force`
node_modules/minimist
  mkdirp  0.4.1 - 0.5.1
  Depends on vulnerable versions of minimist
  node_modules/mkdirp
    webpack-bundle  1.0.0 - 2.3.0
    Depends on vulnerable versions of mkdirp
    node_modules/webpack-bundle

qs  6.7.0 - 6.10.2
Severity: moderate
qs vulnerable to Prototype Pollution - https://github.com/advisories/GHSA-hrpp-h998-j3pp
fix available via `npm audit fix`
node_modules/qs
  express  4.17.0 - 4.18.1
  Depends on vulnerable versions of qs
  node_modules/express

2 vulnerabilities (1 moderate, 1 critical)
";
        let npm_view = format(&["npm", "audit"], npm_raw, 2048).unwrap();
        assert!(npm_view.len() < npm_raw.len());
        assert!(
            npm_view.contains("[critical] minimist <1.2.6 (GHSA-xvch-5gv4-984h)"),
            "{npm_view}"
        );
        assert!(
            npm_view.contains("[moderate] qs 6.7.0 - 6.10.2 (GHSA-hrpp-h998-j3pp)"),
            "{npm_view}"
        );
        assert!(format(&["npm", "audit", "fix"], npm_raw, 2048).is_none());

        // 3. cargo audit
        let mut cargo_raw = String::from(
            "\
    Fetching advisory database from `https://github.com/RustSec/advisory-db.git`
      Loaded 712 security advisories (from /home/dev/.cargo/advisory-db)
    Updating crates.io index
    Scanning Cargo.lock for vulnerabilities (312 crate dependencies)
Crate:     openssl
Version:   0.10.45
Title:     Use-after-free in SSL_select_next_proto
Date:      2024-04-09
ID:        RUSTSEC-2024-0357
URL:       https://rustsec.org/advisories/RUSTSEC-2024-0357
Severity:  7.5 (high)
Solution:  Upgrade to >=0.10.66
Dependency tree:
openssl 0.10.45
",
        );
        for i in 0..25 {
            let _ = writeln!(cargo_raw, "├── crate-dep-{i:02} 1.0.{i}");
            let _ = writeln!(cargo_raw, "│   └── app-service-{i:02} 0.1.0");
        }
        cargo_raw.push_str(
            "\nCrate:     atty
Version:   0.2.14
Warning:   unmaintained
Title:     Potential unmaintained crate
Date:      2021-11-18
ID:        RUSTSEC-2021-0145
URL:       https://rustsec.org/advisories/RUSTSEC-2021-0145
Dependency tree:
atty 0.2.14
└── clap 3.2.25
    └── app 0.1.0

error: 1 vulnerability found!
warning: 1 allowed warning found
",
        );
        let cargo_view = format(&["cargo", "audit"], &cargo_raw, 2048).unwrap();
        let cargo_pct = (cargo_raw.len() - cargo_view.len()) * 100 / cargo_raw.len();
        assert!(
            cargo_pct >= 80,
            "expected >=80% reduction, got {cargo_pct}% ({} -> {})\n{cargo_view}",
            cargo_raw.len(),
            cargo_view.len()
        );
        assert!(
            cargo_view.contains("[high] openssl 0.10.45 (RUSTSEC-2024-0357)"),
            "{cargo_view}"
        );
        assert!(
            cargo_view.contains("fix: Upgrade to >=0.10.66"),
            "{cargo_view}"
        );
        assert!(
            cargo_view.contains("[warning:unmaintained] atty 0.2.14 (RUSTSEC-2021-0145)"),
            "{cargo_view}"
        );
        assert!(
            cargo_view.contains("error: 1 vulnerability found!"),
            "{cargo_view}"
        );
        assert!(format(&["cargo", "audit", "fix"], &cargo_raw, 2048).is_none());
    }

    #[test]
    fn terraform_state_list_outdated_and_pip_lists_compact_accurately() {
        // 1. terraform state list
        let mut tf = String::new();
        for i in 0..12 {
            let _ = writeln!(tf, "aws_instance.web[{i}]");
        }
        for i in 0..16 {
            let _ = writeln!(tf, "module.network.aws_subnet.private[{i}]");
        }
        for i in 0..4 {
            let _ = writeln!(tf, "module.network.aws_route_table.rt[{i}]");
        }
        tf.push_str("data.aws_ami.ubuntu\n");
        tf.push_str("aws_s3_bucket.assets\n");

        let tf_view = format(&["terraform", "state", "list"], &tf, 1024).unwrap();
        let tf_pct = (tf.len() - tf_view.len()) * 100 / tf.len();
        assert!(
            tf_pct >= 75,
            "expected >=75% reduction, got {tf_pct}% ({} -> {})\n{tf_view}",
            tf.len(),
            tf_view.len()
        );
        assert!(
            tf_view.contains("module.network.aws_subnet ×16 [stdout:13-28]"),
            "{tf_view}"
        );
        assert!(
            tf_view.contains("aws_instance ×12 [stdout:1-12]"),
            "{tf_view}"
        );
        assert!(
            tf_view.contains("module.network.aws_route_table ×4 [stdout:29-32]"),
            "{tf_view}"
        );
        assert!(
            tf_view.contains("aws_s3_bucket.assets [stdout:34]"),
            "{tf_view}"
        );

        // 2. npm / cargo outdated
        let mut outdated = String::from(
            "Package                    Current   Wanted    Latest    Location                          Depended by\n",
        );
        outdated.push_str("react                      17.0.2    17.0.2    18.3.1    node_modules/react                app\n");
        outdated.push_str("typescript                 4.9.5     4.9.5     5.6.3     node_modules/typescript           app\n");
        for i in 0..20 {
            let _ = writeln!(
                outdated,
                "pkg-minor-{i:02}               1.{i}.0     1.25.0    1.25.0    node_modules/pkg-minor-{i:02}         app"
            );
        }
        for i in 0..10 {
            let _ = writeln!(
                outdated,
                "pkg-patch-{i:02}               2.1.{i}     2.1.20    2.1.20    node_modules/pkg-patch-{i:02}         app"
            );
        }
        let out_view = format(&["npm", "outdated"], &outdated, 1200).unwrap();
        assert!(out_view.len() <= 1200, "{out_view}");
        assert!(
            out_view.contains("npm outdated: 32 packages (2 major, 20 minor, 10 patch)"),
            "{out_view}"
        );
        assert!(
            out_view.contains("react 17.0.2 -> 18.3.1 [stdout:2]"),
            "{out_view}"
        );
        assert!(
            out_view.contains("typescript 4.9.5 -> 5.6.3 [stdout:3]"),
            "{out_view}"
        );

        // 3. pip list & pip freeze
        let mut pip_list = String::from(
            "Package                      Version\n---------------------------- -----------\n",
        );
        pip_list.push_str("local-app                    0.1.0       /workspace/app\n");
        for i in 0..80 {
            let _ = writeln!(
                pip_list,
                "python-package-{i:03}           1.{}.{}",
                i % 10,
                i % 5
            );
        }
        let pl_view = format(&["pip", "list"], &pip_list, 1200).unwrap();
        assert!(pl_view.len() <= 1200, "len={}: {pl_view}", pl_view.len());
        assert!(
            pl_view.contains("local-app==0.1.0 (/workspace/app) [stdout:3]"),
            "{pl_view}"
        );
        assert!(pl_view.contains("more packages [stdout:"), "{pl_view}");

        let mut pip_freeze = String::from("-e git+https://github.com/acme/lib.git@abc#egg=lib\n");
        for i in 0..100 {
            let _ = writeln!(pip_freeze, "dep-package-{i:03}==2.{}.{i}", i % 7);
        }
        let pf_view = format(&["pip3", "freeze"], &pip_freeze, 900).unwrap();
        assert!(pf_view.len() <= 900, "len={}: {pf_view}", pf_view.len());
        assert!(
            pf_view.contains("-e git+https://github.com/acme/lib.git@abc#egg=lib [stdout:1]"),
            "{pf_view}"
        );
        assert!(pf_view.contains("more packages [stdout:"), "{pf_view}");

        // 4. cargo outdated + glab mr list + oc describe + yarn audit (ASCII box)
        let cargo_outdated = "\
Name                 Project  Compat   Latest   Kind    Platform
----                 -------  ------   ------   ----    --------
clap                 3.2.25   3.2.25   4.5.20   Normal  ---
serde                1.0.180  1.0.210  1.0.210  Normal  ---
tokio                1.32.0   1.41.0   1.41.0   Normal  ---
anyhow               1.0.70   1.0.93   1.0.93   Normal  ---
thiserror            1.0.50   1.0.65   2.0.3    Normal  ---
regex                1.10.2   1.11.1   1.11.1   Normal  ---
";
        let co_view = format(&["cargo", "outdated"], cargo_outdated, 1024).unwrap();
        assert!(
            co_view.contains("cargo outdated: 6 packages (2 major, 2 minor, 2 patch)"),
            "{co_view}"
        );
        assert!(
            co_view.contains("clap 3.2.25 -> 4.5.20 [stdout:3]"),
            "{co_view}"
        );
        assert!(
            co_view.contains("thiserror 1.0.50 -> 2.0.3 [stdout:7]"),
            "{co_view}"
        );
        assert!(
            format(
                &["cargo", "outdated", "--format", "json"],
                cargo_outdated,
                1024
            )
            .is_none()
        );

        let mut mrs = String::from("Showing 30 open merge requests in acme/widget\n\n");
        for i in 1..=30 {
            let _ = writeln!(
                mrs,
                "!{:<5}  {:<55}  (main) <- (feat/mr-{i:02})",
                100 + i,
                format!("fix(billing): handle retry edge case {i}")
            );
        }
        let mr_view = format(&["glab", "mr", "list"], &mrs, 900).unwrap();
        assert!(mr_view.len() <= 900, "{mr_view}");
        assert!(
            mr_view.contains("!101  fix(billing): handle retry edge case 1"),
            "{mr_view}"
        );
        assert!(mr_view.contains("more items [stdout:"), "{mr_view}");

        let mut yarn_raw = String::new();
        for i in 0..6 {
            let _ = write!(
                yarn_raw,
                "\
+---------------+--------------------------------------------------------------+
| high          | Regular Expression Denial of Service in semver               |
+---------------+--------------------------------------------------------------+
| Package       | semver                                                       |
+---------------+--------------------------------------------------------------+
| Patched in    | >=7.5.2                                                      |
+---------------+--------------------------------------------------------------+
| Dependency of | tool-{i:02}                                                      |
+---------------+--------------------------------------------------------------+
| More info     | https://github.com/advisories/GHSA-c2qf-rxjj-qqgw            |
+---------------+--------------------------------------------------------------+
"
            );
        }
        yarn_raw.push_str("6 vulnerabilities found\n");
        let yarn_view = format(&["yarn", "audit"], &yarn_raw, 1024).unwrap();
        assert!(
            yarn_view.contains("[high] semver (GHSA-c2qf-rxjj-qqgw)"),
            "{yarn_view}"
        );
        assert!(yarn_view.contains("(×6 paths)"), "{yarn_view}");
        assert!(yarn_view.len() * 15 < yarn_raw.len(), "{yarn_view}");
    }

    #[test]
    fn gh_pr_view_folds_boilerplate_and_bot_comments_preserving_metadata_and_human_reviews() {
        let raw = "\
title:\tfeat(billing): support multi-currency invoices
state:\tOPEN
author:\talice
labels:\tenhancement, billing
assignees:\talice, bob
reviewers:\tcarol (APPROVED), dave (CHANGES_REQUESTED)
projects:\t
milestone:\tv2.4
number:\t482
url:\thttps://github.com/acme/widget/pull/482
additions:\t312
deletions:\t48
--
<!--
PR Template Instructions:
Please fill out all sections below and delete unused options before merging.
Remember to link related issues and attach screenshots when UI changes.
-->
[![CI](https://github.com/acme/widget/actions/workflows/ci.yml/badge.svg)](https://github.com/acme/widget/actions) [![Coverage](https://img.shields.io/codecov/c/github/acme/widget)](https://codecov.io/gh/acme/widget)
[![License](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE) [![Docs](https://img.shields.io/badge/docs-passing-brightgreen.svg)](https://docs.example.com)

## Summary
Adds zero-decimal currency handling for JPY and KRW invoices.

```html
<!-- Keep code-fenced HTML comment verbatim -->
<details><summary>Keep fenced details</summary></details>
```

<details>
<summary>Benchmark & Migration Logs</summary>

Running 24 migration checks...
Step 1: verified USD rounding
Step 2: verified JPY rounding
Step 3: verified EUR rounding
Step 4: verified KRW rounding
Step 5: verified GBP rounding
Step 6: verified CHF rounding
</details>

## Type of change
- [x] Bug fix / feature with unit tests
- [ ] Breaking change (fix or feature that would cause existing functionality to change)
- [ ] Documentation update only
- [ ] Performance refactor without behavior change
- [ ] CI / workflow configuration update
- [ ] Dependency version bump
- [ ] Security backport
--
author:\tcodecov[bot]
association:\tnone
edited:\tfalse
status:\tnone
--
<!-- codecov-comment -->
[![codecov](https://codecov.io/gh/acme/widget/branch/main/graph/badge.svg)](https://codecov.io/gh/acme/widget)
## [Codecov](https://app.codecov.io/gh/acme/widget/pull/482) Report
Patch coverage is 94.2% with 3 missing lines.
| File | Coverage |
| --- | --- |
| src/billing.rs | 95.0% |
| src/currency.rs | 93.4% |
<details><summary>Additional details</summary>
verbose table row 1
verbose table row 2
verbose table row 3
</details>
--
author:\tvercel[bot]
association:\tnone
edited:\tfalse
status:\tnone
--
The latest updates on your projects. Learn more about Vercel for Git.
| Name | Status | Preview | Updated |
| --- | --- | --- | --- |
| widget-web | Ready | https://widget-preview.vercel.app | Nov 25, 2026 |
| widget-docs | Ready | https://widget-docs.vercel.app | Nov 25, 2026 |
--
author:\tcarol
association:\tmember
edited:\tfalse
status:\tAPPROVED
--
Looks clean! One small note: please double-check negative credit memos in JPY.
";

        assert_eq!(kind_tag(&["gh", "pr", "view", "482"]), Some("forge_view"));
        let view = format(&["gh", "pr", "view", "482", "--comments"], raw, 4096).unwrap();
        assert!(
            view.len() < raw.len(),
            "expected compaction: {} vs {}",
            view.len(),
            raw.len()
        );
        assert!(view.len() <= 4096, "{view}");

        // 100% metadata preservation.
        for must_keep in [
            "title: feat(billing): support multi-currency invoices",
            "state: OPEN",
            "author: alice",
            "labels: enhancement, billing",
            "reviewers: carol (APPROVED), dave (CHANGES_REQUESTED)",
            "url: https://github.com/acme/widget/pull/482",
            "Adds zero-decimal currency handling for JPY and KRW invoices.",
            "<!-- Keep code-fenced HTML comment verbatim -->",
            "- [x] Bug fix / feature with unit tests",
            "carol (APPROVED)",
            "Looks clean! One small note: please double-check negative credit memos in JPY.",
        ] {
            assert!(
                view.contains(must_keep),
                "missing `{must_keep}` in:\n{view}"
            );
        }

        // Boilerplate folded with exact `[stdout:A-B]` pointers.
        assert!(
            view.contains("[folded HTML comment (5 lines) [stdout:14-18]]"),
            "{view}"
        );
        assert!(
            view.contains("[folded 2 badge/image lines [stdout:19-20]]"),
            "{view}"
        );
        assert!(
            view.contains(
                "[folded <details>: \"Benchmark & Migration Logs\" (11 lines) [stdout:30-40]]"
            ),
            "{view}"
        );
        assert!(
            view.contains("[folded 6 unchecked checklist items [stdout:44-49]]"),
            "{view}"
        );
        assert!(
            view.contains("- bot: codecov[bot] — Patch coverage is 94.2% with 3 missing lines. (18 lines) [stdout:51-68]"),
            "{view}"
        );
        assert!(
            view.contains("- bot: vercel[bot] — widget-web | Ready | https://widget-preview.vercel.app | Nov 25, 2026 (10 lines) [stdout:70-79]"),
            "{view}"
        );

        // Machine / web / help flags are declined.
        for declined in [
            &["gh", "pr", "view", "482", "--json", "title,body"][..],
            &["gh", "pr", "view", "482", "--jq", ".title"][..],
            &["gh", "pr", "view", "482", "--template", "{{.title}}"][..],
            &["gh", "pr", "view", "482", "--web"][..],
            &["gh", "pr", "view", "482", "-w"][..],
            &["gh", "pr", "view", "--help"][..],
        ] {
            assert_eq!(kind_tag(declined), None, "{declined:?}");
            assert!(format(declined, raw, 4096).is_none(), "{declined:?}");
        }
    }

    #[test]
    fn gh_issue_view_and_glab_mr_view_tty_compact_and_honor_budget() {
        // 1. `glab mr view` TTY format with bots, details, badges, and human reviewer.
        let mut glab_mr = String::from(
            "\
open • opened by bob 2 hours ago
fix(auth): rotate expired refresh tokens !128
Source branch: fix/token-rotation -> main
Labels: security, auth
Reviewers: dave (Approved)

<!-- gitlab MR template instructions
Please verify all rollout steps before merging to production.
-->
<details>
<summary>Automated SonarCloud Analysis Table</summary>
",
        );
        for i in 1..=25 {
            let _ = writeln!(
                glab_mr,
                "| src/auth/mod_{i:02}.rs | 0 bugs | 0 hotspots | A |"
            );
        }
        glab_mr.push_str(
            "\
</details>

Fixes token reuse race condition when two refresh calls overlap.

github-actions[bot] • 1 hour ago •
  [![Build](https://img.shields.io/badge/build-passing-brightgreen.svg)](https://ci.example.com)
  Automated CI matrix completed: 48 jobs passed across linux/macOS.
  More details in workflow summary table...
  Row 1 of 48
  Row 2 of 48
  Row 3 of 48

dave (Maintainer) • 20 minutes ago •
  LGTM — tested locally with concurrent token refresh requests.

View this merge request on GitLab: https://gitlab.com/acme/widget/-/merge_requests/128
",
        );

        assert_eq!(kind_tag(&["glab", "mr", "view", "128"]), Some("forge_view"));
        assert_eq!(
            kind_tag(&["glab", "issue", "view", "7"]),
            Some("forge_view")
        );
        assert_eq!(kind_tag(&["gh", "issue", "view", "7"]), Some("forge_view"));
        assert_eq!(kind_tag(&["glab", "mr", "view", "128", "-F", "json"]), None);
        assert_eq!(kind_tag(&["glab", "mr", "view", "128", "-w"]), None);

        let view = format(&["glab", "mr", "view", "128", "--comments"], &glab_mr, 2048).unwrap();
        assert!(view.len() <= 2048, "{view}");
        assert!(
            view.len() * 2 < glab_mr.len(),
            "expected >=50% compaction: {} vs {}\n{view}",
            view.len(),
            glab_mr.len()
        );
        for must_keep in [
            "fix(auth): rotate expired refresh tokens !128",
            "Source branch: fix/token-rotation -> main",
            "Labels: security, auth",
            "Reviewers: dave (Approved)",
            "Fixes token reuse race condition",
            "dave (Maintainer) • 20 minutes ago",
            "LGTM — tested locally with concurrent token refresh requests.",
            "https://gitlab.com/acme/widget/-/merge_requests/128",
        ] {
            assert!(
                view.contains(must_keep),
                "missing `{must_keep}` in:\n{view}"
            );
        }
        assert!(view.contains("[folded HTML comment"), "{view}");
        assert!(
            view.contains("[folded <details>: \"Automated SonarCloud Analysis Table\""),
            "{view}"
        );
        assert!(view.contains("- bot: github-actions[bot]"), "{view}");

        // 2. Tight `max_bytes` strictly enforced while preserving header, human comment & URL.
        let tight = format(&["glab", "mr", "view", "128", "--comments"], &glab_mr, 650).unwrap();
        assert!(tight.len() <= 650, "len={}: {tight}", tight.len());
        assert!(
            tight.contains("fix(auth): rotate expired refresh tokens !128"),
            "{tight}"
        );
        assert!(tight.contains("LGTM — tested locally"), "{tight}");
        assert!(
            tight.contains("https://gitlab.com/acme/widget/-/merge_requests/128"),
            "{tight}"
        );

        // 3. `gh issue view` with unchecked issue template checklist & dependabot comment.
        let issue = "\
title:\tMemory spike during large workspace indexing
state:\tOPEN
author:\teve
labels:\tbug, performance
number:\t917
url:\thttps://github.com/acme/widget/issues/917
--
<!-- Please provide reproduction steps and environment info -->
Indexing a 50k-file monorepo spikes RSS to 2.4 GB.

- [ ] Tested on Windows
- [ ] Tested on macOS
- [ ] Tested on Alpine musl
- [ ] Reproduced with --no-cache
- [ ] Attached flamegraph
--
author:\tsonarcloud[bot]
association:\tnone
edited:\tfalse
status:\tnone
--
[![Quality Gate Passed](https://sonarcloud.io/images/project_badges/sonarcloud-white.svg)](https://sonarcloud.io)
Quality Gate Passed: 0 new bugs, 0 vulnerabilities.
Extra automated report details line 1
Extra automated report details line 2
Extra automated report details line 3
";
        let issue_view =
            format(&["gh", "issue", "view", "917", "--comments"], issue, 2048).unwrap();
        assert!(issue_view.len() < issue.len(), "{issue_view}");
        assert!(
            issue_view.contains("title: Memory spike during large workspace indexing"),
            "{issue_view}"
        );
        assert!(
            issue_view.contains("[folded 5 unchecked checklist items"),
            "{issue_view}"
        );
        assert!(
            issue_view.contains("- bot: sonarcloud[bot] — Quality Gate Passed"),
            "{issue_view}"
        );

        // 4. Unrecognized JSON or plain error text is cleanly declined.
        assert!(
            format(
                &["gh", "pr", "view", "1"],
                r#"{"title":"x","state":"OPEN"}"#,
                1024
            )
            .is_none()
        );
        assert!(
            format(
                &["gh", "pr", "view", "1"],
                "no pull requests found for branch\n",
                1024
            )
            .is_none()
        );
    }

    #[test]
    fn pins_failing_pending_and_critical_rows_at_top_with_ansi_parity() {
        // 1. `gh run view`: scattered passing jobs around failing + pending jobs under ANSI escapes.
        let mut run_raw =
            String::from("\x1b[31mX\x1b[0m main CI · 4242\nTriggered via push 2m ago\n\nJOBS\n");
        for i in 1..=6 {
            let _ = writeln!(run_raw, "\x1b[32m✓\x1b[0m lint-{i:02} in 12s (ID {i}01)");
            let _ = writeln!(run_raw, "  ✓ Checkout");
            let _ = writeln!(run_raw, "  ✓ Run linter");
        }
        run_raw.push_str(
            "\x1b[33m*\x1b[0m deploy-staging in 0s (ID 800)\n  ✓ Checkout\n  * Wait for approval\n",
        );
        for i in 7..=12 {
            let _ = writeln!(run_raw, "\x1b[32m✓\x1b[0m unit-{i:02} in 45s (ID {i}01)");
            let _ = writeln!(run_raw, "  ✓ Checkout");
            let _ = writeln!(run_raw, "  ✓ Test");
        }
        run_raw.push_str(
            "\x1b[31mX\x1b[0m e2e-suite in 3m10s (ID 900)\n  ✓ Checkout\n  X Run e2e\n  - Upload trace\n\nANNOTATIONS\nX Process completed with exit code 1.\n",
        );

        let rv = format(&["gh", "run", "view", "4242"], &run_raw, 1024).expect("gh run view");
        assert!(!rv.contains('\x1b'), "ANSI leaked:\n{rv}");
        let fail_pos = rv.find("X e2e-suite in 3m10s (ID 900)").unwrap();
        let pend_pos = rv.find("* deploy-staging in 0s (ID 800)").unwrap();
        let pass_pos = rv.find("✓ 12 passed jobs [stdout:5-43]").unwrap();
        assert!(
            fail_pos < pend_pos && pend_pos < pass_pos,
            "expected fail < pending < passed:\n{rv}"
        );
        assert!(rv.contains("X Process completed with exit code 1."), "{rv}");

        // 2. `gh pr checks`: ANSI parity + Fail -> Pending -> Skipped -> passed count.
        let mut checks_raw = String::new();
        for i in 1..=20 {
            let _ = writeln!(
                checks_raw,
                "ci / ok-{i:02}\t\x1b[32mpass\x1b[0m\t{i}s\thttps://example.test/job/{i}"
            );
        }
        checks_raw.push_str("ci / opt\tskipped\t0s\thttps://example.test/job/21\n");
        checks_raw
            .push_str("ci / deploy\t\x1b[33mqueued\x1b[0m\t0s\thttps://example.test/job/22\n");
        checks_raw.push_str(
            "ci / sec\t\x1b[31maction_required\x1b[0m\t5s\thttps://example.test/job/23\n",
        );
        let checks_view = format(&["gh", "pr", "checks", "7"], &checks_raw, 1024).unwrap();
        assert!(!checks_view.contains('\x1b'), "ANSI leaked:\n{checks_view}");
        let f_pos = checks_view.find("ci / sec  action_required").unwrap();
        let p_pos = checks_view.find("ci / deploy  queued").unwrap();
        let s_pos = checks_view.find("ci / opt  skipped").unwrap();
        let ok_pos = checks_view.find("20 passed [stdout:1-20]").unwrap();
        assert!(
            f_pos < p_pos && p_pos < s_pos && s_pos < ok_pos,
            "{checks_view}"
        );

        // 3. `kubectl describe` multi-pod: healthy pod before CrashLoopBackOff pod, and healthy sidecar before OOMKilled container.
        let mut desc = String::from(
            "\
Name:         healthy-web-0
Namespace:    prod
Status:       Running
Labels:       app=web
              tier=frontend
              version=v1
Annotations:  a: 1
              b: 2
              c: 3
Containers:
  web:
    Image:          nginx:1.27
    State:          Running
    Ready:          True
    Restart Count:  0
    Environment:
      A: 1
      B: 2
      C: 3
      D: 4
Conditions:
  Type              Status
  Initialized       True
  Ready             True
  ContainersReady   True
  PodScheduled      True
Events:             <none>

Name:         broken-api-0
Namespace:    prod
Status:       Running
Containers:
  envoy:
    Image:          envoyproxy/envoy:v1.31
    State:          Running
    Ready:          True
    Restart Count:  0
    Environment:
      LOG_LEVEL: info
      ADMIN_PORT: 9901
      CLUSTER: prod
      REGION: us-east-1
  api:
    Image:          ghcr.io/acme/api:2.0
    State:          Waiting
      Reason:       CrashLoopBackOff
    Last State:     Terminated
      Reason:       OOMKilled
      Exit Code:    137
    Ready:          False
    Restart Count:  6
    Environment:
",
        );
        for i in 0..15 {
            let _ = writeln!(desc, "      VAR_{i:02}: val-{i:02}");
        }
        desc.push_str(
            "Conditions:\n  Type   Status\n  Ready  False\nEvents:\n  Type     Reason   Age  From     Message\n  ----     ------   ---  ----     -------\n  Normal   Pulled   5m   kubelet  Pulled image\n  Warning  BackOff  1m   kubelet  Back-off restarting failed container api\n",
        );
        let dview = format(&["kubectl", "describe", "pods", "-n", "prod"], &desc, 4096).unwrap();
        let broken_pos = dview.find("Name: broken-api-0").unwrap();
        let healthy_pos = dview.find("Name: healthy-web-0").unwrap();
        assert!(
            broken_pos < healthy_pos,
            "unhealthy pod must be pinned ahead of healthy pod:\n{dview}"
        );
        let api_pos = dview.find("  api: [stdout:").unwrap();
        let envoy_pos = dview.find("  envoy: Running, Ready=True").unwrap();
        assert!(
            api_pos < envoy_pos,
            "unhealthy container must be pinned ahead of healthy sidecar:\n{dview}"
        );
        assert!(
            dview.contains("CrashLoopBackOff") && dview.contains("OOMKilled"),
            "{dview}"
        );

        // 4. Security audit: ANSI + numeric CVSS critical/high pinned ahead of repeated warnings under tight budget.
        let mut audit = String::new();
        for i in 0..12 {
            let _ = write!(
                audit,
                "Crate:     legacy-{i:02}\nVersion:   0.1.{i}\nWarning:   unmaintained\nTitle:     Unmaintained helper crate {i:02}\nID:        RUSTSEC-2023-{i:04}\nDependency tree:\nlegacy-{i:02} 0.1.{i}\n└── app 1.0.0\n\n"
            );
        }
        audit.push_str(
            "\x1b[31mCrate:\x1b[0m     auth-core\nVersion:   1.2.3\nTitle:     Authentication bypass\nID:        RUSTSEC-2026-0099\nSeverity:  9.8\nSolution:  Upgrade to >=1.2.4\nDependency tree:\nauth-core 1.2.3\n└── app 1.0.0\n\nerror: 1 vulnerability found!\nwarning: 12 allowed warnings found\n",
        );
        let aview = format(&["cargo", "audit"], &audit, 640).expect("cargo audit compacted");
        assert!(!aview.contains('\x1b'), "ANSI leaked:\n{aview}");
        let crit_pos = aview
            .find("[critical] auth-core 1.2.3 (RUSTSEC-2026-0099)")
            .expect("critical advisory preserved");
        assert!(
            aview.contains("lower-severity advisories [stdout:"),
            "expected lower-severity tail fold under tight budget:\n{aview}"
        );
        assert!(
            crit_pos < aview.find("lower-severity advisories").unwrap(),
            "{aview}"
        );
    }

    #[test]
    fn ansi_and_plain_fast_paths_have_byte_parity_and_tight_run_view_preserves_annotations() {
        let mut plain_checks = String::new();
        let mut ansi_checks = String::new();
        for i in 1..=16 {
            let _ = writeln!(
                plain_checks,
                "✓  build-{i:02}  12s  https://example.test/{i}"
            );
            let _ = writeln!(
                ansi_checks,
                "\x1b[32m✓\x1b[0m  build-{i:02}  12s  https://example.test/{i}"
            );
        }
        plain_checks.push_str("X  test-e2e  2m  https://example.test/17\n");
        ansi_checks.push_str("\x1b[31mX\x1b[0m  test-e2e  2m  https://example.test/17\n");
        plain_checks.push_str("*  deploy  0s  https://example.test/18\n");
        ansi_checks.push_str("\x1b[33m*\x1b[0m  deploy  0s  https://example.test/18\n");

        let plain_out = format(&["gh", "pr", "checks", "99"], &plain_checks, 1024).unwrap();
        let ansi_out = format(&["gh", "pr", "checks", "99"], &ansi_checks, 1024).unwrap();
        assert_eq!(plain_out, ansi_out, "ANSI vs plain parity mismatch");

        // Tight budget on `gh run view` with multiple failing jobs must still pin failing jobs + ANNOTATIONS.
        let mut run_raw = String::from("X main Release · 777\n\nJOBS\n");
        for i in 1..=10 {
            let _ = writeln!(run_raw, "✓ build-{i:02} in 30s (ID {i})");
        }
        for i in 1..=8 {
            let _ = writeln!(run_raw, "X failing-suite-{i:02} in 1m (ID 90{i})");
            let _ = writeln!(run_raw, "  ✓ Setup");
            let _ = writeln!(run_raw, "  X Run suite {i:02}");
        }
        run_raw.push_str("\nANNOTATIONS\nX Fatal assertion in suite 01\n");

        let tight = format(&["gh", "run", "view", "777"], &run_raw, 420).unwrap();
        assert!(tight.len() <= 420, "len={}: {tight}", tight.len());
        assert!(
            tight.contains("X failing-suite-01 in 1m (ID 901)"),
            "{tight}"
        );
        assert!(
            tight.contains("X Fatal assertion in suite 01"),
            "ANNOTATIONS lost under tight budget:\n{tight}"
        );
    }

    #[test]
    fn monorepo_workspace_and_cargo_toolchain_flags_route_into_cli_views() {
        for (cmd, expected) in [
            ("pnpm -F web audit", Some("security_audit")),
            ("pnpm --filter @acme/web audit", Some("security_audit")),
            ("pnpm -C packages/web outdated", Some("outdated")),
            ("pnpm -r outdated", Some("outdated")),
            ("npm -w web outdated", Some("outdated")),
            ("npm --workspace @acme/web audit", Some("security_audit")),
            ("npm --prefix packages/api audit", Some("security_audit")),
            ("yarn workspace web audit", Some("security_audit")),
            ("yarn --cwd apps/web outdated", Some("outdated")),
            ("cargo +nightly audit", Some("security_audit")),
            ("cargo +1.91 outdated", Some("outdated")),
            ("uv pip freeze", Some("pip_freeze")),
            // Unsafe/machine-formatted forms still fail closed.
            ("pnpm -C /tmp audit", None),
            ("pnpm -F web audit --fix", None),
            ("npm -w web audit fix", None),
            ("npm -w web outdated --json", None),
            ("yarn --cwd ../outside outdated", None),
            ("cargo +nightly audit --json", None),
            ("cargo +nightly audit fix", None),
            ("cargo +../bad audit", None),
        ] {
            let words: Vec<&str> = cmd.split(' ').collect();
            assert_eq!(kind_tag(&words), expected, "{cmd}");
        }

        // End-to-end formatting through monorepo and toolchain invocations.
        let mut cargo_audit = String::new();
        for i in 0..8 {
            let _ = write!(
                cargo_audit,
                "Crate:     dep-{i:02}\nVersion:   0.1.{i}\nWarning:   unmaintained\nTitle:     Unmaintained crate {i:02}\nID:        RUSTSEC-2024-{i:04}\nDependency tree:\ndep-{i:02} 0.1.{i}\n└── app 1.0.0\n\n"
            );
        }
        cargo_audit.push_str(
            "Crate:     tls-core\nVersion:   2.0.0\nTitle:     Certificate validation bypass\nID:        RUSTSEC-2026-0001\nSeverity:  9.1\nSolution:  Upgrade to >=2.0.1\nDependency tree:\ntls-core 2.0.0\n└── app 1.0.0\n\nerror: 1 vulnerability found!\nwarning: 8 allowed warnings found\n",
        );
        let view = format(&["cargo", "+nightly", "audit"], &cargo_audit, 1200)
            .expect("cargo +nightly audit must compact");
        assert!(
            view.contains("tls-core 2.0.0 (RUSTSEC-2026-0001)"),
            "{view}"
        );
        assert!(view.len() < cargo_audit.len());

        let mut npm_outdated =
            String::from("Package                 Current  Wanted  Latest  Location\n");
        for i in 0..20 {
            let _ = writeln!(
                npm_outdated,
                "pkg-minor-{i:02}            1.0.0    1.0.5   1.0.9   node_modules/pkg-minor-{i:02}"
            );
        }
        npm_outdated
            .push_str("react                   18.2.0   18.3.1  19.0.0  node_modules/react\n");
        let outdated_view = format(&["npm", "-w", "web", "outdated"], &npm_outdated, 1200)
            .expect("npm -w web outdated must compact");
        assert!(outdated_view.contains("react"), "{outdated_view}");
        assert!(outdated_view.len() < npm_outdated.len());
    }

    #[test]
    fn kubectl_and_oc_top_pods_and_nodes_pin_top_consumers_and_bypass_machine_flags() {
        for (cmd, expected) in [
            ("kubectl top pods", Some("kube_top")),
            ("kubectl top pod api-0", Some("kube_top")),
            ("kubectl -n prod top po", Some("kube_top")),
            ("kubectl top pods -A --containers", Some("kube_top")),
            ("kubectl top nodes", Some("kube_top")),
            ("kubectl top node", Some("kube_top")),
            ("oc top pods -A", Some("kube_top")),
            ("oc --context staging top nodes", Some("kube_top")),
            // Machine / headerless / watch / help flags must bypass.
            ("kubectl top pods --no-headers", None),
            ("kubectl top nodes --no-headers", None),
            ("kubectl top pods -w", None),
            ("kubectl top pods --watch", None),
            ("kubectl top pods -h", None),
            ("kubectl top pods --help", None),
            ("oc top pods --no-headers", None),
        ] {
            let words: Vec<&str> = cmd.split(' ').collect();
            assert_eq!(kind_tag(&words), expected, "{cmd}");
        }

        // 1. 80 pods across namespaces: CPU hog on line 50, MEM hog on line 70.
        let mut pods_raw = String::from(
            "NAMESPACE     NAME                               CPU(cores)   MEMORY(bytes)\n",
        );
        for i in 1..=78 {
            let _ = writeln!(
                pods_raw,
                "prod          worker-{i:03}-7f8b9c-x1              15m          64Mi"
            );
        }
        pods_raw.push_str("prod          cpu-burner-5d4c3b-a2               3800m        256Mi\n");
        pods_raw.push_str("prod          mem-cache-9a8b7c-z9                40m          8192Mi\n");

        let view = format(&["kubectl", "top", "pods", "-A"], &pods_raw, 640).expect("kube_top");
        assert!(view.len() <= 640 && view.len() < pods_raw.len(), "{view}");
        assert!(
            view.starts_with(
                "kubectl top pods: 80 pods (total CPU: 5.01 cores, total MEM: 13.12Gi)\n"
            ),
            "{view}"
        );
        let cpu_pos = view
            .find("prod/cpu-burner-5d4c3b-a2  3800m  256Mi [stdout:80]")
            .expect("top CPU pod pinned");
        let mem_pos = view
            .find("prod/mem-cache-9a8b7c-z9  40m  8192Mi [stdout:81]")
            .expect("top MEM pod pinned");
        let small_pos = view
            .find("prod/worker-001-7f8b9c-x1  15m  64Mi [stdout:2]")
            .expect("regular pod follows top hogs");
        assert!(
            cpu_pos < small_pos && mem_pos < small_pos,
            "CPU and MEM hogs must both pin ahead of idle pods:\n{view}"
        );
        assert!(view.contains("more pods [stdout:"), "{view}");

        // 2. Single-namespace output (no NAMESPACE column) with ANSI parity.
        let single_ns = "\
NAME                         CPU(cores)   MEMORY(bytes)
api-7f8b9c-x1                450m         1024Mi
worker-5d4c3b-a2             1200m        2048Mi
cache-1a2b3c-d4              20m          4096Mi
idle-01                      5m           32Mi
";
        let single_view =
            format(&["kubectl", "top", "pods"], single_ns, 1024).expect("single ns top");
        assert!(single_view.len() < single_ns.len(), "{single_view}");
        assert!(
            single_view.contains("worker-5d4c3b-a2  1200m  2048Mi [stdout:3]"),
            "{single_view}"
        );
        assert!(
            single_view.contains("cache-1a2b3c-d4  20m  4096Mi [stdout:4]"),
            "{single_view}"
        );
        let ansi_single = format!("\x1b[1m{single_ns}\x1b[0m");
        assert_eq!(
            format(&["kubectl", "top", "pods"], &ansi_single, 1024),
            Some(single_view)
        );

        // 3. `oc top nodes` with `CPU%` / `MEMORY%` and `<unknown>` node pinned first.
        let nodes_raw = "\
NAME             CPU(cores)   CPU%   MEMORY(bytes)   MEMORY%
node-pool-a-1    1450m        36%    6144Mi          38%
node-pool-a-2    3820m        95%    14336Mi         89%
node-pool-b-1    800m         20%    15360Mi         94%
node-pool-c-1    <unknown>    <unknown>   <unknown>  <unknown>
";
        let node_view = format(&["oc", "top", "nodes"], nodes_raw, 1024).expect("oc top nodes");
        assert!(node_view.len() < nodes_raw.len(), "{node_view}");
        assert!(
            node_view.starts_with(
                "oc top nodes: 4 nodes (total CPU: 6.07 cores, total MEM: 35Gi, 1 unknown)\n"
            ),
            "{node_view}"
        );
        let unk_pos = node_view
            .find("node-pool-c-1  <unknown> [stdout:5]")
            .expect("unknown node pinned");
        let hot_pos = node_view
            .find("node-pool-a-2  3820m (95%)  14336Mi (89%) [stdout:3]")
            .expect("hot node pinned");
        assert!(unk_pos < hot_pos, "{node_view}");
        assert!(format(&["kubectl", "top", "pods", "--no-headers"], single_ns, 1024).is_none());
    }

    #[test]
    fn docker_and_podman_stats_no_stream_compact_and_pin_top_consumers() {
        for (cmd, expected) in [
            ("docker stats --no-stream", Some("container_stats")),
            ("docker stats -a --no-stream", Some("container_stats")),
            ("docker stats --no-stream web db", Some("container_stats")),
            (
                "docker container stats --no-stream",
                Some("container_stats"),
            ),
            ("podman stats --no-stream", Some("container_stats")),
            (
                "podman container stats --no-stream -a",
                Some("container_stats"),
            ),
            // Streaming, machine formats, --no-trunc, --help, and unknown options must bypass.
            ("docker stats", None),
            ("docker stats -a", None),
            ("podman stats", None),
            ("docker stats -- --no-stream", None),
            ("docker stats --no-stream --format json", None),
            ("docker stats --no-stream --format={{.Name}}", None),
            ("docker stats --no-stream --no-trunc", None),
            ("docker stats --no-stream --help", None),
            ("docker stats --no-stream -h", None),
            ("podman stats --no-stream --format json", None),
            ("podman stats --no-stream --no-reset", None),
        ] {
            let words: Vec<&str> = cmd.split(' ').collect();
            assert_eq!(kind_tag(&words), expected, "{cmd}");
        }

        // 1. 25 wide docker stats rows with ANSI clear-screen prefix; CPU & MEM hogs at bottom.
        let mut raw = String::from(
            "\x1b[2J\x1b[HCONTAINER ID   NAME                        CPU %     MEM USAGE / LIMIT     MEM %     NET I/O           BLOCK I/O         PIDS\n",
        );
        for i in 1..=23 {
            let _ = writeln!(
                raw,
                "{:012x}   acme-sidecar-{i:02}             0.25%     32MiB / 4GiB          0.78%     12MB / 8MB        0B / 0B           4",
                0xaa00_0000_0000u64 + i
            );
        }
        raw.push_str(
            "b2c3d4e5f6a7   acme-worker-prod-1          184.20%   512MiB / 4GiB         12.50%    840MB / 1.12GB    210MB / 98.4MB    128\n",
        );
        raw.push_str(
            "c3d4e5f6a7b8   acme-postgres-1             4.50%     3.40GiB / 4GiB        85.00%    2.4GB / 1.9GB     1.2GB / 890MB     64\n",
        );

        let view = format(&["docker", "stats", "--no-stream"], &raw, 640).expect("docker stats");
        assert!(!view.contains('\x1b'), "ANSI leaked:\n{view}");
        assert!(view.len() <= 640 && view.len() < raw.len(), "{view}");
        assert!(
            view.starts_with(
                "docker stats: 25 containers (total CPU: 194.45%, total MEM: 4.62GiB, peak MEM: 85.00%)\n"
            ),
            "{view}"
        );
        assert!(
            !view.contains("b2c3d4e5f6a7"),
            "12-char container ID should be stripped when NAME is present:\n{view}"
        );
        let cpu_pos = view
            .find("acme-worker-prod-1  184.20%  512MiB (12.50%)  pids=128 [stdout:25]")
            .expect("top CPU container pinned");
        let mem_pos = view
            .find("acme-postgres-1  4.50%  3.40GiB (85.00%)  pids=64 [stdout:26]")
            .expect("top MEM container pinned");
        let small_pos = view
            .find("acme-sidecar-01  0.25%  32MiB (0.78%)  pids=4 [stdout:2]")
            .expect("sidecar follows hogs");
        assert!(cpu_pos < small_pos && mem_pos < small_pos, "{view}");
        assert!(view.contains("more containers [stdout:"), "{view}");

        // 2. Podman stats format (`ID`, `NET IO`, `BLOCK IO`, `CPU TIME`, `AVG CPU %`, `--` placeholders).
        let podman_raw = "\
ID            NAME                CPU %   MEM USAGE / LIMIT   MEM %   NET IO              BLOCK IO          PIDS   CPU TIME     AVG CPU %
a1b2c3d4e5f6  acme-api-1          42.50%  512MB / 4GB         12.80%  1.24GB / 890MB      45.2MB / 12.1MB   42     1m23.456s    8.20%
b2c3d4e5f6a7  acme-stopped-1      --      --                  --      --                  --                --     --           --
";
        let pview =
            format(&["podman", "stats", "--no-stream", "-a"], podman_raw, 1024).expect("podman");
        assert!(pview.len() < podman_raw.len(), "{pview}");
        assert!(
            pview.contains("podman stats: 2 containers (total CPU: 42.50%"),
            "{pview}"
        );
        assert!(
            pview.contains("acme-api-1  42.50%  512MB (12.80%)  pids=42 [stdout:2]"),
            "{pview}"
        );
        assert!(
            pview.contains("acme-stopped-1  --  -- (--) [stdout:3]"),
            "{pview}"
        );

        // Streaming invocation without `--no-stream` is declined.
        assert!(format(&["docker", "stats"], &raw, 640).is_none());
    }

    #[test]
    fn pip_audit_and_bundle_audit_pin_critical_cves_and_decline_machine_flags() {
        for (cmd, expected) in [
            ("pip-audit", Some("security_audit")),
            ("pip-audit -r requirements.txt", Some("security_audit")),
            ("uvx pip-audit --desc", Some("security_audit")),
            ("bundle-audit", Some("security_audit")),
            ("bundle-audit check", Some("security_audit")),
            ("bundler-audit check --local", Some("security_audit")),
            ("bundle audit", Some("security_audit")),
            ("bundle audit check", Some("security_audit")),
            // Mutating / machine-formatted forms must bypass.
            ("pip-audit --fix", None),
            ("pip-audit -f json", None),
            ("pip-audit --format=cyclonedx-json", None),
            ("pip-audit -o report.json", None),
            ("bundle-audit update", None),
            ("bundle-audit check --update", None),
            ("bundle-audit check -F json", None),
            ("bundle audit check --format=json", None),
            ("bundle audit stats", None),
        ] {
            let words: Vec<&str> = cmd.split(' ').collect();
            assert_eq!(kind_tag(&words), expected, "{cmd}");
        }

        // 1. `pip-audit --desc --aliases` with wrapped description lines + Skipped table.
        let mut pip_raw = String::from(
            "\
Found 8 known vulnerabilities in 6 packages
Name           Version  ID                  Fix Versions  Aliases         Description
-------------- -------- ------------------- ------------- --------------- --------------------------------------------------------------------
cryptography   41.0.3   PYSEC-2023-254      41.0.6        CVE-2023-49083  NULL-dereference when loading PKCS7 certificates
                                                                          using malformed ASN.1 input
requests       2.31.0   GHSA-9wx4-h78v-vm56 2.32.0        CVE-2024-35195  Session verifies cert only on first request
",
        );
        for i in 0..6 {
            let _ = writeln!(
                pip_raw,
                "urllib3        1.26.{i}   GHSA-aaaa-bbbb-000{i} 1.26.19       CVE-2024-0000{i}  Proxy-Authorization header leak across cross-origin redirects in urllib3"
            );
        }
        pip_raw.push_str(
            "\nName      Skip Reason\n--------  ----------------------------------------------\nlocalpkg  Dependency not found on PyPI\n",
        );

        let pip_view = format(&["pip-audit", "--desc", "--aliases"], &pip_raw, 1024)
            .expect("pip-audit compacted");
        assert!(
            pip_view.len() <= 1024 && pip_view.len() < pip_raw.len(),
            "{pip_view}"
        );
        assert!(
            pip_view.contains("cryptography 41.0.3 (PYSEC-2023-254, CVE-2023-49083)"),
            "{pip_view}"
        );
        assert!(
            pip_view.contains("malformed ASN.1 input") && pip_view.contains("[stdout:4-5]"),
            "{pip_view}"
        );
        assert!(pip_view.contains("fix: 41.0.6"), "{pip_view}");
        assert!(
            pip_view.contains("Found 8 known vulnerabilities in 6 packages"),
            "{pip_view}"
        );
        assert!(format(&["pip-audit"], "No known vulnerabilities found\n", 1024).is_none());

        // 2. `bundle-audit check` pins Critical & High CVEs and Insecure Source URI ahead of Low/Medium.
        let mut bundle_raw = String::new();
        for i in 0..8 {
            let _ = write!(
                bundle_raw,
                "Name: lowgem-{i:02}\nVersion: 1.0.{i}\nAdvisory: CVE-2024-100{i}\nCriticality: Low\nURL: https://example.test/adv/{i}\nTitle: Minor low-impact disclosure in lowgem-{i:02}\nSolution: upgrade to >= 1.0.99\n\n"
            );
        }
        bundle_raw.push_str(
            "\
Name: rack
Version: 2.2.6
CVE: CVE-2024-99999
GHSA: GHSA-2222-3333-4444
Criticality: Critical
URL: https://github.com/advisories/GHSA-2222-3333-4444
Title: Remote code execution in Rack multipart parser
Solution: upgrade to >= 2.2.9

Name: actionpack
Version: 7.0.4
Advisory: CVE-2023-22795
Criticality: High
URL: https://github.com/advisories/GHSA-5555-6666-7777
Title: Possible ReDoS in Action Dispatch
Solution: upgrade to >= 7.0.4.1

Insecure Source URI found: http://rubygems.org/
Vulnerabilities found!
",
        );

        let ba_view =
            format(&["bundle-audit", "check"], &bundle_raw, 640).expect("bundle-audit compacted");
        assert!(
            ba_view.len() <= 640 && ba_view.len() < bundle_raw.len(),
            "{ba_view}"
        );
        let crit_pos = ba_view
            .find("[critical] rack 2.2.6 (CVE-2024-99999, GHSA-2222-3333-4444)")
            .expect("critical pinned");
        let high_pos = ba_view
            .find("[high] actionpack 7.0.4 (CVE-2023-22795)")
            .expect("high pinned");
        let insec_pos = ba_view
            .find("[insecure-source] http://rubygems.org/")
            .expect("insecure source pinned");
        assert!(crit_pos < high_pos && crit_pos < insec_pos, "{ba_view}");
        assert!(
            ba_view.contains("lower-severity advisories [stdout:"),
            "{ba_view}"
        );
        assert!(format(&["bundle", "audit"], "No vulnerabilities found\n", 1024).is_none());
    }

    #[test]
    fn heterogeneous_kube_top_nodes_and_unicode_forge_checks_pin_critical_signals() {
        // 1. Heterogeneous `kubectl top nodes`: 4-core node at 95% CPU / 97% MEM MUST pin ahead of
        // a 64-core node using more absolute cores/Gi at only 6% CPU / 12% MEM!
        let nodes = "\
NAME                CPU(cores)   CPU%   MEMORY(bytes)   MEMORY%
node-huge-01        4000m        6%     32768Mi         12%
node-huge-02        3900m        6%     30000Mi         11%
node-huge-03        3850m        6%     28000Mi         10%
node-small-oom      3800m        95%    7900Mi          97%
";
        let top_view = format(&["kubectl", "top", "nodes"], nodes, 1024).expect("kube top nodes");
        let hot_pos = top_view
            .find("node-small-oom  3800m (95%)  7900Mi (97%) [stdout:5]")
            .expect("high-pressure small node pinned");
        let huge_pos = top_view
            .find("node-huge-01  4000m (6%)  32768Mi (12%) [stdout:2]")
            .expect("low-pressure large node follows");
        assert!(
            hot_pos < huge_pos,
            "95%/97% pressure node must pin ahead of 6%/12% node:\n{top_view}"
        );

        // 2. `gh pr checks` with 0 passing checks (all pending/skipped/failing) + Unicode icons under tight budget.
        let mut checks = String::new();
        for i in 1..=25 {
            let _ = writeln!(
                checks,
                "⊘  optional-job-{i:02}  0s  https://example.test/job/{i}"
            );
        }
        checks.push_str("✘  unit-tests  3m12s  https://example.test/job/26\n");
        checks.push_str("◐  integration-tests  1m05s  https://example.test/job/27\n");

        let chk_view =
            format(&["gh", "pr", "checks", "55"], &checks, 320).expect("0-pass checks compacted");
        assert!(chk_view.len() <= 320, "{chk_view}");
        let fail_pos = chk_view.find("✘  unit-tests").expect("fail pinned");
        let pend_pos = chk_view
            .find("◐  integration-tests")
            .expect("pending pinned");
        assert!(fail_pos < pend_pos, "{chk_view}");
        assert!(
            chk_view.contains("more non-passing checks [stdout:"),
            "{chk_view}"
        );

        // 3. `glab ci list` with `(running)` ahead of `(failed)` under tight budget: `(failed)` pins first!
        let mut ci = String::new();
        for i in 1..=15 {
            let _ = writeln!(ci, "(running)\t#10{i:02}\tmain\t2m ago\tPipeline step {i}");
        }
        ci.push_str("(failed)\t#1099\tmain\t1m ago\tDeploy production\n");
        for i in 16..=30 {
            let _ = writeln!(ci, "(passed)\t#10{i:02}\tmain\t10m ago\tRoutine build {i}");
        }
        let ci_view = format(&["glab", "ci", "list"], &ci, 400).expect("glab ci list compacted");
        assert!(ci_view.len() <= 400, "{ci_view}");
        let failed_pos = ci_view
            .find("(failed)  #1099")
            .expect("failed pipeline pinned");
        let running_pos = ci_view
            .find("(running)  #1001")
            .expect("running pipeline follows");
        assert!(failed_pos < running_pos, "{ci_view}");
        assert!(ci_view.contains("[stdout:16]"), "{ci_view}");
    }

    #[test]
    fn compose_ps_folds_healthy_up_and_running_and_pins_unhealthy_containers() {
        for (cmd, expected) in [
            ("docker compose ps", Some("compose_ps")),
            ("docker compose ps -a", Some("compose_ps")),
            (
                "docker compose -f compose.yml ps --status running",
                Some("compose_ps"),
            ),
            ("podman compose ps", Some("compose_ps")),
            ("podman compose -f compose.yml ps -a", Some("compose_ps")),
            ("docker-compose ps", Some("compose_ps")),
            ("podman-compose ps -a", Some("compose_ps")),
            // Machine/quiet/service-list/escaping-path flags MUST bypass.
            ("docker compose ps --format json", None),
            ("docker compose ps --format=json", None),
            ("docker compose ps -q", None),
            ("docker compose ps --quiet", None),
            ("docker compose ps --services", None),
            ("docker compose ps -aq", None),
            ("docker compose -f /tmp/compose.yml ps", None),
            ("podman compose ps --format json", None),
            ("podman compose ps -q", None),
            ("podman compose ps --services", None),
            ("docker-compose ps --format json", None),
            ("podman-compose ps --services", None),
        ] {
            let words: Vec<&str> = cmd.split(' ').collect();
            assert_eq!(kind_tag(&words), expected, "{cmd}");
        }

        // 1. Docker Compose v2 with mixed `Up (healthy)`, `running`, `running (healthy)`,
        //    plus `Exited (1)`, `Restarting`, `Up (unhealthy)`, and `Dead`.
        let mut raw = String::from(
            "NAME                 IMAGE                  COMMAND                   SERVICE     CREATED       STATUS                       PORTS\n",
        );
        for i in 1..=10 {
            let _ = writeln!(
                raw,
                "shop-worker-{i:<2}       ghcr.io/acme/wrk:1.4   \"worker --queues=all\"     worker      3 hours ago   Up 3 hours (healthy)         8080/tcp"
            );
        }
        for i in 1..=6 {
            let _ = writeln!(
                raw,
                "shop-edge-{i:<2}         ghcr.io/acme/edge:1.4  \"nginx -g 'daemon off;'\"  edge        3 hours ago   running                      0.0.0.0:808{i}->80/tcp"
            );
        }
        for svc in ["postgres", "redis", "kafka", "prometheus"] {
            let _ = writeln!(
                raw,
                "shop-{svc:<10}      ghcr.io/acme/{svc:<9} \"entrypoint.sh\"           {svc:<10}  5 hours ago   Up 5 hours (healthy)         5432/tcp"
            );
        }
        raw.push_str(
            "shop-migrate-1       ghcr.io/acme/api:1.4   \"./migrate up\"            migrate     6 min ago     Exited (1) 5 minutes ago\n",
        );
        raw.push_str(
            "shop-sync-1          ghcr.io/acme/sync:1.4  \"./sync-daemon\"           sync        1 hour ago    Restarting (1) 3 seconds ago\n",
        );
        raw.push_str(
            "shop-billing-1       ghcr.io/acme/bill:1.4  \"./billing-srv\"           billing     2 hours ago   Up 2 hours (unhealthy)       9000/tcp\n",
        );
        raw.push_str(
            "shop-legacy-1        ghcr.io/acme/old:0.9   \"./old-worker\"            legacy      1 day ago     Dead\n",
        );

        let view = format(&["docker", "compose", "ps", "-a"], &raw, 2_048)
            .expect("docker compose ps compacted");
        let pct = 100.0 * (1.0 - view.len() as f64 / raw.len() as f64);
        eprintln!(
            "metric: docker compose ps (24 containers): {} -> {} bytes ({pct:.1}% cut)",
            raw.len(),
            view.len()
        );
        assert!(pct >= 70.0, "expected >=70% cut, got {pct:.1}%:\n{view}");
        assert!(
            view.contains(
                "docker compose ps: 24 containers (4 need attention, 20 healthy) [stdout:1-25]"
            ),
            "{view}"
        );
        assert!(
            view.contains("shop-migrate-1 (migrate)  Exited (1) 5 minutes ago [stdout:22]"),
            "{view}"
        );
        assert!(
            view.contains("shop-sync-1 (sync)  Restarting (1) 3 seconds ago [stdout:23]"),
            "{view}"
        );
        assert!(
            view.contains("shop-billing-1 (billing)  Up 2 hours (unhealthy) [stdout:24]"),
            "{view}"
        );
        assert!(
            view.contains("shop-legacy-1 (legacy)  Dead [stdout:25]"),
            "{view}"
        );
        assert!(
            view.contains(
                "worker ×10 · Up (healthy) (e.g. shop-worker-1, shop-worker-2) [stdout:2-11]"
            ),
            "{view}"
        );
        assert!(
            view.contains("edge ×6 · running (e.g. shop-edge-1, shop-edge-2) [stdout:12-17]"),
            "{view}"
        );
        assert!(
            view.contains(
                "Up (healthy) ×4 (shop-kafka, shop-postgres, shop-prometheus, …) [stdout:18-21]"
            ),
            "{view}"
        );

        // 2. Podman Compose (`CONTAINER ID ... STATUS ... NAMES` format).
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
        let pview = format(&["podman", "compose", "ps", "-a"], &podman_raw, 1_024)
            .expect("podman compose ps compacted");
        let ppct = 100.0 * (1.0 - pview.len() as f64 / podman_raw.len() as f64);
        eprintln!(
            "metric: podman compose ps (13 containers): {} -> {} bytes ({ppct:.1}% cut)",
            podman_raw.len(),
            pview.len()
        );
        assert!(ppct >= 70.0, "expected >=70% cut, got {ppct:.1}%:\n{pview}");
        assert!(
            pview.contains("podman compose ps: 13 containers (1 need attention, 12 healthy)"),
            "{pview}"
        );
        assert!(
            pview.contains("app_cron_1  Exited (137) 4 minutes ago [stdout:14]"),
            "{pview}"
        );
        assert!(
            pview
                .contains("app_api_* ×12 · Up (healthy) (e.g. app_api_1, app_api_2) [stdout:2-13]"),
            "{pview}"
        );

        // 3. JSON stdout fails closed.
        assert!(
            format(
                &["docker", "compose", "ps"],
                "[{\"Name\":\"shop-api-1\"}]\n",
                1_024
            )
            .is_none()
        );
    }

    #[test]
    fn wrapped_pip_audit_and_bundle_audit_match_and_gate_attached_machine_flags() {
        for (cmd, expected) in [
            ("uv run pip-audit", Some("security_audit")),
            (
                "uv run --frozen pip-audit -r requirements.txt",
                Some("security_audit"),
            ),
            ("poetry run pip-audit", Some("security_audit")),
            ("bundle exec bundle-audit", Some("security_audit")),
            ("bundle exec bundle-audit check", Some("security_audit")),
            ("bundle exec bundle audit", Some("security_audit")),
            ("pip-audit -fjson", None),
            ("pip-audit -oreport.json", None),
            ("pip-audit --json", None),
            ("uv run pip-audit --fix", None),
            ("poetry run pip-audit -f json", None),
            ("bundle-audit check -Fjson", None),
            ("bundle-audit check -lu", None),
            ("bundle-audit check -oreport.json", None),
            ("bundle exec bundle-audit update", None),
        ] {
            let words: Vec<&str> = cmd.split(' ').collect();
            assert_eq!(kind_tag(&words), expected, "{cmd}");
        }
    }

    fn kubectl_events_sample() -> String {
        let mut raw = String::from(
            "NAMESPACE   LAST SEEN              TYPE      REASON             OBJECT                         MESSAGE\n",
        );
        for i in 0..24 {
            let pod = format!("Pod/api-7f9b8c-p{i:02}x9");
            raw.push_str(&format!(
                "prod        12m                    Normal    Scheduled          {pod:<30} Successfully assigned prod/api-7f9b8c-p{i:02}x9 to node-{}\n",
                i % 4
            ));
            raw.push_str(&format!(
                "prod        12m                    Normal    Pulled             {pod:<30} Container image \"registry.example.com/api:v1.4.2\" already present on machine\n"
            ));
            raw.push_str(&format!(
                "prod        12m                    Normal    Created            {pod:<30} Created container: api\n"
            ));
            raw.push_str(&format!(
                "prod        12m                    Normal    Started            {pod:<30} Started container api\n"
            ));
        }
        // Line 98: a distinct warning; lines 99-101: one warning event seen three times.
        raw.push_str("prod        6m                     Warning   FailedScheduling   Pod/ml-train-0                 0/5 nodes are available: 5 Insufficient nvidia.com/gpu.\n");
        raw.push_str("prod        5m (x4 over 9m)        Warning   BackOff            Pod/worker-4a2e-bad01          Back-off restarting failed container worker in pod worker-4a2e-bad01\n");
        raw.push_str("prod        3m (x9 over 11m)       Warning   BackOff            Pod/worker-4a2e-bad01          Back-off restarting failed container worker in pod worker-4a2e-bad01\n");
        raw.push_str("prod        40s (x15 over 12m)     Warning   BackOff            Pod/worker-4a2e-bad01          Back-off restarting failed container worker in pod worker-4a2e-bad01\n");
        // Line 102: a row that overflows its columns stays verbatim as unparsed.
        raw.push_str("kube-system 20s Warning Unhealthy Pod/ingress-0 Readiness probe failed: HTTP probe failed with statuscode: 503\n");
        raw
    }

    #[test]
    fn kubectl_events_pins_warnings_verbatim_and_folds_normal_rows_by_reason() {
        let raw = kubectl_events_sample();
        let lines: Vec<&str> = raw.lines().collect();
        assert_eq!(lines.len(), 102);
        let view = format(&["kubectl", "events", "-A"], &raw, 4096).expect("kubectl events view");
        eprintln!(
            "kubectl events -A: {} -> {} bytes ({:.1}% cut)",
            raw.len(),
            view.len(),
            100.0 * (raw.len() - view.len()) as f64 / raw.len() as f64
        );
        assert!(view.len() * 4 < raw.len(), "{view}");
        assert!(
            view.starts_with(
                "kubectl events: 101 rows, 5 not Normal kept verbatim (3 unique), 96 Normal folded\n"
            ),
            "{view}"
        );
        assert!(
            view.contains(&format!("{} [stdout:1]\n", lines[0])),
            "{view}"
        );
        // Every non-Normal row stays verbatim with its exact line.
        assert!(
            view.contains(&format!("{} [stdout:98]\n", lines[97])),
            "{view}"
        );
        assert!(
            view.contains(&format!(
                "{} [stdout:101] (×3 rows of this event [stdout:99-101])\n",
                lines[100]
            )),
            "{view}"
        );
        assert!(
            view.contains(&format!("{} [stdout:102]\n", lines[101])),
            "{view}"
        );
        // Normal rows fold by reason with exact first-last spans.
        assert!(
            view.contains("Normal ×96 in 4 reasons [stdout:2-97]:\n"),
            "{view}"
        );
        assert!(view.contains("  Scheduled ×24 [stdout:2-94]\n"), "{view}");
        assert!(view.contains("  Pulled ×24 [stdout:3-95]\n"), "{view}");
        assert!(view.contains("  Created ×24 [stdout:4-96]\n"), "{view}");
        assert!(view.contains("  Started ×24 [stdout:5-97]\n"), "{view}");
        assert!(!view.contains("Successfully assigned"), "{view}");

        // `oc events`, a namespace without `-A`, and wrappers share the view.
        let local: String = raw
            .lines()
            .take(5)
            .map(|line| format!("{}\n", &line[12..]))
            .chain([
                "6m                     Warning   FailedMount        Pod/db-0                       MountVolume.SetUp failed for volume \"data\"\n".to_owned(),
            ])
            .collect();
        let local_view = format(&["oc", "-n", "prod", "events"], &local, 4096).unwrap();
        assert!(
            local_view.starts_with("oc events: 5 rows, 1 not Normal"),
            "{local_view}"
        );
        assert!(local_view.contains("FailedMount"), "{local_view}");
        for wrapped in [
            "mise exec -- kubectl events -A",
            "asdf exec kubectl events",
            "kubectl --context prod events --for pod/api-0",
        ] {
            let words: Vec<&str> = wrapped.split(' ').collect();
            assert_eq!(kind_tag(&words), Some("kube_events"), "{wrapped}");
        }

        // A tight budget keeps every pinned row and folds Normal rows into one span.
        let short = format(&["kubectl", "events", "-A"], &raw, 800).expect("short view");
        assert!(
            short.contains("Normal ×96 in 4 reasons folded [stdout:2-97]\n"),
            "{short}"
        );
        assert!(
            short.contains(lines[97]) && short.contains(lines[101]),
            "{short}"
        );
        assert!(!short.contains("Scheduled ×24"), "{short}");
        // Below the pinned rows, the view declines rather than dropping a warning.
        assert!(format(&["kubectl", "events", "-A"], &raw, 400).is_none());

        // Machine formats, watches, `get events` (inventory view) and other output stay raw.
        for declined in [
            "kubectl events -o json",
            "kubectl events -oyaml",
            "kubectl events --output=wide",
            "kubectl events -w",
            "kubectl events --watch",
            "kubectl events -Aw",
            "kubectl events --no-headers",
            "kubectl get events",
            "mise exec python@3.12 -- kubectl events",
        ] {
            let words: Vec<&str> = declined.split(' ').collect();
            assert_eq!(kind_tag(&words), None, "{declined}");
        }
        assert!(
            format(
                &["kubectl", "events"],
                "No events found in prod namespace.\n",
                4096
            )
            .is_none()
        );
        let only_warnings: String =
            raw.lines()
                .skip(97)
                .fold(format!("{}\n", lines[0]), |mut acc, line| {
                    acc.push_str(line);
                    acc.push('\n');
                    acc
                });
        assert!(format(&["kubectl", "events"], &only_warnings, 4096).is_none());
    }

    #[test]
    fn cargo_audit_and_gh_list_views_share_the_routing_gates() {
        for (cmd, expected) in [
            ("cargo audit", Some("security_audit")),
            (
                "cargo +nightly audit --deny warnings",
                Some("security_audit"),
            ),
            ("mise exec -- cargo audit", Some("security_audit")),
            ("cargo audit -f other.lock", None),
            ("cargo audit -fother.lock", None),
            ("cargo audit --file=other.lock", None),
            ("cargo audit bin target/release/app", None),
            ("cargo audit fetch", None),
            ("cargo audit --json", None),
            ("gh pr list", Some("forge_list")),
            ("gh -R acme/repo run list -L 50", Some("forge_list")),
            ("volta run --node 20 gh issue list", Some("forge_list")),
            ("gh run list -q.[].id", None),
            ("gh pr list -t{{.}}", None),
            ("gh issue list -w", None),
            ("gh issue list -A octocat", Some("forge_list")),
            ("gh run list --json databaseId", None),
            ("gh release list", Some("forge_list")),
        ] {
            let words: Vec<&str> = cmd.split(' ').collect();
            assert_eq!(kind_tag(&words), expected, "{cmd}");
        }
    }
}
