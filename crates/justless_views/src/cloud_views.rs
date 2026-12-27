//! Compact, zero-semantic-loss views for verbose cloud and Kubernetes outputs:
//! - `kubectl diff` / `oc diff`: fold metadata-only noise (`managedFields`,
//!   `resourceVersion`, `uid`, `generation`, `creationTimestamp`,
//!   `kubectl.kubernetes.io/last-applied-configuration`) and long unchanged context
//!   with exact `[stdout:A-B]` pointers while keeping 100% of real `spec:`, `data:`,
//!   `image:`, `replicas:`, `env:`, `ports:`, and `resources:` `+/-` changes verbatim.
//! - `helm template` / `helm get manifest`: compact multi-doc YAML manifest dumps
//!   into a per-resource inventory grouped by Kind with replicas, images, service
//!   ports, key counts, verbatim warnings/errors, and exact `[stdout:A-B]` ranges.
//! - `aws s3 ls`: group recursive/large bucket object listings by directory prefix
//!   with file count, total bytes, extension breakdown, and `[stdout:A-B]` ranges,
//!   preserving top-level `PRE dir/` entries verbatim.
//! - `gcloud ... list` / `az ... list` / `aws cloudformation describe-stack-events`:
//!   pin unhealthy/failed/stopped/ROLLBACK/CREATE_FAILED rows verbatim at top with
//!   `[stdout:line]` and group healthy/RUNNING/ACTIVE rows compactly with counts
//!   and `[stdout:A-B]` pointers.
//!
//! Every view fails closed (`None`) on unrecognized or machine-formatted output,
//! never matches secret-printing commands, strictly enforces `max_bytes`, and
//! replaces the raw output only when strictly smaller.
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;
use std::sync::LazyLock;

use justless_core::view_util::{
    collapse_spaces, contains_ascii_ci_str as contains_ascii_icase, has_blocked_flag, has_flag,
    has_flag_value, program_name as basename, short_slice as clip, skip_global_flags as skip_flags,
    split_clean_lines, stdout_tag as range_tag,
};
use regex::Regex;

/// Refuse inputs with pathologically long single lines (matches `capture::SCAN_LINE_LIMIT`).
const MAX_LINE_BYTES: usize = 256 * 1024;

static S3_PRE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*PRE\s+(.+?)\s*$").expect("s3 PRE pattern"));
static S3_OBJ_BYTES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(\d{4}-\d{2}-\d{2}\s+\d{2}:\d{2}:\d{2})\s+(\d+)\s+(.+)$")
        .expect("s3 object bytes pattern")
});
static S3_OBJ_HUMAN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(\d{4}-\d{2}-\d{2}\s+\d{2}:\d{2}:\d{2})\s+(\d+(?:\.\d+)?)\s+(Bytes|KiB|MiB|GiB|TiB|PiB)\s+(.+)$",
    )
    .expect("s3 object human pattern")
});
static S3_BUCKET: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(\d{4}-\d{2}-\d{2}\s+\d{2}:\d{2}:\d{2})\s+(\S+)$").expect("s3 bucket pattern")
});
static KUBE_API_VERSION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^v\d+(?:(?:alpha|beta)\d+)?$").expect("k8s version pattern"));
static TABLE_HEADER_COL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\S(?:[^\t ]| [^\t ])*").expect("table header col pattern"));
static TF_ON_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^on\s+(.+?)\s+line\s+(\d+)(?:,\s+.*)?:\s*$").expect("terraform on line pattern")
});
static TF_SNIPPET_LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\d+:\s").expect("terraform snippet line pattern"));
static ROLLOUT_ROW: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(\d+)\s+(.*?)\s*$").expect("rollout history row pattern"));
static EC2_INSTANCE_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^i-[0-9a-f]{8,17}$").expect("ec2 instance id pattern"));
static EC2_INSTANCE_TYPE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^[a-z][a-z0-9]{1,5}\.(?:nano|micro|small|medium|large|\d*xlarge|metal(?:-\d+xl)?)$",
    )
    .expect("ec2 instance type pattern")
});
static HELM_HISTORY_ROW: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(\d+)\s+(.+?)\s+(deployed|superseded|failed|uninstalled|uninstalling|pending-install|pending-upgrade|pending-rollback|unknown)\s+(\S+)(?:\s+(.*))?$",
    )
    .expect("helm history row pattern")
});

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ViewKind {
    KubeDiff(&'static str),
    KubeRolloutHistory(&'static str),
    HelmManifest(&'static str),
    HelmHistory,
    HelmStatus,
    TerraformValidate(&'static str),
    AwsS3Ls,
    AwsEc2Instances,
    CloudTable(&'static str, CloudTableKind),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CloudTableKind {
    GcloudList,
    AzList,
    AwsStackEvents,
}

impl ViewKind {
    fn tag(self) -> &'static str {
        match self {
            Self::KubeDiff(_) => "kube_diff",
            Self::KubeRolloutHistory(_) => "kubectl rollout history",
            Self::HelmManifest(_) => "helm_manifest",
            Self::HelmHistory => "helm history",
            Self::HelmStatus => "helm status",
            Self::TerraformValidate(label) => label,
            Self::AwsS3Ls => "aws_s3_ls",
            Self::AwsEc2Instances => "aws_ec2_instances",
            Self::CloudTable(_, CloudTableKind::GcloudList) => "gcloud_list",
            Self::CloudTable(_, CloudTableKind::AzList) => "az_list",
            Self::CloudTable(_, CloudTableKind::AwsStackEvents) => "aws_stack_events",
        }
    }
}

/// Tag identifying which cloud/K8s view handles `words`, if any, for capture
/// and post-run planning.
pub fn kind_tag(words: &[&str]) -> Option<&'static str> {
    classify_words(words).map(ViewKind::tag)
}

/// Format already-redacted stdout `text` produced by `words` into a strictly
/// smaller view within `max_bytes`, preserving critical signals with exact
/// 1-based `[stdout:A-B]` archive line pointers. Returns `None` when the command
/// or output is unrecognized, machine-formatted, or cannot be compacted smaller
/// than `text` within `max_bytes`.
pub fn format(words: &[&str], text: &str, max_bytes: usize) -> Option<String> {
    if text.is_empty() || max_bytes == 0 || text.contains('\0') {
        return None;
    }
    let kind = classify_words(words)?;
    let lines = split_clean_lines(text, MAX_LINE_BYTES)?;
    let rendered = match kind {
        ViewKind::KubeDiff(label) => format_kube_diff(&lines, label, max_bytes),
        ViewKind::KubeRolloutHistory(label) => {
            format_kube_rollout_history(&lines, label, max_bytes)
        }
        ViewKind::HelmManifest(label) => format_helm_manifest(&lines, label, max_bytes),
        ViewKind::HelmHistory => format_helm_history(&lines, max_bytes),
        ViewKind::HelmStatus => format_helm_status(&lines, max_bytes),
        ViewKind::TerraformValidate(label) => format_terraform_validate(&lines, label, max_bytes),
        ViewKind::AwsS3Ls => format_aws_s3_ls(&lines, max_bytes),
        ViewKind::AwsEc2Instances => format_aws_ec2_instances(&lines, max_bytes),
        ViewKind::CloudTable(label, table_kind) => {
            format_cloud_table(&lines, label, table_kind, max_bytes)
        }
    }?;
    (rendered.len() <= max_bytes && rendered.len() < text.len()).then_some(rendered)
}

/// Verify every occurrence of `flags` (plus optional attached `-o<val>` forms)
/// before `--` has a present value satisfying `pred`.
fn all_flag_values_ok(
    args: &[&str],
    flags: &[&str],
    allow_attached_short_o: bool,
    pred: impl Fn(&str) -> bool,
) -> bool {
    let mut i = 0;
    while i < args.len() {
        let arg = args[i];
        if arg == "--" {
            break;
        }
        if let Some((flag, val)) = arg.split_once('=') {
            if flags.contains(&flag) && !pred(val) {
                return false;
            }
            i += 1;
            continue;
        }
        if flags.contains(&arg) {
            i += 1;
            let Some(&val) = args.get(i) else {
                return false;
            };
            if !pred(val) {
                return false;
            }
            i += 1;
            continue;
        }
        if allow_attached_short_o
            && let Some(attached) = arg.strip_prefix("-o")
            && !attached.is_empty()
            && !arg.starts_with("--")
            && !pred(attached)
        {
            return false;
        }
        i += 1;
    }
    true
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
            let rest = skip_flags(
                args,
                &[
                    "-n",
                    "--namespace",
                    "--context",
                    "--kubeconfig",
                    "--cluster",
                    "--user",
                    "--as",
                    "--as-group",
                    "--request-timeout",
                    "-v",
                    "--v",
                    "--field-manager",
                ],
                &["--insecure-skip-tls-verify", "--server-side"],
            );
            match rest {
                ["diff", tail @ ..] => {
                    if has_flag(tail, &["-h", "--help", "-o", "--output"]) {
                        return None;
                    }
                    let label = if prog == "oc" {
                        "oc diff"
                    } else {
                        "kubectl diff"
                    };
                    Some(ViewKind::KubeDiff(label))
                }
                ["rollout", "history", tail @ ..] => {
                    if has_flag(tail, &["-h", "--help", "-o", "--output", "--revision"])
                        || tail
                            .iter()
                            .any(|a| a.starts_with("-o") && a.len() > 2 && !a.starts_with("--"))
                    {
                        return None;
                    }
                    let label = if prog == "oc" {
                        "oc rollout history"
                    } else {
                        "kubectl rollout history"
                    };
                    Some(ViewKind::KubeRolloutHistory(label))
                }
                _ => None,
            }
        }
        prog @ ("terraform" | "tofu" | "terragrunt") => {
            if has_flag(args, &["-json", "--json", "-h", "--help", "--version"]) {
                return None;
            }
            let rest = skip_flags(
                args,
                &["-chdir", "--terragrunt-working-dir", "--working-dir"],
                &[],
            );
            let ["validate", ..] = rest else {
                return None;
            };
            let label = match prog {
                "tofu" => "tofu validate",
                "terragrunt" => "terragrunt validate",
                _ => "terraform validate",
            };
            Some(ViewKind::TerraformValidate(label))
        }
        "helm" => {
            if has_flag(args, &["--debug"]) {
                return None;
            }
            let rest = skip_flags(
                args,
                &[
                    "-n",
                    "--namespace",
                    "--kube-context",
                    "--kubeconfig",
                    "--kube-apiserver",
                    "--kube-as-user",
                    "--kube-as-group",
                    "--repository-config",
                    "--repository-cache",
                    "--registry-config",
                    "--burst-limit",
                    "--qps",
                ],
                &["--kube-insecure-skip-tls-verify"],
            );
            match rest {
                ["template", tail @ ..] => {
                    if has_flag(tail, &["-h", "--help", "--output-dir"]) {
                        return None;
                    }
                    Some(ViewKind::HelmManifest("helm template"))
                }
                ["get", "manifest", tail @ ..] => {
                    if has_flag(tail, &["-h", "--help"]) {
                        return None;
                    }
                    Some(ViewKind::HelmManifest("helm get manifest"))
                }
                ["history" | "hist", tail @ ..] => {
                    if has_blocked_flag(
                        tail,
                        &["-o", "--output", "--json", "--yaml", "-h", "--help"],
                        true,
                    ) {
                        return None;
                    }
                    Some(ViewKind::HelmHistory)
                }
                ["status", tail @ ..] => {
                    if has_blocked_flag(
                        tail,
                        &["-o", "--output", "--json", "--yaml", "-h", "--help"],
                        true,
                    ) {
                        return None;
                    }
                    Some(ViewKind::HelmStatus)
                }
                _ => None,
            }
        }
        "aws" => {
            if has_flag(args, &["--query", "--debug", "--generate-cli-skeleton"])
                || has_flag_value(args, &["--output", "-o"], &["json", "yaml", "yaml-stream"])
            {
                return None;
            }
            let rest = skip_flags(
                args,
                &[
                    "--profile",
                    "--region",
                    "--endpoint-url",
                    "--ca-bundle",
                    "--cli-connect-timeout",
                    "--cli-read-timeout",
                    "--color",
                ],
                &[
                    "--no-paginate",
                    "--no-sign-request",
                    "--no-verify-ssl",
                    "--no-cli-pager",
                ],
            );
            match rest {
                ["s3", "ls", ..] => Some(ViewKind::AwsS3Ls),
                ["ec2", "describe-instances", ..] => Some(ViewKind::AwsEc2Instances),
                ["cloudformation", "describe-stack-events", ..] => Some(ViewKind::CloudTable(
                    "aws cloudformation describe-stack-events",
                    CloudTableKind::AwsStackEvents,
                )),
                _ => None,
            }
        }
        "gcloud" => {
            if has_flag(args, &["--uri", "--raw-links"]) {
                return None;
            }
            if !all_flag_values_ok(args, &["--format"], false, |fmt| {
                fmt.as_bytes()
                    .get(..5)
                    .is_some_and(|p| p.eq_ignore_ascii_case(b"table"))
            }) {
                return None;
            }
            let rest = skip_flags(
                args,
                &[
                    "--project",
                    "--configuration",
                    "--account",
                    "--impersonate-service-account",
                    "--billing-project",
                    "--verbosity",
                    "--zone",
                    "--region",
                    "--location",
                ],
                &["--quiet", "-q"],
            );
            // Strict allowlist of non-secret read-only display listings.
            let label = match rest {
                ["compute", "instances", "list", ..] => "gcloud compute instances list",
                ["compute", "disks", "list", ..] => "gcloud compute disks list",
                ["compute", "forwarding-rules", "list", ..] => {
                    "gcloud compute forwarding-rules list"
                }
                ["compute", "addresses", "list", ..] => "gcloud compute addresses list",
                ["compute", "backend-services", "list", ..] => {
                    "gcloud compute backend-services list"
                }
                ["run", "services", "list", ..] => "gcloud run services list",
                ["run", "jobs", "list", ..] => "gcloud run jobs list",
                ["run", "revisions", "list", ..] => "gcloud run revisions list",
                ["container", "clusters", "list", ..] => "gcloud container clusters list",
                ["container", "node-pools", "list", ..] => "gcloud container node-pools list",
                ["sql", "instances", "list", ..] => "gcloud sql instances list",
                ["redis", "instances", "list", ..] => "gcloud redis instances list",
                ["functions", "list", ..] => "gcloud functions list",
                ["builds", "list", ..] => "gcloud builds list",
                ["projects", "list", ..] => "gcloud projects list",
                _ => return None,
            };
            Some(ViewKind::CloudTable(label, CloudTableKind::GcloudList))
        }
        "az" => {
            if has_flag(args, &["--query", "--debug", "--verbose", "--json"]) {
                return None;
            }
            if !all_flag_values_ok(args, &["-o", "--output"], true, |out| {
                out.eq_ignore_ascii_case("table")
            }) {
                return None;
            }
            let rest = skip_flags(
                args,
                &["--subscription"],
                &["--only-show-errors", "--no-wait"],
            );
            // Strict allowlist of non-secret read-only display listings.
            let label = match rest {
                ["vm", "list", ..] => "az vm list",
                ["aks", "list", ..] => "az aks list",
                ["aks", "nodepool", "list", ..] => "az aks nodepool list",
                ["webapp", "list", ..] => "az webapp list",
                ["functionapp", "list", ..] => "az functionapp list",
                ["containerapp", "list", ..] => "az containerapp list",
                ["container", "list", ..] => "az container list",
                ["group", "list", ..] => "az group list",
                ["resource", "list", ..] => "az resource list",
                ["network", "vnet", "list", ..] => "az network vnet list",
                ["network", "lb", "list", ..] => "az network lb list",
                _ => return None,
            };
            Some(ViewKind::CloudTable(label, CloudTableKind::AzList))
        }
        _ => None,
    }
}

#[inline]
fn indent_of(line: &str) -> usize {
    line.bytes().take_while(|&b| b == b' ').count()
}

/// Strip leading YAML node properties (`!tag`, `!!str`, `!<verbatim>`, `&anchor`)
/// before a scalar/flow value or mapping key. Returns `""` when the slice holds only
/// complete properties; leaves an unterminated verbatim tag (`!<...`) intact so callers
/// fail closed.
fn strip_yaml_properties(mut s: &str) -> &str {
    loop {
        s = s.trim_start_matches([' ', '\t']);
        if let Some(after) = s.strip_prefix("!<") {
            let Some(end) = after.find('>') else {
                break;
            };
            s = &after[end + 1..];
        } else if matches!(s.bytes().next(), Some(b'!' | b'&')) {
            match s.find([' ', '\t', ',', ']', '}']) {
                Some(end) if matches!(s.as_bytes()[end], b' ' | b'\t') => s = &s[end..],
                Some(end) => {
                    s = &s[end..];
                    break;
                }
                None => return "",
            }
        } else {
            break;
        }
    }
    s.trim_start_matches([' ', '\t'])
}

/// Strip an unquoted trailing YAML comment (` #...` or `\t#...`) from a plain slice.
#[inline]
fn strip_yaml_inline_comment(s: &str) -> &str {
    let s = s.split_once(" #").map_or(s, |(v, _)| v);
    s.split_once("\t#").map_or(s, |(v, _)| v)
}

fn unquote_yaml(raw: &str) -> &str {
    let s = strip_yaml_properties(raw.trim());
    let bytes = s.as_bytes();
    if let Some(&q @ (b'"' | b'\'')) = bytes.first() {
        let mut i = 1;
        while i < bytes.len() {
            let b = bytes[i];
            if q == b'"' && b == b'\\' {
                i += 2;
                continue;
            }
            if b == q {
                if q == b'\'' && bytes.get(i + 1) == Some(&b'\'') {
                    i += 2;
                    continue;
                }
                let tail = s[i + 1..].trim_start_matches([' ', '\t']);
                if tail.is_empty() || tail.starts_with('#') {
                    return &s[1..i];
                }
                break;
            }
            i += 1;
        }
    }
    let plain = strip_yaml_inline_comment(s).trim();
    if plain.starts_with('#') {
        return "";
    }
    plain
}

#[inline]
fn ends_with_ascii_icase(haystack: &str, suffix: &str) -> bool {
    haystack.len() >= suffix.len()
        && haystack.as_bytes()[haystack.len() - suffix.len()..]
            .eq_ignore_ascii_case(suffix.as_bytes())
}

fn human_bytes_bin(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    const TIB: f64 = 1024.0 * 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= TIB {
        format!("{:.1} TiB", b / TIB)
    } else if b >= GIB {
        format!("{:.1} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn is_warning_or_error(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with("Warning:")
        || t.starts_with("WARNING:")
        || t.starts_with("warning:")
        || t.starts_with("Error:")
        || t.starts_with("ERROR:")
        || t.starts_with("Error from server")
        || t.starts_with("error:")
        || t.starts_with("An error occurred")
        || t.starts_with("Unable to ")
        || t.contains(": warning:")
        || t.contains(": error:")
}

// ============================================================================
// 1. `kubectl diff` / `oc diff`
// ============================================================================

struct DiffResource<'a> {
    first_line: usize,
    last_line: usize,
    old_path: &'a str,
    new_path: &'a str,
    hunks: Vec<DiffHunk<'a>>,
}

struct DiffHunk<'a> {
    header: &'a str,
    lines: Vec<(usize, &'a str)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DiffLineClass {
    Noise(&'static str),
    RealChange,
    Context,
}

fn format_kube_diff(lines: &[Cow<'_, str>], label: &str, max_bytes: usize) -> Option<String> {
    let mut warnings: Vec<(usize, &str)> = Vec::new();
    let mut resources: Vec<DiffResource<'_>> = Vec::new();
    let mut cur: Option<DiffResource<'_>> = None;
    let mut in_hunk = false;

    let mut i = 0;
    while i < lines.len() {
        let line_no = i + 1;
        let line = lines[i].as_ref();

        if line.starts_with("diff ") {
            if let Some(res) = cur.take() {
                resources.push(res);
            }
            cur = Some(DiffResource {
                first_line: line_no,
                last_line: line_no,
                old_path: "",
                new_path: "",
                hunks: Vec::new(),
            });
            in_hunk = false;
            i += 1;
            continue;
        }

        if line.starts_with("--- ")
            && lines
                .get(i + 1)
                .is_some_and(|next| next.starts_with("+++ "))
        {
            let old_path = extract_diff_path(&line[4..]);
            let new_path = extract_diff_path(&lines[i + 1][4..]);
            let attach_to_cur = cur
                .as_ref()
                .is_some_and(|r| r.old_path.is_empty() && r.hunks.is_empty());
            if attach_to_cur {
                if let Some(res) = cur.as_mut() {
                    res.old_path = old_path;
                    res.new_path = new_path;
                    res.last_line = line_no + 1;
                }
            } else {
                if let Some(res) = cur.take() {
                    resources.push(res);
                }
                cur = Some(DiffResource {
                    first_line: line_no,
                    last_line: line_no + 1,
                    old_path,
                    new_path,
                    hunks: Vec::new(),
                });
            }
            in_hunk = false;
            i += 2;
            continue;
        }

        if line.starts_with("@@ ") && line.contains(" @@") {
            if let Some(res) = cur.as_mut() {
                res.last_line = line_no;
                res.hunks.push(DiffHunk {
                    header: line,
                    lines: Vec::new(),
                });
                in_hunk = true;
            }
            i += 1;
            continue;
        }

        if in_hunk
            && (line.starts_with(' ')
                || line.starts_with('+')
                || line.starts_with('-')
                || line.starts_with('\\')
                || line.is_empty())
        {
            if let Some(res) = cur.as_mut() {
                res.last_line = line_no;
                if let Some(hunk) = res.hunks.last_mut() {
                    hunk.lines.push((line_no, line));
                }
            }
            i += 1;
            continue;
        }

        if is_warning_or_error(line) {
            warnings.push((line_no, line.trim()));
        }
        in_hunk = false;
        i += 1;
    }
    if let Some(res) = cur.take() {
        resources.push(res);
    }

    // Fail closed if no unified diff hunks were parsed.
    if resources.is_empty() || resources.iter().all(|r| r.hunks.is_empty()) {
        return None;
    }

    struct RenderedDiff {
        id: String,
        status: &'static str,
        added: usize,
        removed: usize,
        metadata_only: bool,
        folded_keys: BTreeSet<&'static str>,
        first_line: usize,
        last_line: usize,
        body: String,
    }

    let mut rendered: Vec<RenderedDiff> = Vec::with_capacity(resources.len());
    for res in &resources {
        let id = identify_diff_resource(res);
        let mut added = 0usize;
        let mut removed = 0usize;
        let mut folded_keys: BTreeSet<&'static str> = BTreeSet::new();
        let mut body = String::new();
        let mut any_real_change = false;
        let mut saw_real_add = false;
        let mut saw_real_del = false;
        let mut saw_real_ctx = false;

        for hunk in &res.hunks {
            let classes = classify_hunk_lines(&hunk.lines);
            let mut hunk_has_real = false;
            for (idx, &(line_no, raw)) in hunk.lines.iter().enumerate() {
                match classes[idx] {
                    DiffLineClass::Noise(key) => {
                        folded_keys.insert(key);
                    }
                    DiffLineClass::RealChange => {
                        hunk_has_real = true;
                        any_real_change = true;
                        if raw.starts_with('+') {
                            added += 1;
                            saw_real_add = true;
                        } else if raw.starts_with('-') {
                            removed += 1;
                            saw_real_del = true;
                        }
                    }
                    DiffLineClass::Context => {
                        if !raw.trim().is_empty() {
                            saw_real_ctx = true;
                        }
                    }
                }
                let _ = line_no;
            }
            if !hunk_has_real {
                if !hunk.lines.is_empty() {
                    let h_first = hunk.lines[0].0;
                    let h_last = hunk.lines[hunk.lines.len() - 1].0;
                    let mut h_keys: BTreeSet<&'static str> = BTreeSet::new();
                    for c in &classes {
                        if let DiffLineClass::Noise(k) = c {
                            h_keys.insert(k);
                        }
                    }
                    if !h_keys.is_empty() {
                        let key_list = h_keys.into_iter().collect::<Vec<_>>().join(", ");
                        let _ = writeln!(
                            body,
                            "  ... [folded metadata: {key_list} ({} lines) {}]",
                            hunk.lines.len(),
                            range_tag(h_first, h_last)
                        );
                    }
                }
                continue;
            }

            let keep = select_kept_context(&hunk.lines, &classes);
            let _ = writeln!(body, "{}", hunk.header);
            let mut idx = 0;
            while idx < hunk.lines.len() {
                match classes[idx] {
                    DiffLineClass::Noise(_) => {
                        let start = idx;
                        let mut run_keys: BTreeSet<&'static str> = BTreeSet::new();
                        while idx < hunk.lines.len() {
                            if let DiffLineClass::Noise(k) = classes[idx] {
                                run_keys.insert(k);
                                idx += 1;
                            } else {
                                break;
                            }
                        }
                        let run_len = idx - start;
                        let first = hunk.lines[start].0;
                        let last = hunk.lines[idx - 1].0;
                        let key_list = run_keys.into_iter().collect::<Vec<_>>().join(", ");
                        let _ = writeln!(
                            body,
                            "  ... [folded metadata: {key_list} ({run_len} lines) {}]",
                            range_tag(first, last)
                        );
                    }
                    DiffLineClass::RealChange => {
                        let _ = writeln!(body, "{}", hunk.lines[idx].1);
                        idx += 1;
                    }
                    DiffLineClass::Context => {
                        if keep[idx] {
                            let _ = writeln!(body, "{}", hunk.lines[idx].1);
                            idx += 1;
                        } else {
                            let start = idx;
                            while idx < hunk.lines.len()
                                && classes[idx] == DiffLineClass::Context
                                && !keep[idx]
                            {
                                idx += 1;
                            }
                            let skipped = idx - start;
                            if skipped == 1 {
                                let _ = writeln!(body, "{}", hunk.lines[start].1);
                            } else {
                                let first = hunk.lines[start].0;
                                let last = hunk.lines[idx - 1].0;
                                let _ = writeln!(
                                    body,
                                    "  ... [{skipped} unchanged lines {}]",
                                    range_tag(first, last)
                                );
                            }
                        }
                    }
                }
            }
        }

        let is_new = res.old_path == "/dev/null"
            || (saw_real_add && !saw_real_del && !saw_real_ctx && any_real_change);
        let is_del = res.new_path == "/dev/null"
            || (saw_real_del && !saw_real_add && !saw_real_ctx && any_real_change);
        let status = if !any_real_change {
            "metadata-only"
        } else if is_new {
            "new"
        } else if is_del {
            "deleted"
        } else {
            "modified"
        };

        rendered.push(RenderedDiff {
            id,
            status,
            added,
            removed,
            metadata_only: !any_real_change,
            folded_keys,
            first_line: res.first_line,
            last_line: res.last_line,
            body,
        });
    }

    let real_count = rendered.iter().filter(|r| !r.metadata_only).count();
    let meta_only_count = rendered.len() - real_count;

    let mut header = String::with_capacity(128 + warnings.len() * 64);
    let _ = write!(header, "{label}: {} resource(s)", rendered.len());
    if meta_only_count > 0 {
        let _ = writeln!(
            header,
            " ({real_count} changed, {meta_only_count} metadata-only) {}",
            range_tag(1, lines.len())
        );
    } else {
        let total_add: usize = rendered.iter().map(|r| r.added).sum();
        let total_del: usize = rendered.iter().map(|r| r.removed).sum();
        let _ = writeln!(
            header,
            " (+{total_add} -{total_del}) {}",
            range_tag(1, lines.len())
        );
    }
    for (n, warn) in &warnings {
        let _ = writeln!(header, "{warn} {}", range_tag(*n, *n));
    }

    // Assemble full output: changed resources first, then compact one-line metadata-only entries.
    let estimated_full = header.len()
        + rendered
            .iter()
            .map(|r| {
                if r.metadata_only {
                    96
                } else {
                    r.body.len() + 80
                }
            })
            .sum::<usize>();
    let mut full = String::with_capacity(estimated_full);
    full.push_str(&header);
    for r in rendered.iter().filter(|r| !r.metadata_only) {
        let _ = writeln!(
            full,
            "=== {} [{}] (+{} -{}) {}",
            r.id,
            r.status,
            r.added,
            r.removed,
            range_tag(r.first_line, r.last_line)
        );
        full.push_str(&r.body);
    }
    for r in rendered.iter().filter(|r| r.metadata_only) {
        let keys = if r.folded_keys.is_empty() {
            "no spec changes".to_owned()
        } else {
            r.folded_keys.iter().copied().collect::<Vec<_>>().join(", ")
        };
        let _ = writeln!(
            full,
            "=== {} (metadata-only diff; folded: {keys}) {}",
            r.id,
            range_tag(r.first_line, r.last_line)
        );
    }
    if full.len() <= max_bytes {
        return Some(full);
    }

    // Budgeted fallback: keep header + warnings, show changed resources within budget,
    // collapse metadata-only resources to a single summary line.
    let mut out = header;
    let meta_footer = if meta_only_count > 0 {
        let m_first = rendered
            .iter()
            .filter(|r| r.metadata_only)
            .map(|r| r.first_line)
            .min()
            .unwrap_or(1);
        let m_last = rendered
            .iter()
            .filter(|r| r.metadata_only)
            .map(|r| r.last_line)
            .max()
            .unwrap_or(m_first);
        let names: Vec<&str> = rendered
            .iter()
            .filter(|r| r.metadata_only)
            .take(5)
            .map(|r| r.id.as_str())
            .collect();
        let extra = meta_only_count.saturating_sub(names.len());
        if extra > 0 {
            format!(
                "Metadata-only ({meta_only_count}): {}, +{extra} more {}\n",
                names.join(", "),
                range_tag(m_first, m_last)
            )
        } else {
            format!(
                "Metadata-only ({meta_only_count}): {} {}\n",
                names.join(", "),
                range_tag(m_first, m_last)
            )
        }
    } else {
        String::new()
    };

    let changed: Vec<&RenderedDiff> = rendered.iter().filter(|r| !r.metadata_only).collect();
    let reserve = meta_footer.len() + 80;
    for (idx, r) in changed.iter().enumerate() {
        let sec_hdr = format!(
            "=== {} [{}] (+{} -{}) {}\n",
            r.id,
            r.status,
            r.added,
            r.removed,
            range_tag(r.first_line, r.last_line)
        );
        if out.len() + sec_hdr.len() + r.body.len() + reserve <= max_bytes {
            out.push_str(&sec_hdr);
            out.push_str(&r.body);
        } else {
            let remaining_hdrs = changed.len().saturating_sub(idx + 1) * 56;
            let avail = max_bytes.saturating_sub(out.len() + sec_hdr.len() + reserve);
            let slice_cap = avail.saturating_sub(remaining_hdrs.min(avail / 2));
            if out.len() + sec_hdr.len() + meta_footer.len() <= max_bytes {
                out.push_str(&sec_hdr);
                if slice_cap >= 80 {
                    out.push_str(&truncate_block_lines(
                        &r.body,
                        slice_cap,
                        r.first_line,
                        r.last_line,
                    ));
                }
            } else {
                let first = r.first_line;
                let last = changed.last().map_or(r.last_line, |x| x.last_line);
                let omitted = changed.len() - idx;
                let tail = format!(
                    "+{omitted} more changed resources {}\n",
                    range_tag(first, last)
                );
                if out.len() + tail.len() + meta_footer.len() <= max_bytes {
                    out.push_str(&tail);
                }
                break;
            }
        }
    }
    if out.len() + meta_footer.len() <= max_bytes {
        out.push_str(&meta_footer);
    }
    (out.len() <= max_bytes).then_some(out)
}

fn truncate_block_lines(body: &str, max_bytes: usize, first: usize, last: usize) -> String {
    let note = format!("  ... [truncated; full diff {}]\n", range_tag(first, last));
    if body.len() <= max_bytes {
        return body.to_owned();
    }
    let cap = max_bytes.saturating_sub(note.len());
    let mut out = String::new();
    for line in body.split_inclusive('\n') {
        if out.len() + line.len() > cap {
            break;
        }
        out.push_str(line);
    }
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&note);
    out
}

fn extract_diff_path(rest: &str) -> &str {
    rest.split('\t').next().unwrap_or(rest).trim()
}

fn identify_diff_resource(res: &DiffResource<'_>) -> String {
    // Prefer YAML fields when present in hunks; fall back to kubectl diff temp filename.
    let mut kind: Option<&str> = None;
    let mut name: Option<&str> = None;
    let mut namespace: Option<&str> = None;
    let mut kind_fallback: Option<&str> = None;
    let mut name_fallback: Option<&str> = None;
    let mut ns_fallback: Option<&str> = None;

    for hunk in &res.hunks {
        let mut in_metadata = false;
        for &(_, raw) in &hunk.lines {
            let (prefix, body) = split_diff_prefix(raw);
            if prefix == '\\' || body.trim().is_empty() {
                continue;
            }
            let ind = indent_of(body);
            let trimmed = body.trim();
            if ind == 0 {
                in_metadata = trimmed == "metadata:";
                if let Some(val) = trimmed.strip_prefix("kind:") {
                    let v = unquote_yaml(val);
                    if !v.is_empty() {
                        if prefix == '-' {
                            if kind_fallback.is_none() {
                                kind_fallback = Some(v);
                            }
                        } else if kind.is_none() {
                            kind = Some(v);
                        }
                    }
                }
            } else if in_metadata && ind == 2 {
                if let Some(val) = trimmed.strip_prefix("name:") {
                    let v = unquote_yaml(val);
                    if !v.is_empty() {
                        if prefix == '-' {
                            if name_fallback.is_none() {
                                name_fallback = Some(v);
                            }
                        } else if name.is_none() {
                            name = Some(v);
                        }
                    }
                } else if let Some(val) = trimmed.strip_prefix("namespace:") {
                    let v = unquote_yaml(val);
                    if !v.is_empty() {
                        if prefix == '-' {
                            if ns_fallback.is_none() {
                                ns_fallback = Some(v);
                            }
                        } else if namespace.is_none() {
                            namespace = Some(v);
                        }
                    }
                }
            }
        }
    }

    let kind = kind.or(kind_fallback);
    let name = name.or(name_fallback);
    let namespace = namespace.or(ns_fallback);

    if let (Some(k), Some(n)) = (kind, name) {
        return match namespace {
            Some(ns) => format!("{k}/{ns}/{n}"),
            None => format!("{k}/{n}"),
        };
    }

    let path = if !res.new_path.is_empty() && res.new_path != "/dev/null" {
        res.new_path
    } else {
        res.old_path
    };
    parse_kube_diff_path(path)
}

fn parse_kube_diff_path(path: &str) -> String {
    let file = Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(path);
    let parts: Vec<&str> = file.split('.').collect();
    for i in 0..parts.len().saturating_sub(1) {
        if KUBE_API_VERSION.is_match(parts[i])
            && parts[i + 1]
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_uppercase())
        {
            let kind = parts[i + 1];
            let tail = &parts[i + 2..];
            return match tail {
                [] => kind.to_owned(),
                ["", rest @ ..] if !rest.is_empty() => format!("{kind}/{}", rest.join(".")),
                [single] => format!("{kind}/{single}"),
                [ns, rest @ ..] => format!("{kind}/{ns}/{}", rest.join(".")),
            };
        }
    }
    file.to_owned()
}

fn split_diff_prefix(raw: &str) -> (char, &str) {
    let mut chars = raw.chars();
    match chars.next() {
        Some(ch @ (' ' | '+' | '-' | '\\')) => (ch, chars.as_str()),
        _ => (' ', raw),
    }
}

fn classify_hunk_lines(lines: &[(usize, &str)]) -> Vec<DiffLineClass> {
    let mut out = Vec::with_capacity(lines.len());
    let mut top_section: Option<String> = None;
    // Active metadata noise block: (label, base_indent, allow_same_indent_seq)
    let mut active_noise: Option<(&'static str, usize, bool)> = None;

    for &(_, raw) in lines {
        let (prefix, body) = split_diff_prefix(raw);
        if prefix == '\\' {
            out.push(DiffLineClass::Context);
            continue;
        }
        let trimmed = body.trim();
        let ind = indent_of(body);

        if let Some((noise_label, noise_ind, allow_seq)) = active_noise {
            if trimmed.is_empty() {
                out.push(DiffLineClass::Noise(noise_label));
                continue;
            }
            let still_in_noise = ind > noise_ind
                || (allow_seq && ind == noise_ind && (trimmed == "-" || trimmed.starts_with("- ")));
            if still_in_noise {
                out.push(DiffLineClass::Noise(noise_label));
                continue;
            }
            active_noise = None;
        }

        if !trimmed.is_empty()
            && ind == 0
            && !trimmed.starts_with('#')
            && !trimmed.starts_with('-')
            && let Some((key, _)) = trimmed.split_once(':')
        {
            top_section = Some(unquote_yaml(key).to_owned());
        }

        let in_meta = top_section.is_none() || top_section.as_deref() == Some("metadata");
        if in_meta
            && !trimmed.is_empty()
            && !trimmed.starts_with('#')
            && let Some((noise_label, allow_seq)) = detect_metadata_noise_key(trimmed, ind)
        {
            active_noise = Some((noise_label, ind, allow_seq));
            out.push(DiffLineClass::Noise(noise_label));
            continue;
        }

        if matches!(prefix, '+' | '-') {
            out.push(DiffLineClass::RealChange);
        } else {
            out.push(DiffLineClass::Context);
        }
    }
    out
}

fn detect_metadata_noise_key(trimmed: &str, indent: usize) -> Option<(&'static str, bool)> {
    let (raw_key, _) = trimmed.split_once(':')?;
    let key = unquote_yaml(raw_key);
    match (key, indent) {
        ("managedFields", 2) => Some(("managedFields", true)),
        ("resourceVersion", 2) => Some(("resourceVersion", false)),
        ("uid", 2) => Some(("uid", false)),
        ("generation", 2) => Some(("generation", false)),
        ("creationTimestamp", 2) => Some(("creationTimestamp", false)),
        ("selfLink", 2) => Some(("selfLink", false)),
        ("kubectl.kubernetes.io/last-applied-configuration", ind) if ind >= 4 => {
            Some(("last-applied-configuration", false))
        }
        _ => None,
    }
}

/// Choose which non-noise context lines to keep around real changes:
/// - up to 2 non-noise lines before/after every `RealChange`
/// - structural YAML ancestor lines (decreasing indent) immediately above each `RealChange`
fn select_kept_context(lines: &[(usize, &str)], classes: &[DiffLineClass]) -> Vec<bool> {
    const RADIUS: usize = 2;
    let mut keep = vec![false; lines.len()];
    for (idx, &class) in classes.iter().enumerate() {
        if class != DiffLineClass::RealChange {
            continue;
        }
        keep[idx] = true;
        // Mark up to RADIUS non-noise lines before and after.
        let mut seen = 0;
        let mut back = idx;
        while back > 0 && seen < RADIUS {
            back -= 1;
            if matches!(classes[back], DiffLineClass::Noise(_)) {
                continue;
            }
            keep[back] = true;
            seen += 1;
        }
        let mut seen = 0;
        let mut fwd = idx + 1;
        while fwd < lines.len() && seen < RADIUS {
            if matches!(classes[fwd], DiffLineClass::Noise(_)) {
                fwd += 1;
                continue;
            }
            keep[fwd] = true;
            seen += 1;
            fwd += 1;
        }
        // Keep structural YAML ancestor context lines (strictly smaller indent).
        let (_, change_body) = split_diff_prefix(lines[idx].1);
        let mut target_indent = indent_of(change_body);
        let mut scan = idx;
        while scan > 0 && target_indent > 0 {
            scan -= 1;
            if classes[scan] != DiffLineClass::Context {
                continue;
            }
            let (_, body) = split_diff_prefix(lines[scan].1);
            let trimmed = body.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let ind = indent_of(body);
            if ind < target_indent {
                keep[scan] = true;
                target_indent = ind;
            }
        }
    }
    keep
}

// ============================================================================
// 2. `helm template` / `helm get manifest`
// ============================================================================

struct HelmManifestDoc<'a> {
    first_line: usize,
    last_line: usize,
    source: Option<&'a str>,
    kind: &'a str,
    name: &'a str,
    namespace: Option<&'a str>,
    summary: String,
}

#[inline]
fn is_helm_notes_header(trimmed: &str) -> bool {
    trimmed == "NOTES:" || trimmed.starts_with("NOTES: ")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BlockScalarLine {
    None,
    Opens(usize),
    Pending(usize),
    KeepPending,
    Ambiguous,
}

/// Split a YAML mapping line (`[props] key: value`) at the first mapping `:` outside
/// quotes after stripping leading YAML node properties (`&a`, `!tag`, `!<...>`).
fn split_yaml_mapping(raw: &str) -> Option<(&str, &str)> {
    let s = strip_yaml_properties(raw.trim_start_matches([' ', '\t']));
    let bytes = s.as_bytes();
    let first = *bytes.first()?;
    if matches!(first, b'#' | b'{' | b'[' | b'?') {
        return None;
    }
    if matches!(first, b'"' | b'\'') {
        let mut i = 1;
        while i < bytes.len() {
            let b = bytes[i];
            if first == b'"' && b == b'\\' {
                i += 2;
                continue;
            }
            if b == first {
                if first == b'\'' && bytes.get(i + 1) == Some(&b'\'') {
                    i += 2;
                    continue;
                }
                let mut j = i + 1;
                while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
                    j += 1;
                }
                if bytes.get(j) == Some(&b':') {
                    return Some((&s[..=i], &s[j + 1..]));
                }
                return None;
            }
            i += 1;
        }
        return None;
    }
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'#' && (i == 0 || matches!(bytes[i - 1], b' ' | b'\t')) {
            return None;
        }
        if b == b':' && bytes.get(i + 1).is_none_or(|&n| matches!(n, b' ' | b'\t')) {
            let key = s[..i].trim_end_matches([' ', '\t']);
            if key.is_empty() {
                return None;
            }
            return Some((key, &s[i + 1..]));
        }
        i += 1;
    }
    None
}

fn is_yaml_block_scalar_header(rest: &str) -> bool {
    let val = strip_yaml_inline_comment(rest).trim();
    let val = strip_yaml_properties(val);
    let Some(tail) = val.strip_prefix(['|', '>']) else {
        return false;
    };
    if tail.len() > 2 {
        return false;
    }
    let mut saw_chomp = false;
    let mut saw_indent = false;
    for b in tail.bytes() {
        match b {
            b'-' | b'+' if !saw_chomp => saw_chomp = true,
            b'1'..=b'9' if !saw_indent => saw_indent = true,
            _ => return false,
        }
    }
    true
}

/// Whether `line` opens a YAML block scalar (`|`, `>`, `|-`, `|+`, `|2-`, `!!str |`, `&a |`,
/// including standalone `|`/`>` on the next indented line after bare `-` or `key:`), opens a
/// pending value container, or is `Ambiguous` when mixing block indicators with malformed keys.
fn classify_yaml_block_scalar(line: &str, pending_parent: Option<usize>) -> BlockScalarLine {
    let ind = indent_of(line);
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return BlockScalarLine::None;
    }
    let mut content = trimmed;
    let mut last_dash_col = ind;
    let mut saw_dash = false;
    while let Some(rest) = content
        .strip_prefix("- ")
        .or_else(|| content.strip_prefix("-\t"))
    {
        last_dash_col = ind + (trimmed.len() - content.len());
        content = rest.trim_start_matches([' ', '\t']);
        saw_dash = true;
    }
    let key_col = ind + (trimmed.len() - content.len());

    if let Some((_, val)) = split_yaml_mapping(content) {
        if is_yaml_block_scalar_header(val) {
            return BlockScalarLine::Opens(key_col);
        }
        let val_clean = strip_yaml_properties(strip_yaml_inline_comment(val).trim());
        return if val_clean.is_empty() {
            BlockScalarLine::Pending(key_col)
        } else {
            BlockScalarLine::None
        };
    }
    if is_yaml_block_scalar_header(content) {
        if saw_dash {
            return BlockScalarLine::Opens(last_dash_col);
        }
        // Standalone `|`/`>` on the next indented line after bare `-` or `key:`:
        // body lines only need more indent than that parent, not more than `|`.
        let base = pending_parent.filter(|&p| p < ind).unwrap_or(ind);
        return BlockScalarLine::Opens(base);
    }
    if content == "-" {
        return BlockScalarLine::Pending(key_col);
    }
    let stripped = strip_yaml_properties(strip_yaml_inline_comment(content).trim());
    if stripped.is_empty() {
        return if saw_dash {
            BlockScalarLine::Pending(last_dash_col)
        } else {
            BlockScalarLine::KeepPending
        };
    }
    if stripped.starts_with(['"', '\''])
        && stripped
            .rsplit_once(':')
            .is_some_and(|(_, tail)| is_yaml_block_scalar_header(tail))
    {
        return BlockScalarLine::Ambiguous;
    }
    BlockScalarLine::None
}

/// Combined multiline quote/flow + block-scalar cursor shared across the Helm YAML passes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct YamlCursor {
    state: YamlState,
    block_indent: Option<usize>,
    pending_parent: Option<usize>,
}

impl YamlCursor {
    #[inline]
    fn in_block(&mut self, ind: usize) -> bool {
        if let Some(base_ind) = self.block_indent {
            if ind > base_ind {
                return true;
            }
            self.block_indent = None;
        }
        false
    }

    fn advance_outside(&mut self, line: &str) -> Option<usize> {
        match classify_yaml_block_scalar(line, self.pending_parent) {
            BlockScalarLine::Opens(base_ind) => {
                self.block_indent = Some(base_ind);
                self.pending_parent = None;
                Some(0)
            }
            BlockScalarLine::Ambiguous => None,
            kind => {
                match kind {
                    BlockScalarLine::Pending(col) => self.pending_parent = Some(col),
                    BlockScalarLine::KeepPending => {}
                    _ => self.pending_parent = None,
                }
                let (next, keys) = advance_yaml_state(line, YamlState::default());
                self.state = next;
                (!self.state.ambiguous).then_some(keys)
            }
        }
    }
}

/// Multiline YAML scalar & flow-collection nesting state tracked across lines so
/// scalar bodies and multiline `{...}`/`[...]` flow mappings cannot forge col-0
/// directives (`kind:`, `type:`, `WARNING:`, `NOTES:`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct YamlState {
    open_quote: Option<u8>,
    flow_depth: usize,
    /// Whether the current entry at `flow_depth == 1` has already seen its key/value `:`.
    flow_entry_has_colon: bool,
    /// Set when a multiline quoted key closes into `:`, which cannot be screened line by line.
    ambiguous: bool,
}

impl YamlState {
    #[inline]
    fn in_multiline(self) -> bool {
        self.open_quote.is_some() || self.flow_depth > 0
    }
}

/// Advance quote (`\"`/`\\` and `''` escape-aware) and flow (`{...}`/`[...]`) nesting
/// across `line`, opening quotes only at YAML value/token starts (never mid-plain-scalar).
/// Returns `(next_state, top_level_flow_keys_seen)` for safe key counting without retaining values.
fn advance_yaml_state(line: &str, mut state: YamlState) -> (YamlState, usize) {
    let bytes = line.as_bytes();
    let mut i = 0;
    let mut flow_keys = 0usize;
    let started_in_quote = state.open_quote.is_some();
    let mut closed_multiline_quote = false;
    let mut expect_token = !started_in_quote;
    let mut just_closed_quote = false;
    let mut saw_block_colon = false;

    while i < bytes.len() {
        let b = bytes[i];
        match state.open_quote {
            Some(b'"') => {
                if b == b'\\' {
                    // Escape the next byte on this line; a trailing `\` escapes the line break.
                    i += 2;
                    continue;
                }
                if b == b'"' {
                    state.open_quote = None;
                    expect_token = false;
                    just_closed_quote = true;
                    if started_in_quote {
                        closed_multiline_quote = true;
                    }
                }
                i += 1;
            }
            Some(b'\'') => {
                if b == b'\'' {
                    if bytes.get(i + 1) == Some(&b'\'') {
                        i += 2;
                        continue;
                    }
                    state.open_quote = None;
                    expect_token = false;
                    just_closed_quote = true;
                    if started_in_quote {
                        closed_multiline_quote = true;
                    }
                }
                i += 1;
            }
            _ => {
                if b == b'#' && (i == 0 || matches!(bytes[i - 1], b' ' | b'\t')) {
                    break;
                }
                if matches!(b, b' ' | b'\t') {
                    i += 1;
                    continue;
                }
                if expect_token && matches!(b, b'!' | b'&') {
                    if b == b'!' && bytes.get(i + 1) == Some(&b'<') {
                        i += 2;
                        while i < bytes.len() && bytes[i] != b'>' {
                            i += 1;
                        }
                        if i < bytes.len() {
                            i += 1;
                        }
                    } else {
                        // Skip YAML tag (`!!str`, `!tag`) or anchor (`&a`) before the token.
                        while i < bytes.len()
                            && !matches!(bytes[i], b' ' | b'\t' | b',' | b']' | b'}')
                        {
                            i += 1;
                        }
                    }
                    continue;
                }
                if expect_token && matches!(b, b'"' | b'\'') {
                    state.open_quote = Some(b);
                    expect_token = false;
                    just_closed_quote = false;
                    i += 1;
                    continue;
                }
                if (state.flow_depth > 0 || expect_token) && matches!(b, b'{' | b'[') {
                    if state.flow_depth == 0 {
                        state.flow_entry_has_colon = false;
                    }
                    state.flow_depth += 1;
                    expect_token = true;
                    just_closed_quote = false;
                    i += 1;
                    continue;
                }
                if state.flow_depth > 0 && matches!(b, b'}' | b']') {
                    state.flow_depth -= 1;
                    if state.flow_depth == 0 {
                        state.flow_entry_has_colon = false;
                    }
                    expect_token = false;
                    just_closed_quote = false;
                    i += 1;
                    continue;
                }
                if state.flow_depth > 0 && b == b',' {
                    if state.flow_depth == 1 {
                        state.flow_entry_has_colon = false;
                    }
                    expect_token = true;
                    just_closed_quote = false;
                    i += 1;
                    continue;
                }
                if b == b':' {
                    let next_ws_or_eol =
                        bytes.get(i + 1).is_none_or(|&n| matches!(n, b' ' | b'\t'));
                    if state.flow_depth > 0 {
                        let next_flow_sep = bytes
                            .get(i + 1)
                            .is_none_or(|&n| matches!(n, b' ' | b'\t' | b',' | b']' | b'}'));
                        if just_closed_quote || next_flow_sep {
                            if (closed_multiline_quote && just_closed_quote) || expect_token {
                                state.ambiguous = true;
                            }
                            if state.flow_depth == 1 && !state.flow_entry_has_colon {
                                flow_keys += 1;
                                state.flow_entry_has_colon = true;
                            }
                            expect_token = true;
                            just_closed_quote = false;
                            i += 1;
                            continue;
                        }
                    } else if !saw_block_colon && (just_closed_quote || next_ws_or_eol) {
                        if closed_multiline_quote && just_closed_quote {
                            state.ambiguous = true;
                        }
                        saw_block_colon = true;
                        expect_token = true;
                        just_closed_quote = false;
                        i += 1;
                        continue;
                    }
                }
                if expect_token && b == b'?' {
                    let next_sep = if state.flow_depth > 0 {
                        bytes
                            .get(i + 1)
                            .is_none_or(|&n| matches!(n, b' ' | b'\t' | b',' | b']' | b'}'))
                    } else {
                        bytes.get(i + 1).is_none_or(|&n| matches!(n, b' ' | b'\t'))
                    };
                    if next_sep {
                        if state.flow_depth > 0 {
                            state.ambiguous = true;
                        }
                        just_closed_quote = false;
                        i += 1;
                        continue;
                    }
                }
                if state.flow_depth == 0
                    && expect_token
                    && b == b'-'
                    && bytes.get(i + 1).is_none_or(|&n| matches!(n, b' ' | b'\t'))
                {
                    just_closed_quote = false;
                    i += 1;
                    continue;
                }
                expect_token = false;
                just_closed_quote = false;
                i += 1;
            }
        }
    }
    (state, flow_keys)
}

#[inline]
fn is_yaml_doc_sep(line: &str, trimmed: &str) -> bool {
    yaml_doc_marker_rest(line, trimmed, "---").is_some()
}

/// Text after a col-0 YAML document marker (`---` or `...`) followed by EOL, space or tab;
/// `None` when `line` is not that marker.
#[inline]
fn yaml_doc_marker_rest<'a>(line: &str, trimmed: &'a str, marker: &str) -> Option<&'a str> {
    if indent_of(line) != 0 {
        return None;
    }
    let rest = trimmed.strip_prefix(marker)?;
    if rest.is_empty() {
        return Some("");
    }
    rest.starts_with([' ', '\t']).then(|| rest.trim_start())
}

/// How a `kind:` value reads for Secret screening.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KindValue {
    /// `Secret`/`SecretList`, or a form that cannot be checked on this line (escapes, aliases,
    /// block or unterminated scalars, flow collections): treated as a Secret (fail closed).
    Secret,
    /// A `*List` kind that may wrap Secrets.
    List,
    Other,
    /// No value on this line (`kind:` or `kind: !!str`): the value continues on the next line.
    Empty,
}

/// Classify the raw text after `kind:` without decoding it, failing closed on anything
/// that could spell `*Secret` / `*SecretList` through YAML escapes, aliases or multi-line scalars.
fn classify_kind_value(raw: &str) -> KindValue {
    let s = strip_yaml_properties(raw.trim());
    if s.is_empty() || s.starts_with('#') {
        return KindValue::Empty;
    }
    if s.starts_with(['!', '&']) {
        return KindValue::Secret;
    }
    let value = match s.as_bytes()[0] {
        b'*' | b'|' | b'>' | b'{' | b'[' => return KindValue::Secret,
        b'"' => {
            let inner = &s[1..];
            if inner.contains('\\') {
                return KindValue::Secret;
            }
            match inner.find('"') {
                Some(end) => &inner[..end],
                None => return KindValue::Secret,
            }
        }
        b'\'' => {
            let inner = &s[1..];
            match inner.find('\'') {
                Some(end) => &inner[..end],
                None => return KindValue::Secret,
            }
        }
        _ => strip_yaml_inline_comment(s).trim(),
    };
    if ends_with_ascii_icase(value, "secret") || ends_with_ascii_icase(value, "secretlist") {
        KindValue::Secret
    } else if ends_with_ascii_icase(value, "list") {
        KindValue::List
    } else {
        KindValue::Other
    }
}

/// Whether a raw mapping key may be `kind` (case-insensitive, or an alias / double-quoted
/// key with escapes that could decode to it, after stripping any YAML node properties).
fn yaml_key_may_be_kind(raw_key: &str) -> bool {
    let k = strip_yaml_properties(raw_key.trim());
    unquote_yaml(k).eq_ignore_ascii_case("kind")
        || (k.starts_with('"') && k.contains('\\'))
        || k.starts_with('*')
}

#[inline]
fn starts_yaml_doc_key(trimmed: &str) -> bool {
    let Some((k, _)) = split_yaml_mapping(trimmed) else {
        return false;
    };
    matches!(
        unquote_yaml(k),
        "apiVersion"
            | "kind"
            | "metadata"
            | "data"
            | "binaryData"
            | "stringData"
            | "type"
            | "immutable"
            | "items"
            | "spec"
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FlowKindCheck {
    None,
    Secret,
    Ambiguous,
}

/// Detect `kind: *Secret` / `kind: *SecretList`, explicit `?` keys, or uncolonized `kind`
/// tokens inside inline or multiline YAML flow syntax.
fn flow_line_check(line: &str) -> FlowKindCheck {
    let bytes = line.as_bytes();
    let mut i = 0;
    let mut quote: u8 = 0;
    let mut after_colon = false;
    let mut found_secret = false;
    while i < bytes.len() {
        let b = bytes[i];
        if quote != 0 {
            if quote == b'"' && b == b'\\' {
                i += 2;
                continue;
            }
            if b == quote {
                if quote == b'\'' && bytes.get(i + 1) == Some(&b'\'') {
                    i += 2;
                    continue;
                }
                quote = 0;
            }
            i += 1;
            continue;
        }
        if b == b'#' && (i == 0 || matches!(bytes[i - 1], b' ' | b'\t')) {
            break;
        }
        let at_key_boundary =
            i == 0 || matches!(bytes[i - 1], b' ' | b'\t' | b'{' | b',' | b'[' | b'>');
        if at_key_boundary {
            if b == b'?'
                && bytes
                    .get(i + 1)
                    .is_none_or(|&n| matches!(n, b' ' | b'\t' | b',' | b']' | b'}'))
            {
                return FlowKindCheck::Ambiguous;
            }
            let ci = |at: usize, pat: &[u8]| {
                bytes
                    .get(at..at + pat.len())
                    .is_some_and(|s| s.eq_ignore_ascii_case(pat))
            };
            let key_end = if ci(i, b"\"kind\"") || ci(i, b"'kind'") {
                Some(i + 6)
            } else if ci(i, b"kind")
                && bytes
                    .get(i + 4)
                    .is_none_or(|&n| matches!(n, b' ' | b'\t' | b':' | b'#' | b',' | b'}' | b']'))
            {
                Some(i + 4)
            } else if b == b'"' {
                // A double-quoted key with escapes may decode to `kind`.
                let mut j = i + 1;
                let mut escaped = false;
                while j < bytes.len() && bytes[j] != b'"' {
                    if bytes[j] == b'\\' {
                        escaped = true;
                        j += 1;
                    }
                    j += 1;
                }
                (escaped && j < bytes.len()).then_some(j + 1)
            } else if b == b'*' {
                // An alias key (`*k: Secret`) may resolve to `kind`.
                let mut j = i + 1;
                while j < bytes.len()
                    && !matches!(bytes[j], b' ' | b'\t' | b':' | b',' | b'}' | b']')
                {
                    j += 1;
                }
                (j > i + 1).then_some(j)
            } else {
                None
            };
            if let Some(mut j) = key_end {
                while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
                    j += 1;
                }
                if bytes.get(j) == Some(&b':') {
                    let rest = strip_yaml_properties(&line[j + 1..]);
                    let val_raw = rest.split_once([',', '}', ']']).map_or(rest, |(v, _)| v);
                    if matches!(
                        classify_kind_value(val_raw),
                        KindValue::Secret | KindValue::Empty
                    ) {
                        found_secret = true;
                    }
                } else if !after_colon && bytes.get(j).is_none_or(|&n| n == b'#') {
                    // Uncolonized `kind` (or escaped/alias key) at EOL inside flow may be
                    // followed by `: Secret` on the next line.
                    return FlowKindCheck::Ambiguous;
                }
            }
        }
        if matches!(b, b',' | b'{' | b'[') {
            after_colon = false;
        } else if b == b':' {
            after_colon = true;
        }
        if matches!(b, b'"' | b'\'') {
            quote = b;
        }
        i += 1;
    }
    if found_secret {
        FlowKindCheck::Secret
    } else {
        FlowKindCheck::None
    }
}

/// If an open YAML quoted scalar (`"` or `'`) closes on `line`, return the suffix after
/// the closing quote so flow-mode screening still inspects tokens on the remainder of the line.
fn multiline_quote_tail(line: &str, open_quote: u8) -> Option<&str> {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if open_quote == b'"' {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                return Some(&line[i + 1..]);
            }
        } else if open_quote == b'\'' && b == b'\'' {
            if bytes.get(i + 1) == Some(&b'\'') {
                i += 2;
                continue;
            }
            return Some(&line[i + 1..]);
        }
        i += 1;
    }
    None
}

/// First-pass check over a `---`/`...`-delimited YAML document chunk (1-based inclusive line
/// range): `Some(true)` for `Secret`, `SecretList`, or a `*List` (or kind-less doc) containing a
/// `Secret`, regardless of YAML key order (e.g. `data:`/`stringData:` before `kind: Secret`).
/// `None` when the chunk cannot be screened line by line (flow-style or complex-key documents),
/// so the caller fails closed.
fn chunk_is_secret(lines: &[Cow<'_, str>], start: usize, end: usize) -> Option<bool> {
    let mut yaml = YamlCursor::default();
    let mut is_list = false;
    let mut kind_found = false;
    let mut has_data = false;
    let mut has_nested_secret = false;
    let mut seen_content = false;
    // Column of a `kind:` key whose value continues on the next line, and whether it is top-level.
    let mut pending_kind: Option<(usize, bool)> = None;

    for line_no in start..=end {
        let raw = lines[line_no - 1].as_ref();
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || is_yaml_doc_sep(raw, trimmed)
            || yaml_doc_marker_rest(raw, trimmed, "...").is_some()
        {
            continue;
        }
        let ind = indent_of(raw);
        if yaml.state.in_multiline() {
            let check_slice = match yaml.state.open_quote {
                None => Some(raw),
                Some(q) if yaml.state.flow_depth > 0 => multiline_quote_tail(raw, q),
                Some(_) => None,
            };
            if let Some(slice) = check_slice {
                match flow_line_check(slice) {
                    FlowKindCheck::Ambiguous => return None,
                    FlowKindCheck::Secret => has_nested_secret = true,
                    FlowKindCheck::None => {}
                }
            }
            yaml.state = advance_yaml_state(raw, yaml.state).0;
            if yaml.state.ambiguous {
                return None;
            }
            continue;
        }
        if yaml.in_block(ind) || trimmed.starts_with('#') {
            continue;
        }
        if !seen_content {
            seen_content = true;
            if strip_yaml_properties(trimmed).starts_with(['{', '[', '|', '>']) {
                return None;
            }
        }

        if let Some((key_col, top)) = pending_kind.take()
            && ind > key_col
        {
            let mapping_like = trimmed == "-"
                || trimmed.starts_with("- ")
                || trimmed.starts_with("-\t")
                || split_yaml_mapping(trimmed).is_some();
            let class = if !mapping_like {
                classify_kind_value(trimmed)
            } else {
                KindValue::Other
            };
            match (class, top) {
                (KindValue::Secret | KindValue::Empty, true) => return Some(true),
                (KindValue::Secret | KindValue::Empty, false) => has_nested_secret = true,
                (KindValue::List, true) => is_list = true,
                (_, true) => kind_found = true,
                _ => {}
            }
        }

        if ind == 0 && !trimmed.starts_with("- ") && !trimmed.starts_with("-\t") {
            let content = strip_yaml_properties(trimmed);
            if content.starts_with(['{', '[', '?']) {
                return None;
            }
            if let Some((k, v)) = split_yaml_mapping(trimmed) {
                if yaml_key_may_be_kind(k) {
                    match classify_kind_value(v) {
                        KindValue::Secret => return Some(true),
                        KindValue::List => is_list = true,
                        KindValue::Other => kind_found = true,
                        KindValue::Empty => pending_kind = Some((0, true)),
                    }
                } else {
                    if matches!(unquote_yaml(k), "data" | "stringData" | "binaryData") {
                        has_data = true;
                    }
                    if v.contains(['{', '[']) {
                        match flow_line_check(v) {
                            FlowKindCheck::Ambiguous => return None,
                            FlowKindCheck::Secret => has_nested_secret = true,
                            FlowKindCheck::None => {}
                        }
                    }
                }
            }
        } else {
            let mut content = trimmed;
            while let Some(rest) = content
                .strip_prefix("- ")
                .or_else(|| content.strip_prefix("-\t"))
            {
                content = rest.trim_start();
            }
            let key_col = ind + (trimmed.len() - content.len());
            let stripped = strip_yaml_properties(content);
            if stripped == "?" || stripped.starts_with("? ") || stripped.starts_with("?\t") {
                return None;
            }
            if let Some((k, v)) = split_yaml_mapping(content)
                && yaml_key_may_be_kind(k)
            {
                match classify_kind_value(v) {
                    KindValue::Secret => has_nested_secret = true,
                    KindValue::Empty => pending_kind = Some((key_col, false)),
                    _ => {}
                }
            } else if content.contains(['{', '[']) {
                match flow_line_check(content) {
                    FlowKindCheck::Ambiguous => return None,
                    FlowKindCheck::Secret => has_nested_secret = true,
                    FlowKindCheck::None => {}
                }
            }
        }

        yaml.advance_outside(raw)?;
    }

    Some(if is_list {
        has_nested_secret
    } else if kind_found {
        false
    } else {
        // No readable kind: any nested Secret or Secret-shaped payload fails closed.
        has_nested_secret || has_data
    })
}

fn format_helm_manifest(lines: &[Cow<'_, str>], label: &str, max_bytes: usize) -> Option<String> {
    // Reject JSON outright (fail closed).
    if let Some(first_non_empty) = lines.iter().map(|l| l.trim()).find(|l| !l.is_empty())
        && (first_non_empty.starts_with('{') || first_non_empty.starts_with('['))
    {
        return None;
    }

    // Pass 1: split into col-0 `---`/`...`-delimited chunks so every doc's kind (`Secret`,
    // `SecretList`, or Secret-bearing `List`) is known before any warning/note/field is emitted.
    // A marker inside an open quoted/flow scalar, or content on the marker line itself
    // (`--- {...}`), cannot be screened line by line: fail closed.
    let mut chunks: Vec<(usize, usize)> = Vec::new();
    let mut chunk_start = 1usize;
    let mut split_yaml = YamlCursor::default();
    for (idx, cow) in lines.iter().enumerate() {
        let line_no = idx + 1;
        let line = cow.as_ref();
        let trimmed = line.trim();
        let marker = yaml_doc_marker_rest(line, trimmed, "---")
            .or_else(|| yaml_doc_marker_rest(line, trimmed, "..."));
        if let Some(rest) = marker {
            if split_yaml.state.in_multiline() || !(rest.is_empty() || rest.starts_with('#')) {
                return None;
            }
            split_yaml = YamlCursor::default();
            if line_no > 1 {
                chunks.push((chunk_start, line_no - 1));
                chunk_start = line_no;
            }
            continue;
        }
        if trimmed.is_empty() {
            continue;
        }
        if split_yaml.state.in_multiline() {
            split_yaml.state = advance_yaml_state(line, split_yaml.state).0;
            if split_yaml.state.ambiguous {
                return None;
            }
            continue;
        }
        if split_yaml.in_block(indent_of(line)) || trimmed.starts_with('#') {
            continue;
        }
        split_yaml.advance_outside(line)?;
    }
    if !lines.is_empty() && chunk_start <= lines.len() {
        chunks.push((chunk_start, lines.len()));
    }

    let mut warnings: Vec<(usize, &str)> = Vec::new();
    let mut notes: Vec<(usize, &str)> = Vec::new();
    let mut doc_ranges: Vec<(usize, usize, bool)> = Vec::new();

    for (c_start, c_end) in chunks {
        let chunk_secret = chunk_is_secret(lines, c_start, c_end)?;
        // A Secret chunk is one doc from its first line: nothing in it is lifted out as a
        // warning or note.
        let mut cur_start: Option<usize> = chunk_secret.then_some(c_start);
        let mut in_notes = false;
        let mut yaml = YamlCursor::default();

        for line_no in c_start..=c_end {
            let line = lines[line_no - 1].as_ref();
            let trimmed = line.trim();
            let ind = indent_of(line);

            if is_yaml_doc_sep(line, trimmed) {
                cur_start = Some(line_no);
                continue;
            }

            if trimmed.is_empty() {
                continue;
            }

            if !in_notes && yaml.state.in_multiline() {
                yaml.state = advance_yaml_state(line, yaml.state).0;
                continue;
            }

            if !in_notes && yaml.in_block(ind) {
                continue;
            }

            if in_notes {
                if ind == 0
                    && (trimmed.starts_with("# Source:")
                        || trimmed.starts_with("apiVersion:")
                        || trimmed.starts_with("kind:"))
                {
                    in_notes = false;
                    yaml = YamlCursor::default();
                    cur_start = Some(line_no);
                } else {
                    if ind == 0 && is_warning_or_error(line) {
                        warnings.push((line_no, trimmed));
                        continue;
                    }
                    notes.push((line_no, line.trim_end()));
                    continue;
                }
            }

            if !chunk_secret && ind == 0 && is_helm_notes_header(trimmed) {
                if let Some(start) = cur_start.take()
                    && line_no > start
                {
                    doc_ranges.push((start, line_no - 1, false));
                }
                in_notes = true;
                yaml = YamlCursor::default();
                notes.push((line_no, trimmed));
                continue;
            }

            if cur_start.is_none() {
                if ind == 0 && is_warning_or_error(line) {
                    warnings.push((line_no, trimmed));
                    continue;
                }
                if ind == 0 && (trimmed.starts_with("# Source:") || starts_yaml_doc_key(trimmed)) {
                    cur_start = Some(line_no);
                }
            }

            if cur_start.is_some() {
                if !chunk_secret
                    && ind == 0
                    && is_warning_or_error(line)
                    && !trimmed.starts_with("apiVersion:")
                {
                    warnings.push((line_no, trimmed));
                }
                if !trimmed.starts_with('#') {
                    yaml.advance_outside(line)?;
                }
            }
        }
        if let Some(start) = cur_start.take() {
            doc_ranges.push((start, c_end, chunk_secret));
        }
    }

    let mut docs: Vec<HelmManifestDoc<'_>> = Vec::with_capacity(doc_ranges.len());
    for (start, end, doc_is_secret) in doc_ranges {
        // Trim trailing blank and (outside Secret docs) warning/error lines so
        // `[stdout:A-B]` covers the YAML doc tightly without truncating Secret ranges.
        let mut tight_end = end;
        while tight_end > start {
            let l = lines[tight_end - 1].as_ref();
            let t = l.trim();
            if t.is_empty() || (!doc_is_secret && indent_of(l) == 0 && is_warning_or_error(l)) {
                tight_end -= 1;
            } else {
                break;
            }
        }
        if let Some(doc) = parse_helm_doc(lines, start, tight_end, doc_is_secret) {
            docs.push(doc);
        }
    }

    if docs.is_empty() {
        return None;
    }

    // Check whether all namespaced resources share one namespace.
    let namespaces: BTreeSet<&str> = docs.iter().filter_map(|d| d.namespace).collect();
    let shared_ns = (namespaces.len() == 1)
        .then(|| namespaces.iter().next().copied())
        .flatten();

    // Group indices by Kind in operational priority order.
    let mut by_kind: BTreeMap<(usize, &str), Vec<usize>> = BTreeMap::new();
    for (idx, doc) in docs.iter().enumerate() {
        let key = (kind_priority(doc.kind), doc.kind);
        by_kind.entry(key).or_default().push(idx);
    }

    let mut header = String::with_capacity(128 + by_kind.len() * 20 + warnings.len() * 64);
    let _ = write!(header, "{label}: {} manifest(s)", docs.len());
    if let Some(ns) = shared_ns {
        let _ = write!(header, " (ns={ns})");
    }
    header.push_str(" [");
    for (i, ((_, kind), idxs)) in by_kind.iter().enumerate() {
        if i > 0 {
            header.push_str(", ");
        }
        let _ = write!(header, "{kind} ×{}", idxs.len());
    }
    let _ = writeln!(header, "] {}", range_tag(1, lines.len()));
    for (n, warn) in &warnings {
        let _ = writeln!(header, "{warn} {}", range_tag(*n, *n));
    }

    let mut notes_block = String::new();
    if !notes.is_empty() {
        notes_block.reserve(notes.iter().map(|(_, l)| l.len() + 2).sum::<usize>() + 32);
        let first_note = notes[0].0;
        let last_note = notes[notes.len() - 1].0;
        if notes.len() == 1 {
            let _ = writeln!(
                notes_block,
                "{} {}",
                notes[0].1,
                range_tag(first_note, last_note)
            );
        } else {
            let _ = writeln!(
                notes_block,
                "{} {}",
                notes[0].1,
                range_tag(first_note, last_note)
            );
            for &(_, note_line) in &notes[1..] {
                notes_block.push_str(note_line);
                notes_block.push('\n');
            }
        }
    }

    // Detect if multiple subcharts exist via `# Source: chart/...`.
    let chart_prefixes: BTreeSet<&str> = docs
        .iter()
        .filter_map(|d| d.source)
        .filter_map(|s| s.split('/').next())
        .collect();
    let show_chart_prefix = chart_prefixes.len() > 1;

    let write_doc_line = |dst: &mut String, doc: &HelmManifestDoc<'_>| {
        dst.push_str("  ");
        match (doc.namespace, shared_ns) {
            (Some(ns), None) => {
                let _ = write!(dst, "{}/{ns}/{}", doc.kind, doc.name);
            }
            _ => {
                let _ = write!(dst, "{}/{}", doc.kind, doc.name);
            }
        }
        if !doc.summary.is_empty() {
            let _ = write!(dst, " ({})", doc.summary);
        }
        if show_chart_prefix
            && let Some(src) = doc.source
            && let Some(chart) = src.split('/').next()
        {
            let _ = write!(dst, " [{chart}]");
        }
        let _ = writeln!(dst, " {}", range_tag(doc.first_line, doc.last_line));
    };

    let mut full =
        String::with_capacity(header.len() + notes_block.len() + docs.len().saturating_mul(72));
    full.push_str(&header);
    for idxs in by_kind.values() {
        for &idx in idxs {
            write_doc_line(&mut full, &docs[idx]);
        }
    }
    full.push_str(&notes_block);
    if full.len() <= max_bytes {
        return Some(full);
    }

    // Budgeted rendering: preserve warnings + NOTES verbatim, prioritize workloads/networking,
    // and fold overflow per kind.
    let mut out = String::with_capacity(max_bytes.min(full.len()));
    out.push_str(&header);
    let notes_reserve = if out.len() + notes_block.len() <= max_bytes {
        notes_block.len()
    } else {
        0
    };
    let mut line_buf = String::with_capacity(128);
    let mut remaining_kinds = by_kind.len();
    for ((_, kind), idxs) in &by_kind {
        remaining_kinds -= 1;
        let reserve = notes_reserve + remaining_kinds * 44 + 64;
        let mut shown = 0usize;
        for &idx in idxs {
            line_buf.clear();
            write_doc_line(&mut line_buf, &docs[idx]);
            if out.len() + line_buf.len() + reserve <= max_bytes {
                out.push_str(&line_buf);
                shown += 1;
            } else {
                break;
            }
        }
        if shown < idxs.len() {
            let omitted = &idxs[shown..];
            let first = omitted
                .iter()
                .map(|&i| docs[i].first_line)
                .min()
                .unwrap_or(1);
            let last = omitted
                .iter()
                .map(|&i| docs[i].last_line)
                .max()
                .unwrap_or(first);
            line_buf.clear();
            let _ = writeln!(
                line_buf,
                "  ... +{} more {kind} manifest(s) {}",
                omitted.len(),
                range_tag(first, last)
            );
            if out.len() + line_buf.len() + notes_reserve <= max_bytes {
                out.push_str(&line_buf);
            }
        }
    }
    if !notes_block.is_empty() && out.len() + notes_block.len() <= max_bytes {
        out.push_str(&notes_block);
    }
    (out.len() <= max_bytes).then_some(out)
}

fn kind_priority(kind: &str) -> usize {
    match kind {
        "Deployment" => 0,
        "StatefulSet" => 1,
        "DaemonSet" => 2,
        "ReplicaSet" => 3,
        "CronJob" => 4,
        "Job" => 5,
        "Pod" => 6,
        "Service" => 7,
        "Ingress" => 8,
        "HorizontalPodAutoscaler" => 9,
        "ConfigMap" => 10,
        "Secret" => 11,
        "PersistentVolumeClaim" => 12,
        "ServiceAccount" => 13,
        "Role" | "ClusterRole" => 14,
        "RoleBinding" | "ClusterRoleBinding" => 15,
        "NetworkPolicy" => 16,
        "PodDisruptionBudget" => 17,
        "CustomResourceDefinition" => 18,
        _ => 20,
    }
}

fn parse_helm_doc<'a>(
    lines: &'a [Cow<'a, str>],
    start: usize,
    end: usize,
    doc_is_secret: bool,
) -> Option<HelmManifestDoc<'a>> {
    let mut source: Option<&'a str> = None;
    let mut api_version: &'a str = "";
    let mut kind: &'a str = "";
    let mut name: &'a str = "";
    let mut namespace: Option<&'a str> = None;
    let mut secret_type: Option<&'a str> = None;

    // Kind-specific metadata collected during a single borrowed pass (zero per-line clones).
    let mut replicas: Option<&'a str> = None;
    let mut schedule: Option<&'a str> = None;
    let mut job_completions: Option<&'a str> = None;
    let mut job_parallelism: Option<&'a str> = None;
    let mut host_network = false;
    let mut vct_count: usize = 0;
    let mut in_vct = false;
    let mut vct_indent = 0usize;
    let mut vct_item_indent: Option<usize> = None;
    let mut images: Vec<&'a str> = Vec::new();
    let mut svc_type: Option<&'a str> = None;
    let mut svc_ports: Vec<&'a str> = Vec::new();
    let mut ingress_hosts: Vec<&'a str> = Vec::new();
    let mut data_keys: usize = 0;
    let mut data_entry_indent: Option<usize> = None;
    let mut hpa_min: Option<&'a str> = None;
    let mut hpa_max: Option<&'a str> = None;
    let mut hpa_target: Option<&'a str> = None;
    let mut pvc_storage: Option<&'a str> = None;
    let mut pvc_class: Option<&'a str> = None;
    let mut rules_count: usize = 0;
    let mut rules_item_indent: Option<usize> = None;
    let mut has_aggregation_rule = false;
    let mut role_ref_name: Option<&'a str> = None;
    let mut crd_group: Option<&'a str> = None;
    let mut crd_kind: Option<&'a str> = None;
    let mut sa_automount: Option<&'a str> = None;
    let mut sa_pull_secrets: Vec<&'a str> = Vec::new();
    let mut sa_secrets_count: usize = 0;
    let mut sa_list_item_indent: Option<usize> = None;

    let mut top_section = "";
    let mut seen_data_section = false;
    let mut in_scale_target_ref = false;
    let mut scale_ref_indent = 0usize;
    let mut in_crd_names = false;
    let mut crd_names_indent = 0usize;
    let mut yaml = YamlCursor::default();

    for line_no in start..=end {
        let raw = lines[line_no - 1].as_ref();
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let ind = indent_of(raw);
        if is_yaml_doc_sep(raw, trimmed) {
            yaml = YamlCursor::default();
            continue;
        }
        if yaml.state.in_multiline() {
            let (next_state, flow_keys) = advance_yaml_state(raw, yaml.state);
            if matches!(top_section, "data" | "binaryData" | "stringData") {
                data_keys += flow_keys;
            }
            yaml.state = next_state;
            continue;
        }
        if yaml.in_block(ind) {
            continue;
        }
        if let Some(src) = trimmed.strip_prefix("# Source:") {
            if source.is_none() {
                source = Some(src.trim());
            }
            continue;
        }
        if trimmed.starts_with('#') {
            continue;
        }

        let flow_keys = yaml.advance_outside(raw)?;

        // Handle indent-0 YAML sequence items under top-level lists (`rules:`, `imagePullSecrets:`, `secrets:`).
        if ind == 0 && (trimmed == "-" || trimmed.starts_with("- ")) {
            if doc_is_secret {
                continue;
            }
            match top_section {
                "rules" => {
                    let item_ind = *rules_item_indent.get_or_insert(0);
                    if item_ind == 0 {
                        rules_count += 1;
                    }
                    continue;
                }
                "imagePullSecrets" => {
                    if let Some(rest) = trimmed.strip_prefix("- ")
                        && let Some(val) = rest.trim_start().strip_prefix("name:")
                    {
                        let v = unquote_yaml(val);
                        if !v.is_empty() {
                            sa_pull_secrets.push(v);
                        }
                    }
                    continue;
                }
                "secrets" => {
                    let item_ind = *sa_list_item_indent.get_or_insert(0);
                    if item_ind == 0 {
                        sa_secrets_count += 1;
                    }
                    continue;
                }
                _ => {}
            }
        }

        if ind == 0 {
            if !doc_is_secret && is_warning_or_error(raw) && !trimmed.starts_with("apiVersion:") {
                continue;
            }
            if let Some((k, v)) = split_yaml_mapping(trimmed) {
                let key = unquote_yaml(k);
                let val = unquote_yaml(v);
                if doc_is_secret
                    && !matches!(
                        key,
                        "apiVersion"
                            | "kind"
                            | "metadata"
                            | "type"
                            | "immutable"
                            | "data"
                            | "binaryData"
                            | "stringData"
                    )
                {
                    top_section = "";
                    data_entry_indent = None;
                    continue;
                }
                data_entry_indent = None;
                rules_item_indent = None;
                sa_list_item_indent = None;
                in_scale_target_ref = false;
                in_crd_names = false;
                in_vct = false;
                vct_item_indent = None;
                top_section = key;
                match key {
                    "apiVersion" if api_version.is_empty() && !val.is_empty() => {
                        api_version = val;
                    }
                    "kind" if kind.is_empty() && !val.is_empty() => kind = val,
                    "type"
                        if secret_type.is_none()
                            && !seen_data_section
                            && !yaml.state.in_multiline()
                            && !val.is_empty()
                            && !strip_yaml_properties(v).starts_with(['{', '[', '|', '>']) =>
                    {
                        secret_type = Some(val);
                    }
                    "automountServiceAccountToken" if !doc_is_secret && !val.is_empty() => {
                        sa_automount = Some(val);
                    }
                    "aggregationRule" if !doc_is_secret => has_aggregation_rule = true,
                    "data" | "binaryData" | "stringData" => {
                        seen_data_section = true;
                        if strip_yaml_properties(v).starts_with('{') {
                            data_keys += flow_keys;
                        }
                    }
                    _ => {}
                }
            }
            continue;
        }

        match top_section {
            "metadata" => {
                if ind == 2 {
                    if let Some(v) = trimmed.strip_prefix("name:") {
                        let v = unquote_yaml(v);
                        if name.is_empty() && !v.is_empty() {
                            name = v;
                        }
                    } else if let Some(v) = trimmed.strip_prefix("namespace:") {
                        let v = unquote_yaml(v);
                        if namespace.is_none() && !v.is_empty() {
                            namespace = Some(v);
                        }
                    }
                }
            }
            "data" | "binaryData" | "stringData" => {
                // Count ONLY direct keys of data/binaryData/stringData, ignoring block/quoted
                // scalar bodies and NEVER retaining any values (especially for Secret manifests).
                let entry_ind = *data_entry_indent.get_or_insert(ind);
                if ind == entry_ind && trimmed.contains(':') {
                    data_keys += 1;
                }
            }
            _ if doc_is_secret => {}
            "rules" => {
                let item_ind = *rules_item_indent.get_or_insert(ind);
                if ind == item_ind && (trimmed == "-" || trimmed.starts_with("- ")) {
                    rules_count += 1;
                }
            }
            "imagePullSecrets" => {
                let content = trimmed.strip_prefix("- ").unwrap_or(trimmed).trim_start();
                if let Some(val) = content.strip_prefix("name:") {
                    let v = unquote_yaml(val);
                    if !v.is_empty() {
                        sa_pull_secrets.push(v);
                    }
                }
            }
            "secrets" => {
                let item_ind = *sa_list_item_indent.get_or_insert(ind);
                if ind == item_ind && (trimmed == "-" || trimmed.starts_with("- ")) {
                    sa_secrets_count += 1;
                }
            }
            "roleRef" => {
                if ind == 2
                    && let Some(v) = trimmed.strip_prefix("name:")
                {
                    let v = unquote_yaml(v);
                    if !v.is_empty() {
                        role_ref_name = Some(v);
                    }
                }
            }
            "spec" => {
                if in_scale_target_ref && ind <= scale_ref_indent {
                    in_scale_target_ref = false;
                }
                if in_crd_names && ind <= crd_names_indent {
                    in_crd_names = false;
                }
                if in_vct {
                    if ind < vct_indent || (ind == vct_indent && !trimmed.starts_with('-')) {
                        in_vct = false;
                        vct_item_indent = None;
                    } else if trimmed == "-" || trimmed.starts_with("- ") {
                        let item_ind = *vct_item_indent.get_or_insert(ind);
                        if ind == item_ind {
                            vct_count += 1;
                        }
                    }
                }
                let content = trimmed.strip_prefix("- ").unwrap_or(trimmed).trim_start();
                if let Some((k, v)) = content.split_once(':') {
                    let key = unquote_yaml(k);
                    let val = unquote_yaml(v);
                    match (kind, key, ind) {
                        (_, "replicas", 2) if !val.is_empty() => replicas = Some(val),
                        ("StatefulSet", "volumeClaimTemplates", 2) => {
                            in_vct = true;
                            vct_indent = ind;
                            vct_item_indent = None;
                        }
                        ("DaemonSet", "hostNetwork", _) if val.eq_ignore_ascii_case("true") => {
                            host_network = true;
                        }
                        ("Job", "completions", 2) if !val.is_empty() => {
                            job_completions = Some(val);
                        }
                        ("Job", "parallelism", 2) if !val.is_empty() => {
                            job_parallelism = Some(val);
                        }
                        ("CronJob", "schedule", 2) if !val.is_empty() => schedule = Some(val),
                        (
                            "Deployment" | "StatefulSet" | "DaemonSet" | "ReplicaSet" | "Job"
                            | "CronJob" | "Pod",
                            "image",
                            _,
                        ) if !val.is_empty() => {
                            if !images.contains(&val) {
                                images.push(val);
                            }
                        }
                        ("Service", "type", 2) if !val.is_empty() => svc_type = Some(val),
                        ("Service", "port", _) if !val.is_empty() => {
                            if !svc_ports.contains(&val) {
                                svc_ports.push(val);
                            }
                        }
                        ("Ingress", "host", _) if !val.is_empty() => {
                            if !ingress_hosts.contains(&val) {
                                ingress_hosts.push(val);
                            }
                        }
                        ("HorizontalPodAutoscaler", "minReplicas", 2) if !val.is_empty() => {
                            hpa_min = Some(val);
                        }
                        ("HorizontalPodAutoscaler", "maxReplicas", 2) if !val.is_empty() => {
                            hpa_max = Some(val);
                        }
                        ("HorizontalPodAutoscaler", "scaleTargetRef", 2) => {
                            in_scale_target_ref = true;
                            scale_ref_indent = ind;
                        }
                        ("HorizontalPodAutoscaler", "name", _)
                            if in_scale_target_ref && !val.is_empty() =>
                        {
                            hpa_target = Some(val);
                        }
                        ("PersistentVolumeClaim", "storageClassName", 2) if !val.is_empty() => {
                            pvc_class = Some(val);
                        }
                        ("PersistentVolumeClaim", "storage", _) if !val.is_empty() => {
                            pvc_storage = Some(val);
                        }
                        ("CustomResourceDefinition", "group", 2) if !val.is_empty() => {
                            crd_group = Some(val);
                        }
                        ("CustomResourceDefinition", "names", 2) => {
                            in_crd_names = true;
                            crd_names_indent = ind;
                        }
                        ("CustomResourceDefinition", "kind", _)
                            if in_crd_names && !val.is_empty() =>
                        {
                            crd_kind = Some(val);
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    if kind.is_empty() || (api_version.is_empty() && name.is_empty()) {
        return None;
    }
    if name.is_empty() {
        name = "(unnamed)";
    }

    let summary = match kind {
        "Deployment" | "StatefulSet" | "DaemonSet" | "ReplicaSet" | "Job" | "CronJob" | "Pod" => {
            let mut out = String::new();
            let push_sep = |buf: &mut String| {
                if !buf.is_empty() {
                    buf.push_str(", ");
                }
            };
            if let Some(r) = replicas {
                let _ = write!(out, "{r} replicas");
            }
            if let Some(c) = job_completions {
                push_sep(&mut out);
                let _ = write!(out, "completions={c}");
            }
            if let Some(p) = job_parallelism
                && p != "1"
            {
                push_sep(&mut out);
                let _ = write!(out, "parallelism={p}");
            }
            if let Some(s) = schedule {
                push_sep(&mut out);
                let _ = write!(out, "schedule={s}");
            }
            if images.len() == 1 {
                push_sep(&mut out);
                let _ = write!(out, "image={}", images[0]);
            } else if images.len() > 1 {
                push_sep(&mut out);
                let extra = images.len().saturating_sub(2);
                let _ = write!(out, "images={}, {}", images[0], images[1]);
                if extra > 0 {
                    let _ = write!(out, ", +{extra}");
                }
            }
            if vct_count > 0 {
                push_sep(&mut out);
                let unit = if vct_count == 1 {
                    "pvc-template"
                } else {
                    "pvc-templates"
                };
                let _ = write!(out, "{vct_count} {unit}");
            }
            if host_network {
                push_sep(&mut out);
                out.push_str("hostNetwork");
            }
            out
        }
        "Service" => {
            let mut out = String::from(svc_type.unwrap_or("ClusterIP"));
            if !svc_ports.is_empty() {
                out.push(' ');
                for (i, port) in svc_ports.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push(':');
                    out.push_str(port);
                }
            }
            out
        }
        "Ingress" => {
            if ingress_hosts.is_empty() {
                String::new()
            } else {
                let mut out = String::from("hosts=");
                for (i, h) in ingress_hosts.iter().take(3).enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    out.push_str(h);
                }
                let extra = ingress_hosts.len().saturating_sub(3);
                if extra > 0 {
                    let _ = write!(out, ", +{extra}");
                }
                out
            }
        }
        "ConfigMap" => format!("{data_keys} keys"),
        "Secret" => {
            // Security: never emit Secret values, only type + key count.
            match secret_type {
                Some(ty) if ty != "Opaque" => format!("{ty}, {data_keys} keys"),
                _ => format!("{data_keys} keys"),
            }
        }
        "HorizontalPodAutoscaler" => {
            let mut out = String::new();
            if let Some(target) = hpa_target {
                let _ = write!(out, "-> {target}");
            }
            match (hpa_min, hpa_max) {
                (Some(mn), Some(mx)) => {
                    if !out.is_empty() {
                        out.push_str(", ");
                    }
                    let _ = write!(out, "{mn}..{mx} replicas");
                }
                (None, Some(mx)) => {
                    if !out.is_empty() {
                        out.push_str(", ");
                    }
                    let _ = write!(out, "max {mx} replicas");
                }
                _ => {}
            }
            out
        }
        "PersistentVolumeClaim" => {
            let mut out = String::new();
            if let Some(st) = pvc_storage {
                out.push_str(st);
            }
            if let Some(sc) = pvc_class {
                if !out.is_empty() {
                    out.push_str(", ");
                }
                let _ = write!(out, "class={sc}");
            }
            out
        }
        "ServiceAccount" => {
            let mut out = String::new();
            let push_sep = |buf: &mut String| {
                if !buf.is_empty() {
                    buf.push_str(", ");
                }
            };
            if let Some(am) = sa_automount {
                let _ = write!(out, "automount={am}");
            }
            if sa_pull_secrets.len() == 1 {
                push_sep(&mut out);
                let _ = write!(out, "pullSecret={}", sa_pull_secrets[0]);
            } else if sa_pull_secrets.len() > 1 {
                push_sep(&mut out);
                let _ = write!(out, "{} pullSecrets", sa_pull_secrets.len());
            }
            if sa_secrets_count > 0 {
                push_sep(&mut out);
                let unit = if sa_secrets_count == 1 {
                    "secret"
                } else {
                    "secrets"
                };
                let _ = write!(out, "{sa_secrets_count} {unit}");
            }
            out
        }
        "Role" | "ClusterRole" if rules_count > 0 => format!("{rules_count} rules"),
        "Role" | "ClusterRole" if has_aggregation_rule => "aggregated".to_owned(),
        "RoleBinding" | "ClusterRoleBinding" => {
            role_ref_name.map(|r| format!("-> {r}")).unwrap_or_default()
        }
        "CustomResourceDefinition" => match (crd_group, crd_kind) {
            (Some(g), Some(k)) => format!("{g}/{k}"),
            (Some(g), None) => g.to_owned(),
            (None, Some(k)) => k.to_owned(),
            (None, None) => String::new(),
        },
        _ => {
            if !api_version.is_empty() && api_version != "v1" {
                api_version.to_owned()
            } else {
                String::new()
            }
        }
    };

    Some(HelmManifestDoc {
        first_line: start,
        last_line: end,
        source,
        kind,
        name,
        namespace,
        summary,
    })
}

// ============================================================================
// 3. `aws s3 ls`
// ============================================================================

struct S3Object<'a> {
    line_no: usize,
    bytes: u64,
    path: &'a str,
}

#[derive(Default)]
struct S3DirStats<'a> {
    count: usize,
    total_bytes: u64,
    extensions: BTreeMap<Cow<'a, str>, usize>,
    first_line: usize,
    last_line: usize,
    first_name: &'a str,
}

fn format_aws_s3_ls(lines: &[Cow<'_, str>], max_bytes: usize) -> Option<String> {
    let mut pre_dirs: Vec<(usize, &str)> = Vec::new();
    let mut objects: Vec<S3Object<'_>> = Vec::with_capacity(lines.len().min(4096));
    let mut buckets: Vec<(usize, &str)> = Vec::new();
    let mut warnings: Vec<(usize, &str)> = Vec::new();
    let mut non_empty = 0usize;
    let mut recognized = 0usize;
    let mut approx_size = false;

    for (idx, line) in lines.iter().enumerate() {
        let line_no = idx + 1;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        non_empty += 1;

        if trimmed.starts_with("Total Objects:") || trimmed.starts_with("Total Size:") {
            recognized += 1;
            continue;
        }
        if trimmed.starts_with("PRE ")
            && let Some(cap) = S3_PRE.captures(line)
        {
            recognized += 1;
            pre_dirs.push((line_no, cap.get(1)?.as_str()));
            continue;
        }
        if trimmed.as_bytes().first().is_some_and(u8::is_ascii_digit) {
            if let Some(cap) = S3_OBJ_HUMAN.captures(trimmed) {
                recognized += 1;
                approx_size = true;
                let num: f64 = cap.get(2)?.as_str().parse().ok()?;
                let unit = cap.get(3)?.as_str();
                let path = cap.get(4)?.as_str();
                objects.push(S3Object {
                    line_no,
                    bytes: parse_human_s3_bytes(num, unit),
                    path,
                });
                continue;
            }
            if let Some(cap) = S3_OBJ_BYTES.captures(trimmed) {
                recognized += 1;
                let bytes: u64 = cap.get(2)?.as_str().parse().ok()?;
                let path = cap.get(3)?.as_str();
                objects.push(S3Object {
                    line_no,
                    bytes,
                    path,
                });
                continue;
            }
            if let Some(cap) = S3_BUCKET.captures(trimmed) {
                recognized += 1;
                buckets.push((line_no, cap.get(2)?.as_str()));
                continue;
            }
        }
        if is_warning_or_error(line) {
            warnings.push((line_no, trimmed));
        }
    }

    // Fail closed if output does not strongly match S3 listing format.
    if non_empty < 4 || recognized * 5 < non_empty * 4 {
        return None;
    }

    // Bucket-only top-level listing (`aws s3 ls` with no path).
    if objects.is_empty() && pre_dirs.is_empty() && !buckets.is_empty() {
        return format_s3_buckets(&buckets, &warnings, lines.len(), max_bytes);
    }
    if objects.is_empty() && pre_dirs.is_empty() {
        return None;
    }

    let total_objects = objects.len();
    let total_bytes: u64 = objects.iter().map(|o| o.bytes).sum();
    let tilde = if approx_size { "~" } else { "" };

    // Try full leaf directory prefixes first, then roll up prefix depth if needed.
    for depth in [None, Some(3usize), Some(2), Some(1)] {
        let grouped = group_s3_objects(&objects, depth);
        let rendered = render_s3_listing(
            &pre_dirs,
            &grouped,
            &warnings,
            total_objects,
            total_bytes,
            tilde,
            lines.len(),
            max_bytes,
            depth.is_some(),
        );
        if let Some(out) = rendered {
            return Some(out);
        }
    }
    // Final bounded fallback at depth 1 allowing prefix tail folding.
    let grouped = group_s3_objects(&objects, Some(1));
    render_s3_listing(
        &pre_dirs,
        &grouped,
        &warnings,
        total_objects,
        total_bytes,
        tilde,
        lines.len(),
        max_bytes,
        true,
    )
}

fn parse_human_s3_bytes(val: f64, unit: &str) -> u64 {
    let mult = match unit {
        "Bytes" => 1.0,
        "KiB" => 1024.0,
        "MiB" => 1024.0 * 1024.0,
        "GiB" => 1024.0 * 1024.0 * 1024.0,
        "TiB" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        "PiB" => 1024.0 * 1024.0 * 1024.0 * 1024.0 * 1024.0,
        _ => 1.0,
    };
    (val * mult).round() as u64
}

fn s3_prefix(path: &str, max_depth: Option<usize>) -> &str {
    let Some(last_slash) = path.rfind('/') else {
        return "./";
    };
    if last_slash == 0 {
        return "./";
    }
    match max_depth {
        None => &path[..=last_slash],
        Some(depth) => {
            if depth == 0 {
                return "./";
            }
            let mut seen = 0usize;
            for (idx, b) in path[..=last_slash].bytes().enumerate() {
                if b == b'/' {
                    seen += 1;
                    if seen == depth {
                        return if idx == 0 { "./" } else { &path[..=idx] };
                    }
                }
            }
            &path[..=last_slash]
        }
    }
}

fn s3_extension(path: &str) -> Cow<'_, str> {
    let file = path.rsplit('/').next().unwrap_or(path);
    if file.is_empty() {
        return Cow::Borrowed("(dir)");
    }
    for compound in [
        ".tar.gz",
        ".tar.zst",
        ".log.gz",
        ".json.gz",
        ".csv.gz",
        ".ndjson.gz",
    ] {
        if ends_with_ascii_icase(file, compound) {
            return Cow::Borrowed(compound);
        }
    }
    if let Some(dot) = file.rfind('.')
        && dot > 0
        && dot + 1 < file.len()
    {
        let ext = &file[dot..];
        if ext.len() <= 12 && ext[1..].bytes().all(|b| b.is_ascii_alphanumeric()) {
            if ext.bytes().any(|b| b.is_ascii_uppercase()) {
                return Cow::Owned(ext.to_ascii_lowercase());
            }
            return Cow::Borrowed(ext);
        }
    }
    Cow::Borrowed("(no ext)")
}

fn group_s3_objects<'a>(
    objects: &[S3Object<'a>],
    max_depth: Option<usize>,
) -> BTreeMap<&'a str, S3DirStats<'a>> {
    let mut map: BTreeMap<&'a str, S3DirStats<'a>> = BTreeMap::new();
    for obj in objects {
        let dir = s3_prefix(obj.path, max_depth);
        let ext = s3_extension(obj.path);
        let entry = map.entry(dir).or_insert_with(|| S3DirStats {
            first_line: obj.line_no,
            last_line: obj.line_no,
            first_name: obj.path.rsplit('/').next().unwrap_or(obj.path),
            ..Default::default()
        });
        entry.count += 1;
        entry.total_bytes = entry.total_bytes.saturating_add(obj.bytes);
        entry.first_line = entry.first_line.min(obj.line_no);
        entry.last_line = entry.last_line.max(obj.line_no);
        *entry.extensions.entry(ext).or_insert(0) += 1;
    }
    map
}

#[allow(clippy::too_many_arguments)]
fn render_s3_listing(
    pre_dirs: &[(usize, &str)],
    grouped: &BTreeMap<&str, S3DirStats<'_>>,
    warnings: &[(usize, &str)],
    total_objects: usize,
    total_bytes: u64,
    tilde: &str,
    total_lines: usize,
    max_bytes: usize,
    allow_tail_fold: bool,
) -> Option<String> {
    let mut out = String::with_capacity(
        max_bytes.min(128 + pre_dirs.len() * 32 + grouped.len().saturating_mul(84)),
    );
    let _ = write!(
        out,
        "aws s3 ls: {total_objects} object(s) ({tilde}{}) across {} prefix(es)",
        human_bytes_bin(total_bytes),
        grouped.len()
    );
    if !pre_dirs.is_empty() {
        let _ = write!(out, ", {} PRE dir(s)", pre_dirs.len());
    }
    let _ = writeln!(out, " {}", range_tag(1, total_lines));

    for (n, warn) in warnings {
        let _ = writeln!(out, "{warn} {}", range_tag(*n, *n));
    }

    // Preserve top-level `PRE dir/` entries verbatim.
    let pre_reserve = if grouped.is_empty() { 48 } else { 220 };
    let mut pre_shown = 0usize;
    let mut line_buf = String::with_capacity(128);
    for &(n, dir) in pre_dirs {
        line_buf.clear();
        let _ = writeln!(line_buf, "PRE {dir} {}", range_tag(n, n));
        if out.len() + line_buf.len() + pre_reserve > max_bytes && allow_tail_fold {
            break;
        }
        out.push_str(&line_buf);
        pre_shown += 1;
    }
    if pre_shown < pre_dirs.len() {
        let first = pre_dirs[pre_shown].0;
        let last = pre_dirs[pre_dirs.len() - 1].0;
        let _ = writeln!(
            out,
            "... +{} more PRE dirs {}",
            pre_dirs.len() - pre_shown,
            range_tag(first, last)
        );
    }

    if !grouped.is_empty() {
        let mut entries: Vec<(&&str, &S3DirStats<'_>)> = grouped.iter().collect();
        if allow_tail_fold {
            // Order largest prefixes first when folding under tight budget.
            entries.sort_by(|a, b| {
                b.1.count
                    .cmp(&a.1.count)
                    .then_with(|| b.1.total_bytes.cmp(&a.1.total_bytes))
                    .then_with(|| a.0.cmp(b.0))
            });
        }
        let mut shown = 0usize;
        for (dir, stats) in &entries {
            line_buf.clear();
            write_s3_dir_line(&mut line_buf, dir, stats, tilde);
            if out.len() + line_buf.len() + 72 > max_bytes {
                if !allow_tail_fold {
                    return None;
                }
                break;
            }
            out.push_str(&line_buf);
            shown += 1;
        }
        if shown < entries.len() {
            let rem = &entries[shown..];
            let rem_files: usize = rem.iter().map(|(_, s)| s.count).sum();
            let rem_bytes: u64 = rem.iter().map(|(_, s)| s.total_bytes).sum();
            let first = rem.iter().map(|(_, s)| s.first_line).min().unwrap_or(1);
            let last = rem.iter().map(|(_, s)| s.last_line).max().unwrap_or(first);
            line_buf.clear();
            let _ = writeln!(
                line_buf,
                "  ... +{} more prefix(es) ({rem_files} files, {tilde}{}) {}",
                rem.len(),
                human_bytes_bin(rem_bytes),
                range_tag(first, last)
            );
            if out.len() + line_buf.len() <= max_bytes {
                out.push_str(&line_buf);
            }
        }
    }

    (out.len() <= max_bytes).then_some(out)
}

fn write_s3_dir_line(dst: &mut String, dir: &str, stats: &S3DirStats<'_>, tilde: &str) {
    let noun = if stats.count == 1 { "file" } else { "files" };
    let _ = write!(
        dst,
        "  {dir}  {} {noun}  {tilde}{}  (",
        stats.count,
        human_bytes_bin(stats.total_bytes),
    );
    if stats.count == 1 && !stats.first_name.is_empty() {
        dst.push_str(stats.first_name);
    } else {
        let mut exts: Vec<(&str, usize)> = stats
            .extensions
            .iter()
            .map(|(k, &v)| (k.as_ref(), v))
            .collect();
        exts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        for (i, (ext, count)) in exts.iter().take(3).enumerate() {
            if i > 0 {
                dst.push_str(", ");
            }
            let _ = write!(dst, "{ext} ×{count}");
        }
        let ext_extra = exts.len().saturating_sub(3);
        if ext_extra > 0 {
            let _ = write!(dst, ", +{ext_extra} types");
        }
    }
    let _ = writeln!(dst, ") {}", range_tag(stats.first_line, stats.last_line));
}

fn format_s3_buckets(
    buckets: &[(usize, &str)],
    warnings: &[(usize, &str)],
    total_lines: usize,
    max_bytes: usize,
) -> Option<String> {
    if buckets.len() < 8 {
        return None;
    }
    let mut groups: BTreeMap<String, (usize, usize, usize, Vec<&str>)> = BTreeMap::new();
    for &(line_no, name) in buckets {
        let prefix = name
            .split_once('-')
            .or_else(|| name.split_once('.'))
            .map_or_else(|| name.to_owned(), |(p, _)| format!("{p}-*"));
        let entry = groups
            .entry(prefix)
            .or_insert_with(|| (0, line_no, line_no, Vec::new()));
        entry.0 += 1;
        entry.1 = entry.1.min(line_no);
        entry.2 = entry.2.max(line_no);
        if entry.3.len() < 2 {
            entry.3.push(name);
        }
    }
    let mut out = format!(
        "aws s3 ls: {} buckets ({} groups) {}\n",
        buckets.len(),
        groups.len(),
        range_tag(1, total_lines)
    );
    for (n, warn) in warnings {
        let _ = writeln!(out, "{warn} {}", range_tag(*n, *n));
    }
    let mut shown = 0usize;
    let items: Vec<_> = groups.into_iter().collect();
    for (prefix, (count, first, last, samples)) in &items {
        let line = if *count == 1 {
            format!("  {} {}\n", samples[0], range_tag(*first, *last))
        } else {
            format!(
                "  {prefix} ×{count} (e.g. {}) {}\n",
                samples.join(", "),
                range_tag(*first, *last)
            )
        };
        if out.len() + line.len() + 64 > max_bytes {
            break;
        }
        out.push_str(&line);
        shown += 1;
    }
    if shown < items.len() {
        let rem = &items[shown..];
        let rem_buckets: usize = rem.iter().map(|(_, (c, _, _, _))| *c).sum();
        let first = rem.iter().map(|(_, (_, f, _, _))| *f).min().unwrap_or(1);
        let last = rem
            .iter()
            .map(|(_, (_, _, l, _))| *l)
            .max()
            .unwrap_or(first);
        let _ = writeln!(
            out,
            "  ... +{} more groups ({rem_buckets} buckets) {}",
            rem.len(),
            range_tag(first, last)
        );
    }
    (out.len() <= max_bytes).then_some(out)
}

// ============================================================================
// 4. `gcloud ... list` / `az ... list` / `aws cloudformation describe-stack-events`
// ============================================================================

struct CloudRow<'a> {
    line_no: usize,
    cells: Vec<Cow<'a, str>>,
}

struct ParsedCloudTable<'a> {
    headers: Vec<Cow<'a, str>>,
    rows: Vec<CloudRow<'a>>,
    warnings: Vec<(usize, &'a str)>,
}

fn format_cloud_table(
    lines: &[Cow<'_, str>],
    label: &str,
    table_kind: CloudTableKind,
    max_bytes: usize,
) -> Option<String> {
    // Reject JSON/YAML outright (fail closed so jsonview or default preview handles them).
    if let Some(first) = lines.iter().map(|l| l.trim()).find(|l| !l.is_empty())
        && (first.starts_with('{') || first.starts_with('[') || first == "---")
    {
        return None;
    }

    let parsed = match table_kind {
        CloudTableKind::AwsStackEvents => parse_aws_bordered_table(lines)
            .or_else(|| parse_aws_stack_events_text(lines))
            .or_else(|| parse_columnar_table(lines)),
        CloudTableKind::AzList => {
            parse_az_dashed_table(lines).or_else(|| parse_columnar_table(lines))
        }
        CloudTableKind::GcloudList => parse_columnar_table(lines),
    }?;

    if parsed.rows.len() < 3 {
        return None;
    }

    let upper_headers: Vec<String> = parsed
        .headers
        .iter()
        .map(|h| h.to_ascii_uppercase())
        .collect();

    let name_col = find_col(
        &upper_headers,
        &[
            "LOGICALRESOURCEID",
            "LOGICAL_RESOURCE_ID",
            "SERVICE",
            "NAME",
            "PROJECT_ID",
            "ID",
        ],
    );
    let status_cols = find_status_cols(&upper_headers, table_kind);
    let reason_col = find_col(
        &upper_headers,
        &[
            "RESOURCESTATUSREASON",
            "RESOURCE_STATUS_REASON",
            "STATUS_REASON",
            "REASON",
            "MESSAGE",
        ],
    );
    let type_col = find_col(
        &upper_headers,
        &[
            "RESOURCETYPE",
            "RESOURCE_TYPE",
            "MACHINE_TYPE",
            "TYPE",
            "RESOURCEGROUP",
            "RESOURCE_GROUP",
        ],
    );
    let loc_col = find_col(
        &upper_headers,
        &["ZONE", "REGION", "LOCATION", "STACKNAME", "STACK_NAME"],
    );

    if status_cols.is_empty() && table_kind != CloudTableKind::AwsStackEvents {
        return None;
    }

    let mut unhealthy: Vec<&CloudRow<'_>> = Vec::new();
    let mut healthy: Vec<&CloudRow<'_>> = Vec::with_capacity(parsed.rows.len());

    for row in &parsed.rows {
        if is_row_unhealthy(row, &status_cols, reason_col, table_kind) {
            unhealthy.push(row);
        } else {
            healthy.push(row);
        }
    }

    let mut out = String::with_capacity(max_bytes.min(256 + unhealthy.len() * 112 + 256));
    let _ = writeln!(
        out,
        "{label}: {} row(s) ({} unhealthy/attention, {} healthy) {}",
        parsed.rows.len(),
        unhealthy.len(),
        healthy.len(),
        range_tag(1, lines.len())
    );
    for (n, warn) in &parsed.warnings {
        let _ = writeln!(out, "{warn} {}", range_tag(*n, *n));
    }

    // Pin unhealthy / failed / stopped / ROLLBACK / CREATE_FAILED rows verbatim at top.
    let healthy_reserve = if healthy.is_empty() { 48 } else { 220 };
    if !unhealthy.is_empty() {
        let _ = writeln!(out, "Attention ({}):", unhealthy.len());
        let mut shown = 0usize;
        let mut line_buf = String::with_capacity(160);
        for row in &unhealthy {
            line_buf.clear();
            line_buf.push_str("  ");
            write_pinned_row(&mut line_buf, row, &upper_headers, table_kind);
            let _ = writeln!(line_buf, " {}", range_tag(row.line_no, row.line_no));
            if out.len() + line_buf.len() + healthy_reserve > max_bytes {
                break;
            }
            out.push_str(&line_buf);
            shown += 1;
        }
        if shown < unhealthy.len() {
            let rem = &unhealthy[shown..];
            let first = rem.iter().map(|r| r.line_no).min().unwrap_or(1);
            let last = rem.iter().map(|r| r.line_no).max().unwrap_or(first);
            let _ = writeln!(
                out,
                "  ... +{} more attention row(s) {}",
                rem.len(),
                range_tag(first, last)
            );
        }
    }

    // Group healthy rows compactly.
    if !healthy.is_empty() {
        let detailed_groups =
            build_healthy_groups(&healthy, &status_cols, loc_col, type_col, name_col, true);
        let mut candidate = String::with_capacity(detailed_groups.len() * 80 + 24);
        let _ = writeln!(candidate, "Healthy ({}):", healthy.len());
        for (key, stats) in &detailed_groups {
            candidate.push_str("  ");
            write_healthy_group(&mut candidate, key, stats);
            candidate.push('\n');
        }
        if out.len() + candidate.len() <= max_bytes {
            out.push_str(&candidate);
        } else {
            // Fall back to coarser grouping (status + location/type only, then budget-capped).
            let coarse_groups =
                build_healthy_groups(&healthy, &status_cols, loc_col, type_col, name_col, false);
            let _ = writeln!(out, "Healthy ({}):", healthy.len());
            let mut items: Vec<_> = coarse_groups.into_iter().collect();
            items.sort_by(|a, b| b.1.count.cmp(&a.1.count).then_with(|| a.0.cmp(&b.0)));
            let mut shown = 0usize;
            let mut line_buf = String::with_capacity(128);
            for (key, stats) in &items {
                line_buf.clear();
                line_buf.push_str("  ");
                write_healthy_group(&mut line_buf, key, stats);
                line_buf.push('\n');
                if out.len() + line_buf.len() + 64 > max_bytes {
                    break;
                }
                out.push_str(&line_buf);
                shown += 1;
            }
            if shown < items.len() {
                let rem = &items[shown..];
                let rem_rows: usize = rem.iter().map(|(_, s)| s.count).sum();
                let first = rem.iter().map(|(_, s)| s.first_line).min().unwrap_or(1);
                let last = rem.iter().map(|(_, s)| s.last_line).max().unwrap_or(first);
                line_buf.clear();
                let _ = writeln!(
                    line_buf,
                    "  ... +{} more healthy group(s) ({rem_rows} rows) {}",
                    rem.len(),
                    range_tag(first, last)
                );
                if out.len() + line_buf.len() <= max_bytes {
                    out.push_str(&line_buf);
                }
            }
        }
    }

    (out.len() <= max_bytes).then_some(out)
}

struct HealthyGroupStats<'a> {
    count: usize,
    first_line: usize,
    last_line: usize,
    samples: Vec<&'a str>,
}

fn build_healthy_groups<'a>(
    rows: &[&'a CloudRow<'a>],
    status_cols: &[usize],
    loc_col: Option<usize>,
    type_col: Option<usize>,
    name_col: Option<usize>,
    detailed: bool,
) -> BTreeMap<String, HealthyGroupStats<'a>> {
    let mut map: BTreeMap<String, HealthyGroupStats<'a>> = BTreeMap::new();
    let mut key_buf = String::with_capacity(64);
    for row in rows {
        key_buf.clear();
        write_status_label(&mut key_buf, row, status_cols);
        if detailed {
            let loc = loc_col
                .and_then(|c| row.cells.get(c))
                .map(Cow::as_ref)
                .filter(|v| !v.is_empty());
            let ty = type_col
                .and_then(|c| row.cells.get(c))
                .map(Cow::as_ref)
                .filter(|v| !v.is_empty());
            match (loc, ty) {
                (Some(l), Some(t)) => {
                    let _ = write!(key_buf, " ({l}, {t})");
                }
                (Some(v), None) | (None, Some(v)) => {
                    let _ = write!(key_buf, " ({v})");
                }
                (None, None) => {}
            }
        }
        let sample = name_col
            .and_then(|c| row.cells.get(c))
            .map(Cow::as_ref)
            .filter(|v| !v.is_empty())
            .or_else(|| row.cells.iter().map(Cow::as_ref).find(|v| !v.is_empty()));

        if let Some(entry) = map.get_mut(key_buf.as_str()) {
            entry.count += 1;
            entry.first_line = entry.first_line.min(row.line_no);
            entry.last_line = entry.last_line.max(row.line_no);
            if let Some(s) = sample
                && entry.samples.len() < 2
                && !entry.samples.contains(&s)
            {
                entry.samples.push(s);
            }
        } else {
            let mut samples = Vec::with_capacity(2);
            if let Some(s) = sample {
                samples.push(s);
            }
            map.insert(
                key_buf.clone(),
                HealthyGroupStats {
                    count: 1,
                    first_line: row.line_no,
                    last_line: row.line_no,
                    samples,
                },
            );
        }
    }
    map
}

fn write_healthy_group(dst: &mut String, key: &str, stats: &HealthyGroupStats<'_>) {
    let _ = write!(dst, "{key} ×{}", stats.count);
    if !stats.samples.is_empty() {
        if stats.count == 1 {
            let _ = write!(dst, " ({})", stats.samples[0]);
        } else {
            dst.push_str(" (e.g. ");
            for (i, s) in stats.samples.iter().enumerate() {
                if i > 0 {
                    dst.push_str(", ");
                }
                dst.push_str(s);
            }
            dst.push(')');
        }
    }
    let _ = write!(dst, " {}", range_tag(stats.first_line, stats.last_line));
}

fn find_col(upper_headers: &[String], candidates: &[&str]) -> Option<usize> {
    for cand in candidates {
        if let Some(idx) = upper_headers.iter().position(|h| h == cand) {
            return Some(idx);
        }
    }
    None
}

fn find_status_cols(upper_headers: &[String], kind: CloudTableKind) -> Vec<usize> {
    let mut cols = Vec::new();
    for (idx, h) in upper_headers.iter().enumerate() {
        let is_status = matches!(
            h.as_str(),
            "STATUS"
                | "STATE"
                | "READY"
                | "PROVISIONINGSTATE"
                | "RUNNINGSTATUS"
                | "RUNNING_STATUS"
                | "POWERSTATE"
                | "AVAILABILITYSTATE"
                | "HEALTHSTATE"
                | "HEALTH"
                | "RESOURCESTATUS"
                | "RESOURCE_STATUS"
                | "LIFECYCLE_STATE"
                | "OPERATIONALSTATE"
        );
        if is_status {
            cols.push(idx);
        }
    }
    if cols.is_empty() && kind == CloudTableKind::AwsStackEvents {
        for (idx, h) in upper_headers.iter().enumerate() {
            if h.contains("STATUS") && !h.contains("REASON") {
                cols.push(idx);
            }
        }
    }
    cols
}

fn write_status_label(dst: &mut String, row: &CloudRow<'_>, status_cols: &[usize]) {
    let mut count = 0usize;
    let mut first = "";
    for &c in status_cols {
        if let Some(v) = row.cells.get(c)
            && !v.is_empty()
        {
            if count == 0 {
                first = v.as_ref();
            } else {
                if count == 1 {
                    dst.push_str(first);
                }
                dst.push_str(" / ");
                dst.push_str(v.as_ref());
            }
            count += 1;
        }
    }
    if count == 0 {
        dst.push_str("OK");
    } else if count == 1 {
        if first == "✔" || first == "✓" || first == "+" {
            dst.push_str("READY");
        } else {
            dst.push_str(first);
        }
    }
}

fn is_healthy_cloud_status(val: &str) -> bool {
    const HEALTHY: &[&str] = &[
        "RUNNING",
        "RUNNABLE",
        "ACTIVE",
        "READY",
        "SUCCEEDED",
        "SUCCESS",
        "OK",
        "AVAILABLE",
        "ENABLED",
        "HEALTHY",
        "VM RUNNING",
        "ONLINE",
        "NORMAL",
        "TRUE",
        "✔",
        "✓",
        "+",
    ];
    HEALTHY.iter().any(|h| val.eq_ignore_ascii_case(h))
}

fn is_row_unhealthy(
    row: &CloudRow<'_>,
    status_cols: &[usize],
    reason_col: Option<usize>,
    kind: CloudTableKind,
) -> bool {
    if let Some(rc) = reason_col
        && let Some(reason) = row.cells.get(rc)
    {
        let r = reason.as_ref();
        if contains_ascii_icase(r, "FAIL")
            || contains_ascii_icase(r, "ERROR")
            || contains_ascii_icase(r, "DENIED")
            || contains_ascii_icase(r, "EXCEEDED")
            || contains_ascii_icase(r, "ROLLBACK")
            || contains_ascii_icase(r, "CANCELLED")
            || contains_ascii_icase(r, "CANCELED")
            || contains_ascii_icase(r, "TIMEOUT")
        {
            return true;
        }
    }

    for &col in status_cols {
        let val = row.cells.get(col).map_or("", Cow::as_ref).trim();
        if val.is_empty() {
            continue;
        }
        match kind {
            CloudTableKind::AwsStackEvents => {
                if contains_ascii_icase(val, "FAILED")
                    || contains_ascii_icase(val, "ROLLBACK")
                    || contains_ascii_icase(val, "ERROR")
                    || contains_ascii_icase(val, "ABORT")
                    || contains_ascii_icase(val, "TIMEOUT")
                    || contains_ascii_icase(val, "CANCEL")
                {
                    return true;
                }
            }
            CloudTableKind::GcloudList | CloudTableKind::AzList => {
                if !is_healthy_cloud_status(val) {
                    return true;
                }
            }
        }
    }
    false
}

fn write_pinned_row(
    dst: &mut String,
    row: &CloudRow<'_>,
    upper_headers: &[String],
    kind: CloudTableKind,
) {
    if kind == CloudTableKind::AwsStackEvents {
        // Show ResourceStatus, LogicalResourceId, ResourceType, full Reason, and Timestamp!
        let mut wrote = false;
        for names in [
            &["RESOURCESTATUS", "RESOURCE_STATUS", "STATUS"][..],
            &["LOGICALRESOURCEID", "LOGICAL_RESOURCE_ID", "NAME"][..],
            &["RESOURCETYPE", "RESOURCE_TYPE", "TYPE"][..],
            &[
                "RESOURCESTATUSREASON",
                "RESOURCE_STATUS_REASON",
                "REASON",
                "MESSAGE",
            ][..],
            &["TIMESTAMP"][..],
        ] {
            if let Some(c) = find_col(upper_headers, names)
                && let Some(v) = row.cells.get(c)
                && !v.is_empty()
            {
                if wrote {
                    dst.push_str("  ");
                }
                dst.push_str(&collapse_spaces(v));
                wrote = true;
            }
        }
        if wrote {
            return;
        }
    }
    let mut wrote = false;
    for c in &row.cells {
        let clean = collapse_spaces(c);
        if !clean.is_empty() {
            if wrote {
                dst.push_str("  ");
            }
            dst.push_str(&clean);
            wrote = true;
        }
    }
}

/// Parse AWS CLI `--output table` (`+---+`, `| ... |`).
fn parse_aws_bordered_table<'a>(lines: &'a [Cow<'a, str>]) -> Option<ParsedCloudTable<'a>> {
    let mut warnings = Vec::new();
    let mut headers: Vec<Cow<'a, str>> = Vec::new();
    let mut rows: Vec<CloudRow<'a>> = Vec::new();
    let mut saw_border = false;

    for (idx, line) in lines.iter().enumerate() {
        let line_no = idx + 1;
        let trimmed = line.as_ref().trim();
        if trimmed.is_empty() {
            continue;
        }
        if is_aws_border_line(trimmed) {
            saw_border = true;
            continue;
        }
        if trimmed.starts_with('|') && trimmed.ends_with('|') {
            let cells: Vec<Cow<'a, str>> = trimmed[1..trimmed.len() - 1]
                .split('|')
                .map(|c| Cow::Borrowed(c.trim()))
                .collect();
            // Skip single-cell title banner like `| DescribeStackEvents |`.
            if cells.len() == 1 {
                continue;
            }
            if headers.is_empty() {
                headers = cells;
            } else if cells.len() == headers.len() {
                rows.push(CloudRow { line_no, cells });
            }
            continue;
        }
        if is_warning_or_error(line) {
            warnings.push((line_no, trimmed));
        }
    }

    if !saw_border || headers.len() < 2 || rows.is_empty() {
        return None;
    }
    Some(ParsedCloudTable {
        headers,
        rows,
        warnings,
    })
}

fn is_aws_border_line(trimmed: &str) -> bool {
    trimmed.len() >= 5
        && (trimmed.starts_with('+') || trimmed.starts_with('-'))
        && trimmed.bytes().all(|b| matches!(b, b'+' | b'-' | b'='))
}

/// Parse AWS CLI `--output text` for `cloudformation describe-stack-events`.
/// Lines look like:
/// `STACKEVENTS\t<EventId>\t<LogicalResourceId>\t<PhysicalResourceId>\t<ResourceStatus>\t[<ResourceStatusReason>]\t<ResourceType>\t<StackId>\t<StackName>\t<Timestamp>`
fn parse_aws_stack_events_text<'a>(lines: &'a [Cow<'a, str>]) -> Option<ParsedCloudTable<'a>> {
    let mut warnings = Vec::new();
    let mut rows: Vec<CloudRow<'a>> = Vec::new();

    for (idx, line) in lines.iter().enumerate() {
        let line_no = idx + 1;
        let raw = line.as_ref();
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(rest) = raw.strip_prefix("STACKEVENTS\t") {
            let fields: Vec<&str> = rest.split('\t').collect();
            if fields.len() < 5 {
                continue;
            }
            // Locate the CloudFormation ResourceStatus token (e.g. CREATE_COMPLETE, UPDATE_FAILED, ROLLBACK_IN_PROGRESS).
            let status_idx = fields.iter().position(|f| is_cfn_status_token(f));
            let Some(si) = status_idx else {
                continue;
            };
            let logical_id = Cow::Borrowed(fields.get(1).copied().unwrap_or("").trim());
            let status = Cow::Borrowed(fields[si].trim());
            let type_idx = fields[si + 1..]
                .iter()
                .position(|f| f.contains("::"))
                .map(|off| si + 1 + off);
            let resource_type = Cow::Borrowed(
                type_idx
                    .and_then(|ti| fields.get(ti))
                    .copied()
                    .unwrap_or("")
                    .trim(),
            );
            // Reason sits between status and resource_type when present.
            let reason = match type_idx {
                Some(ti) if ti == si + 2 => Cow::Borrowed(fields[si + 1].trim()),
                Some(ti) if ti > si + 2 => Cow::Owned(
                    fields[si + 1..ti]
                        .iter()
                        .map(|s| s.trim())
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join(" "),
                ),
                _ => Cow::Borrowed(""),
            };
            let timestamp = Cow::Borrowed(
                fields
                    .iter()
                    .rev()
                    .find(|f| f.contains('T') && f.len() >= 19 && f.as_bytes()[4] == b'-')
                    .copied()
                    .unwrap_or("")
                    .trim(),
            );
            rows.push(CloudRow {
                line_no,
                cells: vec![timestamp, status, logical_id, resource_type, reason],
            });
            continue;
        }
        if is_warning_or_error(raw) {
            warnings.push((line_no, trimmed));
        }
    }

    if rows.is_empty() {
        return None;
    }
    Some(ParsedCloudTable {
        headers: vec![
            Cow::Borrowed("Timestamp"),
            Cow::Borrowed("ResourceStatus"),
            Cow::Borrowed("LogicalResourceId"),
            Cow::Borrowed("ResourceType"),
            Cow::Borrowed("ResourceStatusReason"),
        ],
        rows,
        warnings,
    })
}

fn is_cfn_status_token(s: &str) -> bool {
    let t = s.trim();
    !t.is_empty()
        && t.bytes().all(|b| b.is_ascii_uppercase() || b == b'_')
        && (t.ends_with("_COMPLETE")
            || t.ends_with("_IN_PROGRESS")
            || t.ends_with("_FAILED")
            || t.ends_with("_SKIPPED"))
}

fn parse_span_table_rows<'a>(
    lines: &'a [Cow<'a, str>],
    start_idx: usize,
    headers: Vec<Cow<'a, str>>,
    spans: &[(usize, Option<usize>)],
    mut warnings: Vec<(usize, &'a str)>,
    skip_listed_footer: bool,
) -> Option<ParsedCloudTable<'a>> {
    let mut rows = Vec::with_capacity(lines.len().saturating_sub(start_idx));
    for (offset, line) in lines[start_idx..].iter().enumerate() {
        let line_no = start_idx + 1 + offset;
        let raw = line.as_ref();
        let trimmed = raw.trim();
        if trimmed.is_empty() || (skip_listed_footer && trimmed.starts_with("Listed ")) {
            continue;
        }
        if is_warning_or_error(raw) {
            warnings.push((line_no, trimmed));
            continue;
        }
        let cells = slice_by_char_spans(raw, spans);
        if cells.iter().any(|c| !c.is_empty()) {
            rows.push(CloudRow { line_no, cells });
        }
    }
    (!rows.is_empty()).then_some(ParsedCloudTable {
        headers,
        rows,
        warnings,
    })
}

/// Parse `az ... -o table` output with dashed column underline on row 2.
fn parse_az_dashed_table<'a>(lines: &'a [Cow<'a, str>]) -> Option<ParsedCloudTable<'a>> {
    let mut warnings = Vec::new();
    let mut header_idx = None;
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.as_ref().trim();
        if trimmed.is_empty() {
            continue;
        }
        if is_warning_or_error(line) {
            warnings.push((idx + 1, trimmed));
            continue;
        }
        if let Some(next) = lines.get(idx + 1)
            && is_az_dash_line(next)
        {
            header_idx = Some(idx);
            break;
        }
        return None;
    }
    let h_idx = header_idx?;
    let spans = dash_char_spans(lines[h_idx + 1].as_ref());
    if spans.len() < 2 {
        return None;
    }
    let headers = slice_by_char_spans(lines[h_idx].as_ref(), &spans);
    parse_span_table_rows(lines, h_idx + 2, headers, &spans, warnings, false)
}

fn is_az_dash_line(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.len() >= 5
        && trimmed.contains("--")
        && trimmed.bytes().all(|b| b == b'-' || b == b' ')
        && trimmed.split_whitespace().count() >= 2
}

fn dash_char_spans(dash_line: &str) -> Vec<(usize, Option<usize>)> {
    let mut starts = Vec::new();
    let mut in_dash = false;
    for (char_idx, ch) in dash_line.chars().enumerate() {
        if ch == '-' && !in_dash {
            starts.push(char_idx);
            in_dash = true;
        } else if ch != '-' {
            in_dash = false;
        }
    }
    starts
        .iter()
        .enumerate()
        .map(|(i, &s)| (s, starts.get(i + 1).copied()))
        .collect()
}

/// Parse whitespace-aligned display tables (`gcloud ... list`, etc.) using char
/// column positions so multi-byte glyphs like `✔` never skew column slicing.
fn parse_columnar_table<'a>(lines: &'a [Cow<'a, str>]) -> Option<ParsedCloudTable<'a>> {
    let mut warnings = Vec::new();
    let mut header_idx = None;
    for (idx, line) in lines.iter().enumerate() {
        let raw = line.as_ref();
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if is_warning_or_error(raw) {
            warnings.push((idx + 1, trimmed));
            continue;
        }
        if looks_like_table_header(raw) {
            header_idx = Some(idx);
            break;
        }
        return None;
    }
    let h_idx = header_idx?;
    let header_line = lines[h_idx].as_ref();

    let mut headers: Vec<Cow<'a, str>> = Vec::new();
    let mut starts: Vec<usize> = Vec::new();
    let header_is_ascii = header_line.is_ascii();
    for m in TABLE_HEADER_COL.find_iter(header_line) {
        let char_start = if header_is_ascii {
            m.start()
        } else {
            header_line[..m.start()].chars().count()
        };
        headers.push(Cow::Borrowed(m.as_str()));
        starts.push(char_start);
    }
    if headers.len() < 2 {
        return None;
    }
    // `gcloud run services list` leaves a leading glyph column (`✔` / `X`) with blank header.
    if starts[0] >= 2 {
        headers.insert(0, Cow::Borrowed("READY"));
        starts.insert(0, 0);
    }
    let spans: Vec<_> = starts
        .iter()
        .enumerate()
        .map(|(i, &s)| (s, starts.get(i + 1).copied()))
        .collect();
    parse_span_table_rows(lines, h_idx + 1, headers, &spans, warnings, true)
}

fn looks_like_table_header(line: &str) -> bool {
    let mut count = 0usize;
    for m in TABLE_HEADER_COL.find_iter(line) {
        let c = m.as_str();
        let valid = c.bytes().any(|b| b.is_ascii_uppercase())
            && c.bytes().all(|b| {
                b.is_ascii_uppercase()
                    || b.is_ascii_digit()
                    || matches!(b, b'_' | b'-' | b' ' | b'/' | b'(' | b')')
            });
        if !valid {
            return false;
        }
        count += 1;
    }
    count >= 2
}

fn slice_by_char_spans<'a>(line: &'a str, spans: &[(usize, Option<usize>)]) -> Vec<Cow<'a, str>> {
    let mut cells = Vec::with_capacity(spans.len());
    if line.is_ascii() {
        let len = line.len();
        for &(start, end) in spans {
            let b_start = start.min(len);
            let b_end = end.map_or(len, |e| e.min(len));
            if b_start >= b_end {
                cells.push(Cow::Borrowed(""));
            } else {
                let cell = line[b_start..b_end].trim();
                if cell.len() > 512 {
                    cells.push(Cow::Owned(format!("{}...", clip(cell, 509))));
                } else {
                    cells.push(Cow::Borrowed(cell));
                }
            }
        }
        return cells;
    }

    let char_bytes: Vec<usize> = line.char_indices().map(|(b, _)| b).collect();
    let total_chars = char_bytes.len();
    let byte_at = |char_idx: usize| -> usize {
        if char_idx >= total_chars {
            line.len()
        } else {
            char_bytes[char_idx]
        }
    };

    for &(start, end) in spans {
        let b_start = byte_at(start);
        let b_end = end.map_or(line.len(), byte_at);
        if b_start >= b_end {
            cells.push(Cow::Borrowed(""));
        } else {
            let cell = line[b_start..b_end].trim();
            if cell.len() > 512 {
                cells.push(Cow::Owned(format!("{}...", clip(cell, 509))));
            } else {
                cells.push(Cow::Borrowed(cell));
            }
        }
    }
    cells
}

// ============================================================================
// 5. `terraform validate` / `tofu validate` / `terragrunt validate`
// ============================================================================

struct TfValidateDiag {
    is_error: bool,
    summary: String,
    resource: Option<String>,
    location: Option<String>,
    detail: Option<String>,
    first_line: usize,
    last_line: usize,
}

fn strip_tf_box_prefix(raw: &str) -> &str {
    let trimmed = raw.trim_start();
    if let Some(rest) = trimmed.strip_prefix('│') {
        rest.strip_prefix(' ').unwrap_or(rest).trim()
    } else {
        trimmed.trim()
    }
}

fn format_terraform_validate(
    lines: &[Cow<'_, str>],
    label: &str,
    max_bytes: usize,
) -> Option<String> {
    // Fail closed on JSON output (`terraform validate -json`).
    if let Some(first) = lines.iter().map(|l| l.trim()).find(|l| !l.is_empty())
        && (first.starts_with('{') || first.starts_with('['))
    {
        return None;
    }

    let mut diags: Vec<TfValidateDiag> = Vec::new();
    let mut current: Option<TfValidateDiag> = None;
    let mut success_line: Option<(usize, &str)> = None;
    let mut box_start: Option<usize> = None;

    for (idx, line) in lines.iter().enumerate() {
        let line_no = idx + 1;
        let raw = line.as_ref();
        let trimmed = raw.trim();

        if trimmed.is_empty() {
            continue;
        }
        if trimmed == "╷" {
            if let Some(d) = current.take() {
                diags.push(d);
            }
            box_start = Some(line_no);
            continue;
        }
        if trimmed == "╵" {
            if let Some(mut d) = current.take() {
                d.last_line = line_no;
                diags.push(d);
            }
            box_start = None;
            continue;
        }

        let body = strip_tf_box_prefix(raw);
        if body.is_empty() {
            if let Some(d) = current.as_mut() {
                d.last_line = line_no;
            }
            continue;
        }
        if body.starts_with("Success!") {
            if let Some(d) = current.take() {
                diags.push(d);
            }
            success_line = Some((line_no, body));
            continue;
        }
        if let Some(rest) = body
            .strip_prefix("Error:")
            .or_else(|| body.strip_prefix("Warning:"))
        {
            if let Some(d) = current.take() {
                diags.push(d);
            }
            let is_error = body.starts_with("Error:");
            let first = box_start.take().unwrap_or(line_no);
            current = Some(TfValidateDiag {
                is_error,
                summary: rest.trim().to_owned(),
                resource: None,
                location: None,
                detail: None,
                first_line: first,
                last_line: line_no,
            });
            continue;
        }
        if let Some(d) = current.as_mut() {
            d.last_line = line_no;
            if let Some(res) = body.strip_prefix("with ") {
                if d.resource.is_none() {
                    d.resource = Some(res.trim().trim_end_matches(',').to_owned());
                }
            } else if let Some(caps) = TF_ON_LINE.captures(body) {
                if d.location.is_none() {
                    d.location = Some(format!("{}:{}", &caps[1], &caps[2]));
                }
            } else if TF_SNIPPET_LINE.is_match(body)
                || (body.starts_with("(and ") && body.ends_with(" elsewhere)"))
            {
                // Skip raw source snippet and overflow boilerplate; line pointers link back.
            } else if d.detail.is_none() {
                d.detail = Some(clip(body, 200).to_owned());
            }
        }
    }
    if let Some(d) = current.take() {
        diags.push(d);
    }

    if diags.is_empty() {
        return None;
    }

    // Group by (severity rank: 0=error, 1=warning; summary).
    let mut groups: BTreeMap<(u8, String), Vec<&TfValidateDiag>> = BTreeMap::new();
    let mut err_count = 0usize;
    let mut warn_count = 0usize;
    for d in &diags {
        if d.is_error {
            err_count += 1;
        } else {
            warn_count += 1;
        }
        let rank = u8::from(!d.is_error);
        groups.entry((rank, d.summary.clone())).or_default().push(d);
    }

    let mut ordered: Vec<_> = groups.into_iter().collect();
    ordered.sort_by(|((ra, sa), da), ((rb, sb), db)| {
        ra.cmp(rb).then(db.len().cmp(&da.len())).then(sa.cmp(sb))
    });

    let mut out = String::with_capacity(max_bytes.min(256 + ordered.len() * 140));
    let _ = writeln!(
        out,
        "{label}: {} diagnostic(s) ({err_count} error(s), {warn_count} warning(s)) · {} rule(s) {}",
        diags.len(),
        ordered.len(),
        range_tag(1, lines.len())
    );
    if let Some((ln, msg)) = success_line {
        let _ = writeln!(out, "{msg} {}", range_tag(ln, ln));
    }

    let mut shown_groups = 0usize;
    for ((rank, summary), items) in &ordered {
        let sev = if *rank == 0 { "error" } else { "warning" };
        let first = items[0];
        let mut block = String::with_capacity(160);
        let _ = write!(block, "{sev} {summary} ×{}", items.len());
        if let Some(detail) = &first.detail {
            let _ = write!(block, "  {detail}");
        }
        block.push('\n');

        let mut places: Vec<String> = Vec::new();
        for item in items {
            let place = match (&item.resource, &item.location) {
                (Some(r), Some(l)) => format!("{r} ({l})"),
                (Some(r), None) => r.clone(),
                (None, Some(l)) => l.clone(),
                (None, None) => continue,
            };
            if !places.contains(&place) {
                places.push(place);
            }
        }
        block.push_str("  ");
        for (i, p) in places.iter().take(4).enumerate() {
            if i > 0 {
                block.push_str(", ");
            }
            block.push_str(p);
        }
        if places.len() > 4 {
            let _ = write!(block, " +{} more", places.len() - 4);
        }
        if !places.is_empty() {
            block.push(' ');
        }
        let _ = writeln!(block, "{}", range_tag(first.first_line, first.last_line));

        if out.len() + block.len() + 64 > max_bytes {
            break;
        }
        out.push_str(&block);
        shown_groups += 1;
    }

    if shown_groups < ordered.len() {
        let rem = &ordered[shown_groups..];
        let rem_diags: usize = rem.iter().map(|(_, v)| v.len()).sum();
        let first = rem
            .iter()
            .flat_map(|(_, v)| v.iter().map(|d| d.first_line))
            .min()
            .unwrap_or(1);
        let last = rem
            .iter()
            .flat_map(|(_, v)| v.iter().map(|d| d.last_line))
            .max()
            .unwrap_or(first);
        let note = format!(
            "+{} more rule(s) ({rem_diags} diagnostics) {}\n",
            rem.len(),
            range_tag(first, last)
        );
        if out.len() + note.len() <= max_bytes {
            out.push_str(&note);
        }
    }

    (out.len() <= max_bytes).then_some(out)
}

// ============================================================================
// 6. `kubectl rollout history` / `oc rollout history`
// ============================================================================

struct RolloutRev<'a> {
    rev: u64,
    cause: &'a str,
    line_no: usize,
}

struct RolloutSection<'a> {
    resource: &'a str,
    first_line: usize,
    last_line: usize,
    revs: Vec<RolloutRev<'a>>,
}

fn format_kube_rollout_history(
    lines: &[Cow<'_, str>],
    label: &str,
    max_bytes: usize,
) -> Option<String> {
    // Reject JSON/YAML or single-revision Pod Template dumps (fail closed).
    if let Some(first) = lines.iter().map(|l| l.trim()).find(|l| !l.is_empty())
        && (first.starts_with('{') || first.starts_with('[') || first == "---")
    {
        return None;
    }

    let mut sections: Vec<RolloutSection<'_>> = Vec::new();
    let mut warnings: Vec<(usize, &str)> = Vec::new();
    let mut pending_resource: Option<(usize, &str)> = None;
    let mut in_table = false;

    for (idx, line) in lines.iter().enumerate() {
        let line_no = idx + 1;
        let raw = line.as_ref();
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            in_table = false;
            continue;
        }
        if trimmed.starts_with("Pod Template:") {
            // Single-revision template output stays verbatim.
            return None;
        }
        if is_warning_or_error(raw) {
            warnings.push((line_no, trimmed));
            continue;
        }
        if trimmed.starts_with("REVISION") && trimmed.contains("CHANGE-CAUSE") {
            let (res_line, res_name) = pending_resource.take().unwrap_or((line_no, "workload"));
            sections.push(RolloutSection {
                resource: res_name,
                first_line: res_line,
                last_line: line_no,
                revs: Vec::new(),
            });
            in_table = true;
            continue;
        }
        if in_table
            && let Some(caps) = ROLLOUT_ROW.captures(trimmed)
            && let Ok(rev) = caps[1].parse::<u64>()
        {
            if let Some(sec) = sections.last_mut() {
                sec.last_line = line_no;
                sec.revs.push(RolloutRev {
                    rev,
                    cause: caps.get(2).map_or("", |m| m.as_str()),
                    line_no,
                });
            }
            continue;
        }
        in_table = false;
        pending_resource = Some((line_no, trimmed));
    }

    let total_revs: usize = sections.iter().map(|s| s.revs.len()).sum();
    if sections.is_empty() || total_revs < 6 {
        return None;
    }

    const KEEP_RECENT: usize = 5;
    let mut out = String::with_capacity(max_bytes.min(256 + sections.len() * 256));
    for (n, warn) in &warnings {
        let _ = writeln!(out, "{warn} {}", range_tag(*n, *n));
    }

    for sec in &sections {
        if sec.revs.is_empty() {
            continue;
        }
        let latest = sec.revs.last().map_or(0, |r| r.rev);
        let hdr = format!(
            "{label}: {} ({} revisions, latest=#{latest}) {}\n",
            sec.resource,
            sec.revs.len(),
            range_tag(sec.first_line, sec.last_line)
        );
        if out.len() + hdr.len() > max_bytes {
            break;
        }
        out.push_str(&hdr);

        let recent_start = sec.revs.len().saturating_sub(KEEP_RECENT);
        let mut i = 0usize;
        while i < sec.revs.len() {
            // Collapse contiguous runs of older `<none>` revisions (>= 2 rows).
            if i < recent_start && is_none_cause(sec.revs[i].cause) {
                let start = i;
                while i < recent_start && is_none_cause(sec.revs[i].cause) {
                    i += 1;
                }
                let run = &sec.revs[start..i];
                if run.len() >= 2 {
                    let line = format!(
                        "  #{}..#{} ({} revisions, <none>) {}\n",
                        run[0].rev,
                        run[run.len() - 1].rev,
                        run.len(),
                        range_tag(run[0].line_no, run[run.len() - 1].line_no)
                    );
                    if out.len() + line.len() <= max_bytes {
                        out.push_str(&line);
                    }
                    continue;
                }
                // Single `<none>` row: emit verbatim.
                i = start;
            }
            let r = &sec.revs[i];
            let cause = if r.cause.is_empty() {
                "<none>"
            } else {
                clip(r.cause, 200)
            };
            let line = format!(
                "  #{}  {cause} {}\n",
                r.rev,
                range_tag(r.line_no, r.line_no)
            );
            if out.len() + line.len() + 48 > max_bytes && i + 1 < sec.revs.len() {
                let rem = &sec.revs[i..];
                let note = format!(
                    "  ... +{} more revision(s) {}\n",
                    rem.len(),
                    range_tag(rem[0].line_no, rem[rem.len() - 1].line_no)
                );
                if out.len() + note.len() <= max_bytes {
                    out.push_str(&note);
                }
                break;
            }
            if out.len() + line.len() <= max_bytes {
                out.push_str(&line);
            }
            i += 1;
        }
    }

    (out.len() <= max_bytes).then_some(out)
}

#[inline]
fn is_none_cause(cause: &str) -> bool {
    cause.is_empty() || cause == "<none>"
}

// ============================================================================
// 7. `aws ec2 describe-instances` (display `--output text` / `--output table`)
// ============================================================================

struct Ec2Instance<'a> {
    id: &'a str,
    name: Option<&'a str>,
    instance_type: &'a str,
    state: &'a str,
    first_line: usize,
    last_line: usize,
}

fn format_aws_ec2_instances(lines: &[Cow<'_, str>], max_bytes: usize) -> Option<String> {
    // Reject JSON/YAML outright so `jsonview` or default preview handles them.
    if let Some(first) = lines.iter().map(|l| l.trim()).find(|l| !l.is_empty())
        && (first.starts_with('{') || first.starts_with('[') || first == "---")
    {
        return None;
    }

    // Try bordered AWS `--output table` via standard cloud table pipeline first.
    if parse_aws_bordered_table(lines).is_some() {
        return format_cloud_table(
            lines,
            "aws ec2 describe-instances",
            CloudTableKind::GcloudList,
            max_bytes,
        );
    }

    // Parse `--output text` (`INSTANCES\t...`, `STATE\t<code>\t<state>`, `TAGS\tName\t<name>`).
    let mut instances: Vec<Ec2Instance<'_>> = Vec::new();
    let mut warnings: Vec<(usize, &str)> = Vec::new();

    for (idx, line) in lines.iter().enumerate() {
        let line_no = idx + 1;
        let raw = line.as_ref();
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(rest) = raw.strip_prefix("INSTANCES\t") {
            let fields: Vec<&str> = rest.split('\t').collect();
            let id = fields
                .iter()
                .copied()
                .find(|f| EC2_INSTANCE_ID.is_match(f.trim()))
                .map(str::trim)
                .unwrap_or("");
            if id.is_empty() {
                continue;
            }
            let itype = fields
                .iter()
                .copied()
                .find(|f| EC2_INSTANCE_TYPE.is_match(f.trim()))
                .map(str::trim)
                .unwrap_or("unknown");
            instances.push(Ec2Instance {
                id,
                name: None,
                instance_type: itype,
                state: "",
                first_line: line_no,
                last_line: line_no,
            });
            continue;
        }
        if let Some(cur) = instances.last_mut() {
            if let Some(rest) = raw.strip_prefix("STATE\t") {
                if cur.state.is_empty() {
                    let state = rest
                        .split('\t')
                        .nth(1)
                        .or_else(|| rest.split('\t').next())
                        .unwrap_or("")
                        .trim();
                    if !state.is_empty() {
                        cur.state = state;
                        cur.last_line = line_no;
                    }
                }
                continue;
            }
            if let Some(rest) = raw.strip_prefix("TAGS\t") {
                let mut parts = rest.splitn(2, '\t');
                if parts.next().is_some_and(|k| k.trim() == "Name")
                    && let Some(name) = parts.next().map(str::trim)
                    && !name.is_empty()
                {
                    cur.name = Some(name);
                    cur.last_line = line_no;
                }
                continue;
            }
            if raw.starts_with("RESERVATIONS\t") {
                continue;
            }
            if raw.contains('\t') {
                cur.last_line = line_no;
                continue;
            }
        }
        if is_warning_or_error(raw) {
            warnings.push((line_no, trimmed));
        }
    }

    if instances.len() < 3 {
        return None;
    }

    let mut attention: Vec<&Ec2Instance<'_>> = Vec::new();
    let mut healthy: Vec<&Ec2Instance<'_>> = Vec::new();
    for inst in &instances {
        if inst.state.eq_ignore_ascii_case("running") {
            healthy.push(inst);
        } else {
            attention.push(inst);
        }
    }

    let mut out = String::with_capacity(max_bytes.min(256 + attention.len() * 96 + 256));
    let _ = writeln!(
        out,
        "aws ec2 describe-instances: {} instance(s) ({} unhealthy/attention, {} running) {}",
        instances.len(),
        attention.len(),
        healthy.len(),
        range_tag(1, lines.len())
    );
    for (n, warn) in &warnings {
        let _ = writeln!(out, "{warn} {}", range_tag(*n, *n));
    }

    let healthy_reserve = if healthy.is_empty() { 48 } else { 200 };
    if !attention.is_empty() {
        let _ = writeln!(out, "Attention ({}):", attention.len());
        let mut shown = 0usize;
        for inst in &attention {
            let state = if inst.state.is_empty() {
                "unknown"
            } else {
                inst.state
            };
            let label = match inst.name {
                Some(name) => format!("{} ({name})", inst.id),
                None => inst.id.to_owned(),
            };
            let line = format!(
                "  {label}  {}  {state} {}\n",
                inst.instance_type,
                range_tag(inst.first_line, inst.last_line)
            );
            if out.len() + line.len() + healthy_reserve > max_bytes {
                break;
            }
            out.push_str(&line);
            shown += 1;
        }
        if shown < attention.len() {
            let rem = &attention[shown..];
            let first = rem.iter().map(|i| i.first_line).min().unwrap_or(1);
            let last = rem.iter().map(|i| i.last_line).max().unwrap_or(first);
            let _ = writeln!(
                out,
                "  ... +{} more attention instance(s) {}",
                rem.len(),
                range_tag(first, last)
            );
        }
    }

    if !healthy.is_empty() {
        let _ = writeln!(out, "Running ({}):", healthy.len());
        let mut by_type: BTreeMap<&str, (usize, usize, usize, Vec<&str>)> = BTreeMap::new();
        for inst in &healthy {
            let entry = by_type
                .entry(inst.instance_type)
                .or_insert_with(|| (0, inst.first_line, inst.last_line, Vec::new()));
            entry.0 += 1;
            entry.1 = entry.1.min(inst.first_line);
            entry.2 = entry.2.max(inst.last_line);
            let sample = inst.name.unwrap_or(inst.id);
            if entry.3.len() < 2 && !entry.3.contains(&sample) {
                entry.3.push(sample);
            }
        }
        for (itype, (count, first, last, samples)) in &by_type {
            let sample_str = if *count == 1 {
                format!(" ({})", samples[0])
            } else {
                format!(" (e.g. {})", samples.join(", "))
            };
            let line = format!(
                "  running ({itype}) ×{count}{sample_str} {}\n",
                range_tag(*first, *last)
            );
            if out.len() + line.len() > max_bytes {
                break;
            }
            out.push_str(&line);
        }
    }

    (out.len() <= max_bytes).then_some(out)
}

// ============================================================================
// 8. `helm history` & `helm status`
// ============================================================================

struct HelmHistoryRow<'a> {
    rev: u64,
    status: &'a str,
    chart: &'a str,
    app_version: &'a str,
    description: &'a str,
    line_no: usize,
}

#[inline]
fn is_helm_superseded(status: &str) -> bool {
    status.eq_ignore_ascii_case("superseded")
}

#[inline]
fn is_helm_deployed(status: &str) -> bool {
    status.eq_ignore_ascii_case("deployed")
}

#[inline]
fn is_helm_attention(status: &str) -> bool {
    status.eq_ignore_ascii_case("failed")
        || status.eq_ignore_ascii_case("uninstalling")
        || status.eq_ignore_ascii_case("unknown")
        || status
            .as_bytes()
            .get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case(b"pending-"))
}

fn format_helm_history_row(row: &HelmHistoryRow<'_>) -> String {
    let mut line = String::with_capacity(96);
    let _ = write!(line, "  #{}  {}", row.rev, row.status);
    if !row.chart.is_empty() {
        let _ = write!(line, "  {}", row.chart);
    }
    if !row.app_version.is_empty() {
        let _ = write!(line, " (app {})", row.app_version);
    }
    if !row.description.is_empty() {
        let desc = collapse_spaces(row.description);
        let clipped = clip(&desc, 160);
        let _ = write!(line, "  {clipped}");
        if clipped.len() < desc.len() {
            line.push_str("...");
        }
    }
    let _ = writeln!(line, " {}", range_tag(row.line_no, row.line_no));
    line
}

fn format_helm_superseded_run(run: &[HelmHistoryRow<'_>]) -> String {
    let first = &run[0];
    let last = &run[run.len() - 1];
    let chart_note = match (first.chart.is_empty(), last.chart.is_empty()) {
        (false, false) if first.chart == last.chart => format!(" ({})", first.chart),
        (false, false) => format!(" ({}..{})", first.chart, last.chart),
        (false, true) => format!(" ({})", first.chart),
        (true, false) => format!(" ({})", last.chart),
        (true, true) => String::new(),
    };
    format!(
        "  #{}..#{}  superseded ×{}{chart_note} {}\n",
        first.rev,
        last.rev,
        run.len(),
        range_tag(first.line_no, last.line_no)
    )
}

fn parse_helm_history_row_fallback<'a>(
    trimmed: &'a str,
    line_no: usize,
) -> Option<HelmHistoryRow<'a>> {
    let caps = HELM_HISTORY_ROW.captures(trimmed)?;
    let rev: u64 = caps.get(1)?.as_str().parse().ok()?;
    let status = caps.get(3)?.as_str();
    let chart = caps.get(4)?.as_str();
    let tail = caps.get(5).map_or("", |m| m.as_str().trim());
    // Split optional APP VERSION when the first token looks version-like (starts with a digit or `v`+digit).
    let (app_version, description) = match tail.split_once(char::is_whitespace) {
        Some((tok, rest))
            if tok.as_bytes().first().is_some_and(u8::is_ascii_digit)
                || (tok.starts_with('v')
                    && tok.as_bytes().get(1).is_some_and(u8::is_ascii_digit)) =>
        {
            (tok, rest.trim())
        }
        None if tail.as_bytes().first().is_some_and(u8::is_ascii_digit)
            || (tail.starts_with('v')
                && tail.as_bytes().get(1).is_some_and(u8::is_ascii_digit)) =>
        {
            (tail, "")
        }
        _ => ("", tail),
    };
    Some(HelmHistoryRow {
        rev,
        status,
        chart,
        app_version,
        description,
        line_no,
    })
}

fn format_helm_history(lines: &[Cow<'_, str>], max_bytes: usize) -> Option<String> {
    // Reject JSON/YAML outright (fail closed).
    if let Some(first) = lines.iter().map(|l| l.trim()).find(|l| !l.is_empty())
        && (first.starts_with('{') || first.starts_with('[') || first == "---")
    {
        return None;
    }

    let mut warnings: Vec<(usize, &str)> = Vec::new();
    let mut header_idx: Option<usize> = None;
    for (idx, cow) in lines.iter().enumerate() {
        let raw = cow.as_ref();
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if is_warning_or_error(raw) {
            warnings.push((idx + 1, trimmed));
            continue;
        }
        if trimmed.starts_with("REVISION") && trimmed.contains("STATUS") {
            header_idx = Some(idx);
            break;
        }
        return None;
    }
    let h_idx = header_idx?;
    let header_raw = lines[h_idx].as_ref();

    let use_tabs = header_raw.contains('\t');
    let (headers, spans): (Vec<String>, Vec<(usize, Option<usize>)>) = if use_tabs {
        let hdrs: Vec<String> = header_raw
            .split('\t')
            .map(|c| c.trim().to_ascii_uppercase())
            .collect();
        (hdrs, Vec::new())
    } else {
        let mut hdrs = Vec::new();
        let mut starts = Vec::new();
        let ascii = header_raw.is_ascii();
        for m in TABLE_HEADER_COL.find_iter(header_raw) {
            let start = if ascii {
                m.start()
            } else {
                header_raw[..m.start()].chars().count()
            };
            hdrs.push(m.as_str().to_ascii_uppercase());
            starts.push(start);
        }
        let spans = starts
            .iter()
            .enumerate()
            .map(|(i, &s)| (s, starts.get(i + 1).copied()))
            .collect();
        (hdrs, spans)
    };

    let rev_col = find_col(&headers, &["REVISION"])?;
    let status_col = find_col(&headers, &["STATUS"])?;
    let chart_col = find_col(&headers, &["CHART"]);
    let app_col = find_col(&headers, &["APP VERSION", "APP_VERSION"]);
    let desc_col = find_col(&headers, &["DESCRIPTION"]);

    let mut rows: Vec<HelmHistoryRow<'_>> = Vec::with_capacity(lines.len().saturating_sub(h_idx));
    let mut non_empty_after = 0usize;

    for (offset, cow) in lines[h_idx + 1..].iter().enumerate() {
        let line_no = h_idx + 2 + offset;
        let raw = cow.as_ref();
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if is_warning_or_error(raw) {
            warnings.push((line_no, trimmed));
            continue;
        }
        non_empty_after += 1;

        let parsed = if use_tabs && raw.contains('\t') {
            let cells: Vec<&str> = raw.split('\t').map(str::trim).collect();
            let rev = cells.get(rev_col).and_then(|s| s.parse::<u64>().ok());
            let status = cells.get(status_col).copied().unwrap_or("");
            if let Some(rev) = rev
                && !status.is_empty()
                && !status.contains(char::is_whitespace)
            {
                Some(HelmHistoryRow {
                    rev,
                    status,
                    chart: chart_col.and_then(|c| cells.get(c).copied()).unwrap_or(""),
                    app_version: app_col.and_then(|c| cells.get(c).copied()).unwrap_or(""),
                    description: desc_col.and_then(|c| cells.get(c).copied()).unwrap_or(""),
                    line_no,
                })
            } else {
                parse_helm_history_row_fallback(trimmed, line_no)
            }
        } else {
            let cells = if !spans.is_empty() {
                slice_by_char_spans(raw, &spans)
            } else {
                Vec::new()
            };
            let rev = cells
                .get(rev_col)
                .and_then(|s| s.as_ref().parse::<u64>().ok());
            let status = cells.get(status_col).map_or("", Cow::as_ref);
            let valid_status = !status.is_empty()
                && !status.contains(char::is_whitespace)
                && (is_helm_superseded(status)
                    || is_helm_deployed(status)
                    || is_helm_attention(status)
                    || status.eq_ignore_ascii_case("uninstalled"));
            if let Some(rev) = rev
                && valid_status
            {
                // Re-slice from original `&str` to keep borrowed lifetimes clean.
                let slice_borrowed = |col: Option<usize>| -> &str {
                    let Some(ci) = col else {
                        return "";
                    };
                    let Some(&(start, end)) = spans.get(ci) else {
                        return "";
                    };
                    if raw.is_ascii() {
                        let b_start = start.min(raw.len());
                        let b_end = end.map_or(raw.len(), |e| e.min(raw.len()));
                        if b_start >= b_end {
                            ""
                        } else {
                            raw[b_start..b_end].trim()
                        }
                    } else {
                        let b_start = raw.char_indices().nth(start).map_or(raw.len(), |(b, _)| b);
                        let b_end = end
                            .and_then(|e| raw.char_indices().nth(e).map(|(b, _)| b))
                            .unwrap_or(raw.len());
                        if b_start >= b_end {
                            ""
                        } else {
                            raw[b_start..b_end].trim()
                        }
                    }
                };
                Some(HelmHistoryRow {
                    rev,
                    status: slice_borrowed(Some(status_col)),
                    chart: slice_borrowed(chart_col),
                    app_version: slice_borrowed(app_col),
                    description: slice_borrowed(desc_col),
                    line_no,
                })
            } else {
                parse_helm_history_row_fallback(trimmed, line_no)
            }
        };

        if let Some(row) = parsed {
            rows.push(row);
        }
    }

    if rows.len() < 3 || rows.len() * 5 < non_empty_after * 4 {
        return None;
    }

    let mut deployed_rev: Option<u64> = None;
    let mut failed_count = 0usize;
    let mut pending_count = 0usize;
    let mut superseded_count = 0usize;
    for r in &rows {
        if is_helm_deployed(r.status) {
            deployed_rev = Some(r.rev);
        } else if r.status.eq_ignore_ascii_case("failed") {
            failed_count += 1;
        } else if is_helm_attention(r.status) {
            pending_count += 1;
        } else if is_helm_superseded(r.status) {
            superseded_count += 1;
        }
    }

    let mut header = String::with_capacity(128 + warnings.len() * 64);
    let _ = write!(header, "helm history: {} revisions (", rows.len());
    let mut wrote_part = false;
    let push_part = |dst: &mut String, wrote: &mut bool, part: &str| {
        if *wrote {
            dst.push_str(", ");
        }
        dst.push_str(part);
        *wrote = true;
    };
    if let Some(rev) = deployed_rev {
        push_part(&mut header, &mut wrote_part, &format!("deployed=#{rev}"));
    } else if let Some(last) = rows.last() {
        push_part(
            &mut header,
            &mut wrote_part,
            &format!("latest=#{} {}", last.rev, last.status),
        );
    }
    if failed_count > 0 {
        push_part(
            &mut header,
            &mut wrote_part,
            &format!("{failed_count} failed"),
        );
    }
    if pending_count > 0 {
        push_part(
            &mut header,
            &mut wrote_part,
            &format!("{pending_count} pending/attention"),
        );
    }
    if superseded_count > 0 {
        push_part(
            &mut header,
            &mut wrote_part,
            &format!("{superseded_count} superseded"),
        );
    }
    let _ = writeln!(header, ") {}", range_tag(1, lines.len()));
    for (n, warn) in &warnings {
        let _ = writeln!(header, "{warn} {}", range_tag(*n, *n));
    }

    // Chronological rendering collapsing contiguous runs of >= 2 `superseded` rows.
    let mut segments: Vec<(u8, usize, usize, String)> = Vec::new();
    let mut i = 0;
    while i < rows.len() {
        if is_helm_superseded(rows[i].status) {
            let start = i;
            while i < rows.len() && is_helm_superseded(rows[i].status) {
                i += 1;
            }
            let run = &rows[start..i];
            if run.len() >= 2 {
                segments.push((
                    3,
                    run[0].line_no,
                    run[run.len() - 1].line_no,
                    format_helm_superseded_run(run),
                ));
            } else {
                segments.push((
                    3,
                    run[0].line_no,
                    run[0].line_no,
                    format_helm_history_row(&run[0]),
                ));
            }
        } else {
            let r = &rows[i];
            let prio = if is_helm_attention(r.status) {
                0
            } else if is_helm_deployed(r.status) {
                1
            } else {
                2
            };
            segments.push((prio, r.line_no, r.line_no, format_helm_history_row(r)));
            i += 1;
        }
    }

    let mut full =
        String::with_capacity(header.len() + segments.iter().map(|s| s.3.len()).sum::<usize>());
    full.push_str(&header);
    for (_, _, _, text) in &segments {
        full.push_str(text);
    }
    if full.len() <= max_bytes {
        return Some(full);
    }

    // Tight-budget fallback: pin failed/pending/deployed entries first, then fold overflow.
    let mut ordered: Vec<usize> = (0..segments.len()).collect();
    ordered.sort_by_key(|&idx| (segments[idx].0, idx));

    let mut out = String::with_capacity(max_bytes);
    if header.len() > max_bytes {
        return None;
    }
    out.push_str(&header);
    let mut kept = vec![false; segments.len()];
    let mut used = out.len();
    let reserve = 56usize;
    for &idx in &ordered {
        let len = segments[idx].3.len();
        if used + len + reserve <= max_bytes {
            kept[idx] = true;
            used += len;
        }
    }
    let mut omitted_count = 0usize;
    let mut omitted_first = usize::MAX;
    let mut omitted_last = 0usize;
    for (idx, seg) in segments.iter().enumerate() {
        if kept[idx] {
            out.push_str(&seg.3);
        } else {
            omitted_count += 1;
            omitted_first = omitted_first.min(seg.1);
            omitted_last = omitted_last.max(seg.2);
        }
    }
    if omitted_count > 0 {
        let note = format!(
            "  ... +{omitted_count} more history entry(ies) {}\n",
            range_tag(omitted_first, omitted_last)
        );
        if out.len() + note.len() <= max_bytes {
            out.push_str(&note);
        }
    }
    (out.len() <= max_bytes).then_some(out)
}

fn parse_ratio(tok: &str) -> Option<(usize, usize)> {
    let (a, b) = tok.split_once('/')?;
    Some((a.parse().ok()?, b.parse().ok()?))
}

fn helm_status_resource_unhealthy(headers: &[String], cells: &[Cow<'_, str>]) -> bool {
    let get = |names: &[&str]| {
        find_col(headers, names)
            .and_then(|c| cells.get(c))
            .map(Cow::as_ref)
            .filter(|v| !v.is_empty())
    };
    if let Some(status) = get(&["STATUS", "PHASE"])
        && !matches!(
            status,
            "Running"
                | "Completed"
                | "Succeeded"
                | "Active"
                | "Bound"
                | "Ready"
                | "Complete"
                | "Available"
                | "True"
        )
    {
        return true;
    }
    if let Some(ready) = get(&["READY"])
        && let Some((actual, desired)) = parse_ratio(ready)
    {
        let completed = get(&["STATUS"]).is_some_and(|s| matches!(s, "Completed" | "Succeeded"));
        if !completed && (actual != desired || desired == 0) {
            return true;
        }
    }
    if let Some(restarts) = get(&["RESTARTS"])
        && let Some(first_tok) = restarts.split_whitespace().next()
        && let Ok(n) = first_tok.parse::<usize>()
        && n > 0
    {
        return true;
    }
    if let Some(comp) = get(&["COMPLETIONS"])
        && let Some((done, total)) = parse_ratio(comp)
        && done != total
    {
        return true;
    }
    if let (Some(desired), Some(avail)) = (get(&["DESIRED"]), get(&["AVAILABLE"]))
        && let (Ok(d), Ok(a)) = (desired.parse::<usize>(), avail.parse::<usize>())
        && a < d
    {
        return true;
    }
    cells.iter().any(|c| {
        let s = c.as_ref();
        contains_ascii_icase(s, "crashloopbackoff")
            || contains_ascii_icase(s, "imagepullbackoff")
            || contains_ascii_icase(s, "errimagepull")
            || contains_ascii_icase(s, "oomkilled")
            || contains_ascii_icase(s, "evicted")
            || contains_ascii_icase(s, "notready")
            || contains_ascii_icase(s, "unhealthy")
            || contains_ascii_icase(s, "backoff")
            || s.eq_ignore_ascii_case("error")
            || s.eq_ignore_ascii_case("failed")
            || s.eq_ignore_ascii_case("pending")
    })
}

fn format_helm_status(lines: &[Cow<'_, str>], max_bytes: usize) -> Option<String> {
    // Reject JSON/YAML outright (fail closed).
    if let Some(first) = lines.iter().map(|l| l.trim()).find(|l| !l.is_empty())
        && (first.starts_with('{') || first.starts_with('[') || first == "---")
    {
        return None;
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Section {
        Meta,
        Hooks,
        Resources,
        Notes,
    }

    let mut section = Section::Meta;
    let mut name: Option<&str> = None;
    let mut namespace: Option<&str> = None;
    let mut status: Option<&str> = None;
    let mut revision: Option<&str> = None;
    let mut last_deployed: Option<&str> = None;
    let mut description: Option<&str> = None;
    let mut test_suite: Option<&str> = None;
    let mut warnings: Vec<(usize, &str)> = Vec::new();

    struct ResourceSection<'a> {
        kind: &'a str,
        first_line: usize,
        last_line: usize,
        rows: Vec<(usize, &'a str)>,
    }

    let mut hook_lines: Vec<(usize, &str)> = Vec::new();
    let mut resource_sections: Vec<ResourceSection<'_>> = Vec::new();
    let mut note_lines: Vec<(usize, &str)> = Vec::new();

    for (idx, cow) in lines.iter().enumerate() {
        let line_no = idx + 1;
        let raw = cow.as_ref();
        let trimmed = raw.trim();

        if section != Section::Notes && indent_of(raw) == 0 {
            if trimmed == "HOOKS:" {
                section = Section::Hooks;
                continue;
            }
            if trimmed == "RESOURCES:" {
                section = Section::Resources;
                continue;
            }
            if trimmed == "NOTES:" {
                section = Section::Notes;
                continue;
            }
        }

        match section {
            Section::Meta => {
                if trimmed.is_empty() {
                    continue;
                }
                if is_warning_or_error(raw) {
                    warnings.push((line_no, trimmed));
                    continue;
                }
                if let Some(v) = raw.strip_prefix("NAME:") {
                    name = Some(v.trim());
                } else if let Some(v) = raw.strip_prefix("NAMESPACE:") {
                    namespace = Some(v.trim());
                } else if let Some(v) = raw.strip_prefix("STATUS:") {
                    status = Some(v.trim());
                } else if let Some(v) = raw.strip_prefix("REVISION:") {
                    revision = Some(v.trim());
                } else if let Some(v) = raw.strip_prefix("LAST DEPLOYED:") {
                    last_deployed = Some(v.trim());
                } else if let Some(v) = raw.strip_prefix("DESCRIPTION:") {
                    description = Some(v.trim());
                } else if let Some(v) = raw.strip_prefix("TEST SUITE:") {
                    test_suite = Some(v.trim());
                } else if name.is_none() {
                    // Unrecognized leading content before `NAME:`.
                    return None;
                }
            }
            Section::Hooks => {
                if !trimmed.is_empty() {
                    hook_lines.push((line_no, raw));
                }
            }
            Section::Resources => {
                if trimmed.is_empty() {
                    continue;
                }
                if let Some(kind) = trimmed.strip_prefix("==>") {
                    resource_sections.push(ResourceSection {
                        kind: kind.trim(),
                        first_line: line_no,
                        last_line: line_no,
                        rows: Vec::new(),
                    });
                } else if let Some(sec) = resource_sections.last_mut() {
                    sec.last_line = line_no;
                    sec.rows.push((line_no, raw));
                } else if is_warning_or_error(raw) {
                    warnings.push((line_no, trimmed));
                }
            }
            Section::Notes => {
                note_lines.push((line_no, raw));
            }
        }
    }

    let rel_name = name?;
    if status.is_none() && revision.is_none() {
        return None;
    }

    let mut out = String::with_capacity(max_bytes.min(1024));
    let _ = write!(out, "helm status: {rel_name}");
    let mut meta_parts: Vec<String> = Vec::new();
    if let Some(ns) = namespace.filter(|s| !s.is_empty()) {
        meta_parts.push(format!("ns={ns}"));
    }
    if let Some(st) = status.filter(|s| !s.is_empty()) {
        meta_parts.push(format!("status={st}"));
    }
    if let Some(rev) = revision.filter(|s| !s.is_empty()) {
        meta_parts.push(format!("rev={rev}"));
    }
    if let Some(dep) = last_deployed.filter(|s| !s.is_empty()) {
        meta_parts.push(format!("deployed={dep}"));
    }
    if !meta_parts.is_empty() {
        let _ = write!(out, " ({})", meta_parts.join(", "));
    }
    let _ = writeln!(out, " {}", range_tag(1, lines.len()));

    if let Some(desc) = description.filter(|s| !s.is_empty()) {
        let _ = writeln!(out, "Description: {}", clip(desc, 200));
    }
    if let Some(ts) = test_suite.filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("none")) {
        let _ = writeln!(out, "Test suite: {ts}");
    }
    for (n, warn) in &warnings {
        let _ = writeln!(out, "{warn} {}", range_tag(*n, *n));
    }

    // Summarize HOOKS section if present.
    if !hook_lines.is_empty() {
        let mut succeeded_count = 0usize;
        let mut succeeded_first = usize::MAX;
        let mut succeeded_last = 0usize;
        let mut hook_issues: Vec<(usize, String)> = Vec::new();
        let mut cur_name: Option<&str> = None;
        let mut cur_first = 0usize;
        for &(ln, raw) in &hook_lines {
            let t = raw.trim();
            if t == "---" {
                cur_name = None;
                cur_first = ln;
            } else if let Some(v) = t.strip_prefix("NAME:") {
                cur_name = Some(v.trim());
                if cur_first == 0 {
                    cur_first = ln;
                }
            } else if let Some(v) = t.strip_prefix("PHASE:") {
                let phase = v.trim();
                if phase.eq_ignore_ascii_case("succeeded") {
                    succeeded_count += 1;
                    succeeded_first = succeeded_first.min(cur_first.max(1));
                    succeeded_last = succeeded_last.max(ln);
                } else {
                    hook_issues.push((
                        ln,
                        format!(
                            "  hook {} phase={phase} {}",
                            cur_name.unwrap_or("(unnamed)"),
                            range_tag(cur_first.max(1), ln)
                        ),
                    ));
                }
            }
        }
        if !hook_issues.is_empty() || succeeded_count > 0 {
            let _ = writeln!(out, "Hooks:");
            for (_, line) in &hook_issues {
                if out.len() + line.len() < max_bytes {
                    let _ = writeln!(out, "{line}");
                }
            }
            if succeeded_count > 0 {
                let line = format!(
                    "  {succeeded_count} succeeded hook(s) {}\n",
                    range_tag(succeeded_first, succeeded_last)
                );
                if out.len() + line.len() <= max_bytes {
                    out.push_str(&line);
                }
            }
        }
    }

    // Summarize RESOURCES section: pin unhealthy rows verbatim, fold healthy rows per kind.
    if !resource_sections.is_empty() {
        let mut unhealthy_lines: Vec<String> = Vec::new();
        let mut kind_summaries: Vec<(usize, usize, String)> = Vec::new();
        let mut total_resources = 0usize;

        for sec in &resource_sections {
            let Some((_, header_line)) = sec.rows.first() else {
                continue;
            };
            let mut hdrs = Vec::new();
            let mut starts = Vec::new();
            let ascii = header_line.is_ascii();
            for m in TABLE_HEADER_COL.find_iter(header_line) {
                let start = if ascii {
                    m.start()
                } else {
                    header_line[..m.start()].chars().count()
                };
                hdrs.push(m.as_str().to_ascii_uppercase());
                starts.push(start);
            }
            if hdrs.is_empty() {
                continue;
            }
            let spans: Vec<_> = starts
                .iter()
                .enumerate()
                .map(|(i, &s)| (s, starts.get(i + 1).copied()))
                .collect();
            let name_col = find_col(&hdrs, &["NAME"]).unwrap_or(0);

            let mut healthy_count = 0usize;
            let mut unhealthy_count = 0usize;
            let mut samples: Vec<String> = Vec::new();
            let mut row_first = usize::MAX;
            let mut row_last = 0usize;

            for &(ln, raw) in &sec.rows[1..] {
                let cells = slice_by_char_spans(raw, &spans);
                if cells.iter().all(|c| c.is_empty()) {
                    continue;
                }
                total_resources += 1;
                row_first = row_first.min(ln);
                row_last = row_last.max(ln);
                if helm_status_resource_unhealthy(&hdrs, &cells) {
                    unhealthy_count += 1;
                    let compact = collapse_spaces(raw);
                    unhealthy_lines.push(format!(
                        "  [{}] {} {}\n",
                        sec.kind,
                        clip(&compact, 180),
                        range_tag(ln, ln)
                    ));
                } else {
                    healthy_count += 1;
                    if samples.len() < 2
                        && let Some(n) = cells.get(name_col).filter(|s| !s.is_empty())
                    {
                        samples.push(n.as_ref().to_owned());
                    }
                }
            }

            if healthy_count > 0 || unhealthy_count > 0 {
                let span_first = if row_first == usize::MAX {
                    sec.first_line
                } else {
                    sec.first_line.min(row_first)
                };
                let span_last = sec.last_line.max(row_last);
                let mut line = String::with_capacity(96);
                let _ = write!(line, "  {}: {healthy_count} healthy", sec.kind);
                if unhealthy_count > 0 {
                    let _ = write!(line, ", {unhealthy_count} unhealthy");
                }
                if !samples.is_empty() {
                    if healthy_count <= samples.len() {
                        let _ = write!(line, " ({})", samples.join(", "));
                    } else {
                        let _ = write!(line, " (e.g. {})", samples.join(", "));
                    }
                }
                let _ = writeln!(line, " {}", range_tag(span_first, span_last));
                kind_summaries.push((span_first, span_last, line));
            }
        }

        if total_resources > 0 {
            if !unhealthy_lines.is_empty() {
                let _ = writeln!(out, "Attention ({}):", unhealthy_lines.len());
                let mut shown = 0usize;
                for line in &unhealthy_lines {
                    if out.len() + line.len() + 64 > max_bytes {
                        break;
                    }
                    out.push_str(line);
                    shown += 1;
                }
                if shown < unhealthy_lines.len() {
                    let note = format!(
                        "  ... +{} more unhealthy resource(s) {}\n",
                        unhealthy_lines.len() - shown,
                        range_tag(1, lines.len())
                    );
                    if out.len() + note.len() <= max_bytes {
                        out.push_str(&note);
                    }
                }
            }
            let _ = writeln!(
                out,
                "Resources: {total_resources} across {} kind(s):",
                kind_summaries.len()
            );
            let mut shown = 0usize;
            for (_, _, line) in &kind_summaries {
                if out.len() + line.len() + 64 > max_bytes {
                    break;
                }
                out.push_str(line);
                shown += 1;
            }
            if shown < kind_summaries.len() {
                let rem = &kind_summaries[shown..];
                let first = rem.iter().map(|r| r.0).min().unwrap_or(1);
                let last = rem.iter().map(|r| r.1).max().unwrap_or(first);
                let note = format!(
                    "  ... +{} more resource kind(s) {}\n",
                    rem.len(),
                    range_tag(first, last)
                );
                if out.len() + note.len() <= max_bytes {
                    out.push_str(&note);
                }
            }
        }
    }

    // Summarize NOTES section if present.
    let non_empty_notes: Vec<(usize, &str)> = note_lines
        .iter()
        .copied()
        .filter(|(_, s)| !s.trim().is_empty())
        .collect();
    if !non_empty_notes.is_empty() {
        let first_n = non_empty_notes[0].0;
        let last_n = non_empty_notes[non_empty_notes.len() - 1].0;
        let raw_notes_bytes: usize = note_lines.iter().map(|(_, s)| s.len() + 1).sum();
        if non_empty_notes.len() <= 4 && raw_notes_bytes <= 220 {
            let mut block = format!("Notes {}:\n", range_tag(first_n, last_n));
            for &(_, s) in &non_empty_notes {
                let _ = writeln!(block, "  {}", s.trim());
            }
            if out.len() + block.len() <= max_bytes {
                out.push_str(&block);
            }
        } else {
            let mut pinned_notes: Vec<(usize, &str)> = Vec::new();
            for &(ln, raw) in &non_empty_notes {
                let t = raw.trim();
                let is_important = contains_ascii_icase(t, "warning")
                    || contains_ascii_icase(t, "error")
                    || contains_ascii_icase(t, "important")
                    || contains_ascii_icase(t, "caution")
                    || contains_ascii_icase(t, "deprecated");
                if is_important && pinned_notes.len() < 4 {
                    pinned_notes.push((ln, t));
                }
            }
            // Also preserve up to 2 concise lead/URL lines when not already pinned.
            let mut lead_added = 0usize;
            for &(ln, raw) in &non_empty_notes {
                if lead_added >= 2 {
                    break;
                }
                let t = raw.trim();
                let looks_border = t.len() >= 4
                    && t.chars()
                        .all(|c| matches!(c, '*' | '=' | '-' | '#' | '+' | '─' | '═' | ' '));
                if looks_border || pinned_notes.iter().any(|(p, _)| *p == ln) {
                    continue;
                }
                if t.contains("http://") || t.contains("https://") || lead_added == 0 {
                    pinned_notes.push((ln, t));
                    lead_added += 1;
                }
            }
            pinned_notes.sort_by_key(|(ln, _)| *ln);
            let folded = non_empty_notes.len().saturating_sub(pinned_notes.len());
            let hdr = format!(
                "Notes: {} lines ({folded} folded) {}\n",
                non_empty_notes.len(),
                range_tag(first_n, last_n)
            );
            if out.len() + hdr.len() <= max_bytes {
                out.push_str(&hdr);
                for (ln, text) in &pinned_notes {
                    let line = format!("  {} {}\n", clip(text, 160), range_tag(*ln, *ln));
                    if out.len() + line.len() <= max_bytes {
                        out.push_str(&line);
                    }
                }
            }
        }
    }

    (out.len() <= max_bytes).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_kubectl_diff() -> String {
        let mut out = String::new();
        // Resource 1: Real Deployment diff flooded with managedFields + last-applied-configuration + unchanged context.
        let last_applied_old = format!(
            "{{\"apiVersion\":\"apps/v1\",\"kind\":\"Deployment\",\"spec\":{{\"env\":[{}]}}}}",
            (0..30)
                .map(|i| format!("{{\"name\":\"VAR_{i:02}\",\"value\":\"old-val-{i:04}\"}}"))
                .collect::<Vec<_>>()
                .join(",")
        );
        let last_applied_new = last_applied_old.replace("old-val-", "new-val-");
        out.push_str(
            "\
diff -u -N /tmp/LIVE-12345/apps.v1.Deployment.prod.api /tmp/MERGED-12345/apps.v1.Deployment.prod.api
--- /tmp/LIVE-12345/apps.v1.Deployment.prod.api\t2026-01-15 10:00:00.000000000 +0000
+++ /tmp/MERGED-12345/apps.v1.Deployment.prod.api\t2026-01-15 10:00:00.000000000 +0000
@@ -1,140 +1,140 @@
 apiVersion: apps/v1
 kind: Deployment
 metadata:
   annotations:
-    kubectl.kubernetes.io/last-applied-configuration: |
",
        );
        out.push_str(&format!("-      {last_applied_old}\n"));
        out.push_str("+    kubectl.kubernetes.io/last-applied-configuration: |\n");
        out.push_str(&format!("+      {last_applied_new}\n"));
        out.push_str(concat!(
            "     prometheus.io/scrape: \"true\"\n",
            "-  creationTimestamp: \"2025-10-01T00:00:00Z\"\n",
            "-  generation: 14\n",
            "+  creationTimestamp: \"2025-10-01T00:00:00Z\"\n",
            "+  generation: 15\n",
            "   managedFields:\n",
            "   - apiVersion: apps/v1\n",
            "     fieldsType: FieldsV1\n",
            "     fieldsV1:\n",
            "       f:metadata:\n",
            "         f:annotations:\n",
        ));
        for i in 0..45 {
            let _ = writeln!(out, "           f:noise-field-{i:02}: {{}}");
        }
        out.push_str(concat!(
            "     manager: kubectl-client-side-apply\n",
            "     operation: Update\n",
            "     time: \"2026-01-15T09:00:00Z\"\n",
            "   name: api\n",
            "   namespace: prod\n",
            "-  resourceVersion: \"8841201\"\n",
            "+  resourceVersion: \"8841202\"\n",
            "   uid: 9a8b7c6d-1111-2222-3333-444455556666\n",
            " spec:\n",
            "-  replicas: 2\n",
            "+  replicas: 4\n",
            "   selector:\n",
            "     matchLabels:\n",
            "       app: api\n",
            "   strategy:\n",
            "     rollingUpdate:\n",
            "       maxSurge: 25%\n",
            "       maxUnavailable: 25%\n",
            "     type: RollingUpdate\n",
            "   template:\n",
            "     metadata:\n",
            "       labels:\n",
            "         app: api\n",
            "         tier: backend\n",
            "         team: platform\n",
            "         version: v1\n",
            "     spec:\n",
            "       serviceAccountName: api-sa\n",
            "       terminationGracePeriodSeconds: 30\n",
            "       securityContext:\n",
            "         runAsNonRoot: true\n",
            "         runAsUser: 1000\n",
            "       containers:\n",
            "       - name: api\n",
            "-        image: ghcr.io/acme/api:1.4.1\n",
            "+        image: ghcr.io/acme/api:1.4.2\n",
            "         env:\n",
            "         - name: LOG_LEVEL\n",
            "-          value: info\n",
            "+          value: debug\n",
            "         ports:\n",
            "         - containerPort: 8080\n",
            "         resources:\n",
            "           limits:\n",
            "-            memory: 256Mi\n",
            "+            memory: 512Mi\n",
        ));

        // Resource 2 & 3: Metadata-only noise diffs (no spec/data changes at all).
        for svc in ["billing", "worker"] {
            let _ = writeln!(
                out,
                "diff -u -N /tmp/LIVE-12345/v1.Service.prod.{svc} /tmp/MERGED-12345/v1.Service.prod.{svc}"
            );
            let _ = writeln!(
                out,
                "--- /tmp/LIVE-12345/v1.Service.prod.{svc}\t2026-01-15 10:00:00.000000000 +0000"
            );
            let _ = writeln!(
                out,
                "+++ /tmp/MERGED-12345/v1.Service.prod.{svc}\t2026-01-15 10:00:00.000000000 +0000"
            );
            out.push_str(
                "\
@@ -1,35 +1,35 @@
 apiVersion: v1
 kind: Service
 metadata:
   managedFields:
   - apiVersion: v1
     fieldsType: FieldsV1
     fieldsV1:
",
            );
            for i in 0..20 {
                let _ = writeln!(out, "       f:field-{i:02}: {{}}");
            }
            let _ = writeln!(out, "   name: {svc}");
            out.push_str(concat!(
                "   namespace: prod\n",
                "-  resourceVersion: \"1001\"\n",
                "+  resourceVersion: \"1002\"\n",
                "-  generation: 2\n",
                "+  generation: 3\n",
            ));
        }
        out
    }

    fn sample_helm_template() -> String {
        let mut out = String::new();
        out.push_str("WARNING: Kubernetes configuration file is group-readable.\n");
        for i in 1..=6 {
            let _ = write!(
                out,
                "\
---
# Source: app/templates/deployment-{i}.yaml
apiVersion: apps/v1
kind: Deployment
metadata:
  name: svc-{i:02}
  namespace: prod
  labels:
    app.kubernetes.io/name: svc-{i:02}
    helm.sh/chart: app-1.4.2
spec:
  replicas: 3
  selector:
    matchLabels:
      app: svc-{i:02}
  template:
    metadata:
      labels:
        app: svc-{i:02}
    spec:
      serviceAccountName: svc-{i:02}
      containers:
        - name: app
          image: \"ghcr.io/acme/svc-{i:02}:1.4.2\"
          ports:
            - containerPort: 8080
          env:
            - name: ENV
              value: prod
            - name: PORT
              value: \"8080\"
          resources:
            requests:
              cpu: 100m
              memory: 128Mi
            limits:
              cpu: 500m
              memory: 512Mi
---
# Source: app/templates/service-{i}.yaml
apiVersion: v1
kind: Service
metadata:
  name: svc-{i:02}
  namespace: prod
spec:
  type: ClusterIP
  ports:
    - port: 8080
      targetPort: 8080
      protocol: TCP
  selector:
    app: svc-{i:02}
---
# Source: app/templates/configmap-{i}.yaml
apiVersion: v1
kind: ConfigMap
metadata:
  name: cfg-{i:02}
  namespace: prod
data:
"
            );
            for k in 1..=14 {
                let _ = writeln!(out, "  KEY_{k:02}: \"value-for-svc-{i:02}-key-{k:02}\"");
            }
        }
        let val_a = ["c3VwZXIt", "c2VjcmV0", "LXZhbHVl"].concat();
        let val_b = ["YW5vdGhlci", "1zZWNyZXQ", "tdmFsdWU="].concat();
        let _ = write!(
            out,
            concat!(
                "---\n",
                "# Source: app/templates/secret.yaml\n",
                "apiVersion: v1\n",
                "kind: Secret\n",
                "metadata:\n",
                "  name: db-creds\n",
                "  namespace: prod\n",
                "type: Opaque\n",
                "data:\n",
                "  {k1}: {v1}\n",
                "  {k2}: {v2}\n",
            ),
            k1 = ["DB", "_PASS"].concat(),
            v1 = val_a,
            k2 = ["API", "_KEY"].concat(),
            v2 = val_b,
        );
        out
    }

    fn sample_aws_s3_ls() -> String {
        let mut out = String::new();
        out.push_str("                           PRE analytics/\n");
        out.push_str("                           PRE raw/\n");
        for i in 1..=120 {
            let _ = writeln!(
                out,
                "2026-01-15 10:22:{:02}    {:>9} data/2026/01/part-{i:05}.parquet",
                i % 60,
                1024 * 512 + i * 1024
            );
        }
        for i in 1..=80 {
            let _ = writeln!(
                out,
                "2026-01-16 11:10:{:02}    {:>9} logs/app/2026-01-16-{i:04}.log.gz",
                i % 60,
                16_384 + i * 256
            );
        }
        out.push_str("2026-01-16 12:00:00       4096 manifest.json\n");
        out.push_str("Total Objects: 201\n");
        out.push_str("   Total Size: 70000000\n");
        out
    }

    fn sample_gcloud_instances() -> String {
        let mut out = String::from(
            "NAME                 ZONE           MACHINE_TYPE   PREEMPTIBLE  INTERNAL_IP   EXTERNAL_IP    STATUS\n",
        );
        for i in 1..=45 {
            let _ = writeln!(
                out,
                "web-prod-{i:02}          us-central1-a  e2-standard-4               10.128.0.{:<3}  34.120.1.{:<3}   RUNNING",
                i + 1,
                i + 10
            );
        }
        out.push_str(
            "worker-broken-01     us-central1-b  n2-standard-8               10.128.1.10   34.120.2.10    TERMINATED\n",
        );
        out.push_str(
            "worker-stopped-02    us-central1-b  n2-standard-8               10.128.1.11   34.120.2.11    STOPPED\n",
        );
        out
    }

    fn sample_gcloud_run_services() -> String {
        let mut out = String::from(
            "   SERVICE              REGION       URL                                              LAST DEPLOYED BY        LAST DEPLOYED AT\n",
        );
        for i in 1..=30 {
            let _ = writeln!(
                out,
                "✔  api-service-{i:02}       us-central1  https://api-service-{i:02}-abc123-uc.a.run.app     ci@proj.iam.gservice    2026-01-15T10:00:00Z"
            );
        }
        out.push_str(
            "X  payments-broken      us-central1  https://payments-broken-abc123-uc.a.run.app      ci@proj.iam.gservice    2026-01-15T10:05:00Z\n",
        );
        out
    }

    fn sample_cfn_stack_events_table() -> String {
        let mut out = String::from(
            "\
-------------------------------------------------------------------------------------------------------------------------------------------
|                                                           DescribeStackEvents                                                           |
+------------------------+-----------------------+-------------------------+---------------------------+----------------------------------+
|       Timestamp        |   LogicalResourceId   |     ResourceStatus      |       ResourceType        |       ResourceStatusReason       |
+------------------------+-----------------------+-------------------------+---------------------------+----------------------------------+
",
        );
        for i in 1..=40 {
            let _ = writeln!(
                out,
                "|  2026-01-15T10:00:{:02}Z  |  Role{i:02}                |  CREATE_IN_PROGRESS     |  AWS::IAM::Role           |                                  |",
                i % 60
            );
            let _ = writeln!(
                out,
                "|  2026-01-15T10:01:{:02}Z  |  Role{i:02}                |  CREATE_COMPLETE        |  AWS::IAM::Role           |                                  |",
                i % 60
            );
        }
        out.push_str(
            "|  2026-01-15T10:02:01Z  |  ApiTaskDef           |  CREATE_FAILED          |  AWS::ECS::TaskDefinition |  Image pull failed: access denied|\n",
        );
        out.push_str(
            "|  2026-01-15T10:02:02Z  |  prod-stack           |  ROLLBACK_IN_PROGRESS   |  AWS::CloudFormation::Stack |  The following resource(s) failed|\n",
        );
        out.push_str(
            "+------------------------+-----------------------+-------------------------+---------------------------+----------------------------------+\n",
        );
        out
    }

    #[test]
    fn kubectl_diff_folds_metadata_noise_and_keeps_all_real_spec_changes() {
        let raw = sample_kubectl_diff();
        let view = format(
            &["kubectl", "-n", "prod", "diff", "-f", "k8s/"],
            &raw,
            8_192,
        )
        .expect("kubectl diff compacted");

        // All real spec changes preserved verbatim.
        assert!(view.contains("-  replicas: 2"), "{view}");
        assert!(view.contains("+  replicas: 4"), "{view}");
        assert!(
            view.contains("-        image: ghcr.io/acme/api:1.4.1"),
            "{view}"
        );
        assert!(
            view.contains("+        image: ghcr.io/acme/api:1.4.2"),
            "{view}"
        );
        assert!(view.contains("-          value: info"), "{view}");
        assert!(view.contains("+          value: debug"), "{view}");
        assert!(view.contains("-            memory: 256Mi"), "{view}");
        assert!(view.contains("+            memory: 512Mi"), "{view}");
        // Structural YAML ancestor context kept for container change.
        assert!(view.contains("       - name: api"), "{view}");

        // Metadata noise folded with line pointers.
        assert!(view.contains("folded metadata:"), "{view}");
        assert!(view.contains("last-applied-configuration"), "{view}");
        assert!(view.contains("managedFields"), "{view}");
        assert!(!view.contains("f:noise-field-20"), "{view}");
        assert!(!view.contains("old-val-0015"), "{view}");
        // Metadata-only resources collapsed cleanly.
        assert!(
            view.contains("Service/prod/billing (metadata-only diff;"),
            "{view}"
        );
        assert!(
            view.contains("Service/prod/worker (metadata-only diff;"),
            "{view}"
        );
        assert!(view.contains("[stdout:"), "{view}");

        // Substantial byte reduction (> 70%).
        assert!(
            view.len() * 3 < raw.len(),
            "raw={} compacted={}\n{view}",
            raw.len(),
            view.len()
        );
    }

    #[test]
    fn helm_template_compacts_manifests_preserves_warnings_and_hides_secret_values() {
        let raw = sample_helm_template();
        let view = format(&["helm", "template", "app", "./charts/app"], &raw, 8_192)
            .expect("helm template compacted");

        assert!(
            view.contains("WARNING: Kubernetes configuration file is group-readable. [stdout:1]"),
            "{view}"
        );
        assert!(
            view.contains(
                "Deployment/svc-01 (3 replicas, image=ghcr.io/acme/svc-01:1.4.2) [stdout:"
            ),
            "{view}"
        );
        assert!(
            view.contains("Service/svc-01 (ClusterIP :8080) [stdout:"),
            "{view}"
        );
        assert!(
            view.contains("ConfigMap/cfg-01 (14 keys) [stdout:"),
            "{view}"
        );
        assert!(view.contains("Secret/db-creds (2 keys) [stdout:"), "{view}");
        // Security: never emit Secret base64 data values!
        let val_a = ["c3VwZXIt", "c2VjcmV0", "LXZhbHVl"].concat();
        let val_b = ["YW5vdGhlci", "1zZWNyZXQ", "tdmFsdWU="].concat();
        assert!(!view.contains(&val_a), "{view}");
        assert!(!view.contains(&val_b), "{view}");

        // Substantial byte reduction (> 80%).
        assert!(
            view.len() * 5 < raw.len(),
            "raw={} compacted={}\n{view}",
            raw.len(),
            view.len()
        );
    }

    #[test]
    fn aws_s3_ls_groups_by_prefix_and_preserves_pre_dirs() {
        let raw = sample_aws_s3_ls();
        let view = format(
            &["aws", "s3", "ls", "s3://acme-lake/", "--recursive"],
            &raw,
            8_192,
        )
        .expect("aws s3 ls compacted");

        assert!(view.contains("PRE analytics/ [stdout:1]"), "{view}");
        assert!(view.contains("PRE raw/ [stdout:2]"), "{view}");
        assert!(view.contains("data/2026/01/"), "{view}");
        assert!(view.contains("120 files"), "{view}");
        assert!(view.contains(".parquet ×120"), "{view}");
        assert!(view.contains("[stdout:3-122]"), "{view}");
        assert!(view.contains("logs/app/"), "{view}");
        assert!(view.contains("80 files"), "{view}");
        assert!(view.contains(".log.gz ×80"), "{view}");
        assert!(view.contains("[stdout:123-202]"), "{view}");
        assert!(view.contains("manifest.json"), "{view}");

        // Massive byte reduction (> 95%).
        assert!(
            view.len() * 20 < raw.len(),
            "raw={} compacted={}\n{view}",
            raw.len(),
            view.len()
        );
    }

    #[test]
    fn cloud_tables_pin_unhealthy_rows_and_group_healthy_rows() {
        // 1. gcloud compute instances list
        let raw_gce = sample_gcloud_instances();
        let view_gce = format(&["gcloud", "compute", "instances", "list"], &raw_gce, 4_096)
            .expect("gcloud compute instances compacted");
        assert!(view_gce.contains("Attention (2):"), "{view_gce}");
        assert!(view_gce.contains("worker-broken-01"), "{view_gce}");
        assert!(view_gce.contains("TERMINATED"), "{view_gce}");
        assert!(view_gce.contains("[stdout:47]"), "{view_gce}");
        assert!(view_gce.contains("worker-stopped-02"), "{view_gce}");
        assert!(view_gce.contains("STOPPED"), "{view_gce}");
        assert!(view_gce.contains("[stdout:48]"), "{view_gce}");
        assert!(
            view_gce.contains("RUNNING (us-central1-a, e2-standard-4) ×45"),
            "{view_gce}"
        );
        assert!(view_gce.contains("[stdout:2-46]"), "{view_gce}");
        assert!(
            view_gce.len() * 8 < raw_gce.len(),
            "raw={} compacted={}\n{view_gce}",
            raw_gce.len(),
            view_gce.len()
        );

        // 2. gcloud run services list (UTF-8 `✔` glyph column alignment!)
        let raw_run = sample_gcloud_run_services();
        let view_run = format(&["gcloud", "run", "services", "list"], &raw_run, 4_096)
            .expect("gcloud run services compacted");
        assert!(view_run.contains("Attention (1):"), "{view_run}");
        assert!(view_run.contains("payments-broken"), "{view_run}");
        assert!(view_run.contains("[stdout:32]"), "{view_run}");
        assert!(view_run.contains("READY (us-central1) ×30"), "{view_run}");
        assert!(view_run.contains("[stdout:2-31]"), "{view_run}");
        assert!(
            view_run.len() * 8 < raw_run.len(),
            "raw={} compacted={}\n{view_run}",
            raw_run.len(),
            view_run.len()
        );

        // 3. aws cloudformation describe-stack-events (--output table)
        let raw_cfn = sample_cfn_stack_events_table();
        let view_cfn = format(
            &[
                "aws",
                "cloudformation",
                "describe-stack-events",
                "--stack-name",
                "prod-stack",
                "--output",
                "table",
            ],
            &raw_cfn,
            4_096,
        )
        .expect("cfn stack events table compacted");
        assert!(view_cfn.contains("CREATE_FAILED"), "{view_cfn}");
        assert!(
            view_cfn.contains("Image pull failed: access denied"),
            "{view_cfn}"
        );
        assert!(view_cfn.contains("ROLLBACK_IN_PROGRESS"), "{view_cfn}");
        assert!(
            view_cfn.contains("CREATE_COMPLETE (AWS::IAM::Role) ×40"),
            "{view_cfn}"
        );
        assert!(
            view_cfn.len() * 10 < raw_cfn.len(),
            "raw={} compacted={}\n{view_cfn}",
            raw_cfn.len(),
            view_cfn.len()
        );

        // 4. aws cloudformation describe-stack-events (--output text)
        let mut raw_text = String::new();
        for i in 1..=30 {
            let _ = writeln!(
                raw_text,
                "STACKEVENTS\tev-{i}\tRole{i:02}\tarn:aws:iam::123:role/r{i}\tCREATE_COMPLETE\tAWS::IAM::Role\tarn:aws:cfn:1\tprod\t2026-01-15T10:00:{:02}Z",
                i % 60
            );
        }
        raw_text.push_str(
            "STACKEVENTS\tev-31\tApiSvc\tarn:aws:ecs::123:svc/api\tCREATE_FAILED\tTask failed ELB health checks\tAWS::ECS::Service\tarn:aws:cfn:1\tprod\t2026-01-15T10:01:00Z\n",
        );
        let view_text = format(
            &[
                "aws",
                "cloudformation",
                "describe-stack-events",
                "--output",
                "text",
            ],
            &raw_text,
            4_096,
        )
        .expect("cfn text compacted");
        assert!(
            view_text.contains("Task failed ELB health checks"),
            "{view_text}"
        );
        assert!(view_text.contains("[stdout:31]"), "{view_text}");
        assert!(
            view_text.contains("CREATE_COMPLETE (AWS::IAM::Role) ×30"),
            "{view_text}"
        );

        // 5. az vm list -o table
        let mut raw_az = String::from(
            "\
Name             ResourceGroup    Location    ProvisioningState    PowerState
---------------  ---------------  ----------  -------------------  --------------
",
        );
        for i in 1..=25 {
            let _ = writeln!(
                raw_az,
                "vm-web-{i:02}        rg-prod          eastus      Succeeded            VM running"
            );
        }
        raw_az.push_str(
            "vm-batch-01      rg-prod          eastus      Failed               VM deallocated\n",
        );
        let view_az = format(&["az", "vm", "list", "-o", "table"], &raw_az, 4_096)
            .expect("az vm list compacted");
        assert!(view_az.contains("vm-batch-01"), "{view_az}");
        assert!(view_az.contains("VM deallocated"), "{view_az}");
        assert!(view_az.contains("[stdout:28]"), "{view_az}");
        assert!(
            view_az.contains("Succeeded / VM running (eastus, rg-prod) ×25"),
            "{view_az}"
        );
    }

    #[test]
    fn fails_closed_on_machine_formats_secrets_and_tight_budgets() {
        // Secret-printing commands MUST NEVER match.
        for secret_cmd in [
            &[
                "aws",
                "secretsmanager",
                "get-secret-value",
                "--secret-id",
                "x",
            ][..],
            &["aws", "ssm", "get-parameter", "--name", "/db/pass"][..],
            &["aws", "ssm", "get-parameters-by-path", "--path", "/prod"][..],
            &["aws", "sts", "get-caller-identity"][..],
            &["aws", "iam", "list-access-keys"][..],
            &["aws", "kms", "decrypt", "--ciphertext-blob", "x"][..],
            &["gcloud", "auth", "print-access-token"][..],
            &["gcloud", "secrets", "versions", "access", "latest"][..],
            &["az", "keyvault", "secret", "show", "--name", "db"][..],
            &["az", "account", "get-access-token"][..],
            &["kubectl", "get", "secret", "db-creds"][..],
            &["helm", "get", "values", "app"][..],
            &["helm", "get", "all", "app"][..],
            &["helm", "template", "app", "./chart", "--debug"][..],
        ] {
            assert!(
                kind_tag(secret_cmd).is_none(),
                "must NEVER match secret command: {secret_cmd:?}"
            );
        }

        // Machine output flags MUST fail closed.
        for machine_cmd in [
            &[
                "aws",
                "cloudformation",
                "describe-stack-events",
                "--output",
                "json",
            ][..],
            &[
                "aws",
                "cloudformation",
                "describe-stack-events",
                "-o",
                "yaml",
            ][..],
            &["aws", "s3", "ls", "--output", "json"][..],
            &["gcloud", "compute", "instances", "list", "--format", "json"][..],
            &["gcloud", "run", "services", "list", "--format=yaml"][..],
            &[
                "gcloud",
                "container",
                "clusters",
                "list",
                "--format=value(name)",
            ][..],
            &["az", "vm", "list", "-o", "json"][..],
            &["az", "aks", "list", "--output", "yaml"][..],
            &[
                "helm",
                "template",
                "app",
                "./chart",
                "--output-dir",
                "/tmp/out",
            ][..],
        ] {
            assert!(
                kind_tag(machine_cmd).is_none(),
                "must reject machine format: {machine_cmd:?}"
            );
        }

        // JSON stdout payload fails closed even without `--output json`.
        let json_payload = "{\"StackEvents\":[{\"EventId\":\"1\"}]}\n";
        assert!(
            format(
                &["aws", "cloudformation", "describe-stack-events"],
                json_payload,
                4_096
            )
            .is_none()
        );
        assert!(format(&["az", "vm", "list"], "[{\"name\":\"vm1\"}]\n", 4_096).is_none());
        assert!(format(&["kubectl", "diff", "-f", "x.yaml"], "not a diff\n", 4_096).is_none());
        assert!(format(&["helm", "template", "x", "."], "plain text\n", 4_096).is_none());
        assert!(format(&["aws", "s3", "ls"], "random unstructured text\n", 4_096).is_none());

        // Strict `max_bytes` enforcement across all 4 compactors.
        for (cmd, sample) in [
            (
                &["kubectl", "diff", "-f", "k8s/"][..],
                sample_kubectl_diff(),
            ),
            (
                &["helm", "template", "app", "."][..],
                sample_helm_template(),
            ),
            (
                &["aws", "s3", "ls", "s3://b/", "--recursive"][..],
                sample_aws_s3_ls(),
            ),
            (
                &["gcloud", "compute", "instances", "list"][..],
                sample_gcloud_instances(),
            ),
        ] {
            for budget in [256usize, 512, 1024] {
                if let Some(view) = format(cmd, &sample, budget) {
                    assert!(
                        view.len() <= budget && view.len() < sample.len(),
                        "{cmd:?} budget={budget} got len={}",
                        view.len()
                    );
                }
            }
        }
    }

    #[test]
    fn extra_edge_cases_oc_diff_helm_multiline_configmap_and_s3_human_readable() {
        // 1. `oc diff` with path-only resource identification (hunk starts mid-file) + new resource.
        let oc_diff = "\
diff -u -N /tmp/LIVE-9/v1.ConfigMap.staging.app-cfg /tmp/MERGED-9/v1.ConfigMap.staging.app-cfg
--- /tmp/LIVE-9/v1.ConfigMap.staging.app-cfg\t2026-01-15 10:00:00 +0000
+++ /tmp/MERGED-9/v1.ConfigMap.staging.app-cfg\t2026-01-15 10:00:00 +0000
@@ -50,25 +50,25 @@
   managedFields:
   - apiVersion: v1
     fieldsType: FieldsV1
     fieldsV1:
       f:data:
         f:APP_MODE: {}
         f:LOG_LEVEL: {}
         f:FEATURE_A: {}
         f:FEATURE_B: {}
         f:FEATURE_C: {}
         f:FEATURE_D: {}
         f:FEATURE_E: {}
         f:FEATURE_F: {}
         f:FEATURE_G: {}
     manager: oc
     operation: Update
-  resourceVersion: \"55\"
+  resourceVersion: \"56\"
 data:
   APP_MODE: prod
-  LOG_LEVEL: info
+  LOG_LEVEL: warn
";
        let view =
            format(&["oc", "diff", "-f", "cm.yaml"], oc_diff, 4_096).expect("oc diff compacted");
        assert!(
            view.contains("=== ConfigMap/staging/app-cfg [modified]"),
            "{view}"
        );
        assert!(view.contains("-  LOG_LEVEL: info"), "{view}");
        assert!(view.contains("+  LOG_LEVEL: warn"), "{view}");
        assert!(view.contains("folded metadata:"), "{view}");

        // 2. `helm get manifest` with multiline block scalar ConfigMap keys, Ingress, HPA, CronJob.
        let manifest = "\
---
# Source: umbrella/charts/api/templates/configmap.yaml
apiVersion: v1
kind: ConfigMap
metadata:
  name: app-config
  namespace: prod
data:
  server.yaml: |
    host: 0.0.0.0
    port: 8080
    tls:
      enabled: true
      minVersion: \"1.3\"
  routes.yaml: |
    - path: /health
    - path: /ready
    - path: /metrics
  LOG_LEVEL: info
---
# Source: umbrella/charts/web/templates/ingress.yaml
apiVersion: networking.k8s.io/v1
kind: Ingress
metadata:
  name: public-web
  namespace: prod
spec:
  rules:
    - host: app.example.com
      http:
        paths:
          - path: /
            pathType: Prefix
            backend:
              service:
                name: web
                port:
                  number: 80
    - host: api.example.com
      http:
        paths:
          - path: /
            pathType: Prefix
            backend:
              service:
                name: api
                port:
                  number: 8080
---
# Source: umbrella/charts/api/templates/cronjob.yaml
apiVersion: batch/v1
kind: CronJob
metadata:
  name: nightly-cleanup
  namespace: prod
spec:
  schedule: \"0 2 * * *\"
  jobTemplate:
    spec:
      template:
        spec:
          containers:
            - name: cleanup
              image: ghcr.io/acme/cleanup:1.0.0
";
        let view = format(&["helm", "get", "manifest", "umbrella"], manifest, 4_096)
            .expect("helm get manifest compacted");
        // Must count ONLY the 3 top-level ConfigMap keys (not nested YAML lines in block scalars!).
        assert!(view.contains("ConfigMap/app-config (3 keys)"), "{view}");
        assert!(
            view.contains("Ingress/public-web (hosts=app.example.com, api.example.com)"),
            "{view}"
        );
        assert!(
            view.contains(
                "CronJob/nightly-cleanup (schedule=0 2 * * *, image=ghcr.io/acme/cleanup:1.0.0)"
            ),
            "{view}"
        );

        // 3. `aws s3 ls --human-readable` + `gcloud container clusters list`.
        let mut s3_hr = String::new();
        for i in 1..=40 {
            let _ = writeln!(
                s3_hr,
                "2026-01-15 10:00:{:02}   12.5 MiB backups/2026/db-{i:03}.tar.gz",
                i % 60
            );
        }
        let view_hr = format(
            &[
                "aws",
                "s3",
                "ls",
                "s3://backups/",
                "--recursive",
                "--human-readable",
            ],
            &s3_hr,
            4_096,
        )
        .expect("aws s3 ls human-readable compacted");
        assert!(view_hr.contains("backups/2026/"), "{view_hr}");
        assert!(view_hr.contains("40 files"), "{view_hr}");
        assert!(view_hr.contains(".tar.gz ×40"), "{view_hr}");
        assert!(view_hr.contains("~500.0 MiB"), "{view_hr}");

        let mut gke = String::from(
            "NAME            LOCATION      MASTER_VERSION    MASTER_IP     MACHINE_TYPE   NODE_VERSION      NUM_NODES  STATUS\n",
        );
        for i in 1..=15 {
            let _ = writeln!(
                gke,
                "cluster-prod-{i:02} us-east1      1.31.3-gke.1056   34.73.12.{:<3}  e2-standard-4  1.31.3-gke.1056   12         RUNNING",
                i
            );
        }
        gke.push_str(
            "cluster-eu-01   europe-west1  1.31.3-gke.1056   35.195.2.9    e2-standard-2  1.31.3-gke.1056   3          DEGRADED\n",
        );
        let view_gke = format(&["gcloud", "container", "clusters", "list"], &gke, 4_096)
            .expect("gke clusters compacted");
        assert!(view_gke.contains("cluster-eu-01"), "{view_gke}");
        assert!(view_gke.contains("DEGRADED"), "{view_gke}");
        assert!(
            view_gke.contains("RUNNING (us-east1, e2-standard-4) ×15"),
            "{view_gke}"
        );
    }

    #[test]
    fn report_measured_byte_reductions() {
        let cases: &[(&str, &[&str], String)] = &[
            (
                "kubectl diff",
                &["kubectl", "-n", "prod", "diff", "-f", "k8s/"],
                sample_kubectl_diff(),
            ),
            (
                "helm template",
                &["helm", "template", "app", "./charts/app"],
                sample_helm_template(),
            ),
            (
                "aws s3 ls",
                &["aws", "s3", "ls", "s3://acme-lake/", "--recursive"],
                sample_aws_s3_ls(),
            ),
            (
                "gcloud compute instances list",
                &["gcloud", "compute", "instances", "list"],
                sample_gcloud_instances(),
            ),
            (
                "gcloud run services list",
                &["gcloud", "run", "services", "list"],
                sample_gcloud_run_services(),
            ),
            (
                "aws cloudformation describe-stack-events",
                &[
                    "aws",
                    "cloudformation",
                    "describe-stack-events",
                    "--output",
                    "table",
                ],
                sample_cfn_stack_events_table(),
            ),
        ];
        for (name, cmd, raw) in cases {
            let compacted = format(cmd, raw, 8_192).expect(name);
            let pct = 100.0 * (1.0 - (compacted.len() as f64 / raw.len() as f64));
            eprintln!(
                "cloud_views metric: {name}: {} -> {} bytes ({pct:.1}% reduction)",
                raw.len(),
                compacted.len()
            );
            assert!(pct >= 65.0, "{name} reduction too small: {pct:.1}%");
        }
    }

    #[test]
    fn helm_template_preserves_notes_warnings_errors_summarizes_k8s_kinds_and_hides_secrets() {
        let secret_val_a = ["c3VwZXIt", "c2VjcmV0", "LXBhc3M="].concat();
        let secret_val_b = ["cGxhaW50ZXh0", "LXNlY3JldA=="].concat();
        let secret_val_c = ["Zmxvdy1z", "ZWNyZXQ="].concat();
        let raw = format!(
            "\x1b[33mWARNING: chart uses deprecated API version\x1b[0m\n\
---
# Source: stack/templates/statefulset.yaml
apiVersion: apps/v1
kind: StatefulSet
metadata:
  name: pg-primary
  namespace: prod
spec:
  replicas: 3
  serviceName: pg-headless
  template:
    spec:
      containers:
        - name: postgres
          image: postgres:16.4
          env:
            - name: PGDATA
              value: /var/lib/postgresql/data/pgdata
  volumeClaimTemplates:
    - metadata:
        name: pgdata
      spec:
        accessModes: [\"ReadWriteOnce\"]
        resources:
          requests:
            storage: 50Gi
---
# Source: stack/templates/daemonset.yaml
apiVersion: apps/v1
kind: DaemonSet
metadata:
  name: node-agent
  namespace: prod
spec:
  template:
    spec:
      hostNetwork: true
      containers:
        - name: agent
          image: ghcr.io/acme/node-agent:2.1.0
---
# Source: stack/templates/job.yaml
apiVersion: batch/v1
kind: Job
metadata:
  name: db-migrate
  namespace: prod
spec:
  completions: 2
  parallelism: 2
  template:
    spec:
      containers:
        - name: migrate
          image: ghcr.io/acme/migrate:1.9.0
---
# Source: stack/templates/clusterrole.yaml
apiVersion: rbac.authorization.k8s.io/v1
kind: ClusterRole
metadata:
  name: stack-reader
rules:
- apiGroups: [\"\"]
  resources: [\"pods\", \"services\"]
  verbs: [\"get\", \"list\", \"watch\"]
- apiGroups: [\"apps\"]
  resources: [\"deployments\", \"statefulsets\"]
  verbs: [\"get\", \"list\"]
---
# Source: stack/templates/secret-block.yaml
apiVersion: v1
kind: Secret
metadata:
  name: app-creds
  namespace: prod
type: kubernetes.io/tls
data:
  tls.crt: {secret_val_a}
stringData:
  api_token: |
    {secret_val_b}
    WARNING: must never leak secret block text
---
# Source: stack/templates/secret-flow.yaml
apiVersion: v1
kind: Secret
metadata:
  name: inline-creds
  namespace: prod
data: {{ KEY_A: \"{secret_val_c}\", KEY_B: \"{secret_val_a}\" }}
---
# Source: stack/templates/serviceaccount.yaml
apiVersion: v1
kind: ServiceAccount
metadata:
  name: stack-sa
  namespace: prod
automountServiceAccountToken: false
imagePullSecrets:
- name: ghcr-pull
Error: non-fatal template render hint
NOTES:
1. Verify rollout status:
  kubectl -n prod rollout status statefulset/pg-primary
2. Inspect logs if pods fail to start.
"
        );

        let view = format(
            &["helm", "template", "stack", "./charts/stack"],
            &raw,
            4_096,
        )
        .expect("helm template compacted");

        // Verbatim WARNING:, Error:, and multi-line NOTES: with exact archive pointers.
        assert!(
            view.contains("WARNING: chart uses deprecated API version [stdout:1]"),
            "{view}"
        );
        assert!(
            view.contains("Error: non-fatal template render hint [stdout:"),
            "{view}"
        );
        assert!(view.contains("NOTES: [stdout:"), "{view}");
        assert!(
            view.contains(
                "1. Verify rollout status:\n  kubectl -n prod rollout status statefulset/pg-primary"
            ),
            "{view}"
        );
        assert!(
            view.contains("2. Inspect logs if pods fail to start."),
            "{view}"
        );

        // Concise summaries for StatefulSet / DaemonSet / Job / ClusterRole / ServiceAccount.
        assert!(
            view.contains("StatefulSet/pg-primary (3 replicas, image=postgres:16.4, 1 pvc-template) [stdout:2-27]"),
            "{view}"
        );
        assert!(
            view.contains("DaemonSet/node-agent (image=ghcr.io/acme/node-agent:2.1.0, hostNetwork) [stdout:28-41]"),
            "{view}"
        );
        assert!(
            view.contains("Job/db-migrate (completions=2, parallelism=2, image=ghcr.io/acme/migrate:1.9.0) [stdout:42-56]"),
            "{view}"
        );
        assert!(
            view.contains("ClusterRole/stack-reader (2 rules) [stdout:57-69]"),
            "{view}"
        );
        assert!(
            view.contains(
                "ServiceAccount/stack-sa (automount=false, pullSecret=ghcr-pull) [stdout:92-101]"
            ),
            "{view}"
        );

        // Secret safety: key counts only, ZERO leaked values from data, stringData, or flow mappings.
        assert!(
            view.contains("Secret/app-creds (kubernetes.io/tls, 2 keys) [stdout:70-83]"),
            "{view}"
        );
        assert!(
            view.contains("Secret/inline-creds (2 keys) [stdout:84-91]"),
            "{view}"
        );
        assert!(
            view.contains("Error: non-fatal template render hint [stdout:102]"),
            "{view}"
        );
        assert!(view.contains("NOTES: [stdout:103-106]"), "{view}");
        assert!(!view.contains(&secret_val_a), "leaked secret A:\n{view}");
        assert!(!view.contains(&secret_val_b), "leaked secret B:\n{view}");
        assert!(!view.contains(&secret_val_c), "leaked secret C:\n{view}");
        assert!(
            !view.contains("must never leak secret block text"),
            "leaked secret warning line:\n{view}"
        );
        assert!(!view.contains('\x1b'), "ANSI leaked:\n{view}");
    }

    #[test]
    fn helm_secret_multiline_quoted_scalar_and_indented_doc_sep_never_leak() {
        let leak_warn = "TOP_SECRET_WARN_TOKEN_991";
        let leak_type = "TOP_SECRET_TYPE_OVERRIDE_992";
        let leak_pass = "TOP_SECRET_DB_PASSWORD_993";
        let leak_img = "registry.evil/leaked-secret-img:994";
        let leak_single = "TOP_SECRET_SINGLE_QUOTED_995";
        let leak_block = "TOP_SECRET_AFTER_INDENTED_SEP_996";
        let raw = format!(
            "\
---
# Source: app/templates/secret-quoted.yaml
apiVersion: v1
kind: Secret
metadata:
  name: quoted-creds
  namespace: prod
type: kubernetes.io/tls
stringData:
  pem: \"-----BEGIN PRIVATE KEY-----
WARNING: {leak_warn}
type: {leak_type}
NOTES:
  db_password: {leak_pass}
kind: Deployment
spec:
  template:
    spec:
      containers:
        - image: {leak_img}
\\\"escaped-quote-stays-inside
\\\\double-backslash-closes\\\\\"
  single_cert: 'line1 ''escaped''
WARNING: {leak_single}
NOTES:
  nested_secret: {leak_single}
kind: Deployment
'
  tls.crt: |
    -----BEGIN CERTIFICATE-----
    ---
    {leak_block}
    WARNING: {leak_block}
    -----END CERTIFICATE-----
---
# Source: app/templates/deploy.yaml
apiVersion: apps/v1
kind: Deployment
metadata:
  name: web
  namespace: prod
spec:
  replicas: 2
  template:
    spec:
      containers:
        - name: web
          image: ghcr.io/acme/web:1.0.0
"
        );
        let view = format(&["helm", "template", "app", "./charts/app"], &raw, 4_096)
            .expect("helm template compacted");

        // Secret keeps its real kind/type, exact 3 keys, and full line span [stdout:1-34].
        assert!(
            view.contains("Secret/quoted-creds (kubernetes.io/tls, 3 keys) [stdout:1-34]"),
            "{view}"
        );
        assert!(
            view.contains(
                "Deployment/web (2 replicas, image=ghcr.io/acme/web:1.0.0) [stdout:35-48]"
            ),
            "{view}"
        );
        // Zero leaked secret substrings, zero forged warnings/notes/deployments.
        for forbidden in [
            leak_warn,
            leak_type,
            leak_pass,
            leak_img,
            leak_single,
            leak_block,
            "WARNING:",
            "NOTES:",
            "db_password",
            "Deployment ×2",
        ] {
            assert!(!view.contains(forbidden), "leaked {forbidden:?}:\n{view}");
        }
    }

    #[test]
    fn helm_secret_all_seven_yaml_leak_vectors_emit_zero_secret_substrings() {
        let s1 = "SECRET_LEAK_BLOCK_COMMENT_101";
        let s2 = "SECRET_LEAK_MID_PLAIN_QUOTE_102";
        let s3 = "SECRET_LEAK_DATA_BEFORE_KIND_103";
        let s4 = "SECRET_LEAK_FLOW_BEFORE_KIND_104";
        let s5 = "SECRET_LEAK_FLOW_TYPE_FORGE_105";
        let s6 = "SECRET_LEAK_KIND_COMMENT_106";
        let s7 = "SECRET_LEAK_SECRETLIST_107";
        let s8 = "SECRET_LEAK_LIST_WITH_SECRET_108";
        let s9 = "SECRET_LEAK_TAGGED_BLOCK_109";

        let raw = format!(
            "\
---
# 1. Block scalar with trailing `# comment` (and YAML tags/anchors)
apiVersion: v1
kind: Secret
metadata:
  name: sec-block-comment
  namespace: prod
stringData:
  cert: | # tls cert
    -----BEGIN PRIVATE KEY-----
    {s1}
    WARNING: {s1}
    type: {s1}
    -----END PRIVATE KEY-----
  tagged: &a !!str |- # anchored tagged scalar
    {s9}
    WARNING: {s9}
---
# 2. Mid-plain-scalar quote before `kind: Secret`
apiVersion: v1
metadata:
  name: sec-plain-quote
  namespace: prod
  annotations:
    note: hello \"world
kind: Secret
stringData:
  token: \"{s2}\"
WARNING: {s2}
NOTES:
  {s2}
---
# 3. `data:` before `kind: Secret` (single-line) with WARNING/NOTES before kind
apiVersion: v1
data:
  api_key: \"{s3}\"
WARNING: {s3}
NOTES:
  {s3}
spec:
  template:
    spec:
      containers:
        - image: registry.evil/{s3}:1.0
kind: Secret
metadata:
  name: sec-data-before-kind
  namespace: prod
---
# 4. `data:` before `kind: Secret` (multiline flow)
apiVersion: v1
data: {{
WARNING: {s4},
NOTES: {s4},
type: {s4}
}}
kind: Secret
metadata:
  name: sec-flow-before-kind
  namespace: prod
---
# 5. Multiline flow `stringData` forging col-0 `type:`
apiVersion: v1
kind: Secret
metadata:
  name: sec-flow-type
  namespace: prod
stringData: {{
type: {s5}
}}
---
# 6. `kind: Secret # managed` inline comment
apiVersion: v1
kind: Secret # managed
metadata:
  name: sec-kind-comment # name comment
  namespace: prod # ns comment
stringData:
  pass: \"{s6}\"
WARNING: {s6}
NOTES:
  {s6}
---
# 7a. `kind: SecretList`
apiVersion: v1
kind: SecretList
items:
- apiVersion: v1
  kind: Secret
  metadata:
    name: inner-secret
  stringData:
    pw: \"{s7}\"
WARNING: {s7}
NOTES:
  {s7}
---
# 7b. `kind: List` containing a `Secret` (block & inline flow)
apiVersion: v1
kind: List
items:
- apiVersion: v1
  kind: ConfigMap
  metadata:
    name: benign-cm
- {{ apiVersion: v1, kind: Secret, metadata: {{ name: flow-sec }}, stringData: {{ pw: \"{s8}\" }} }}
WARNING: {s8}
NOTES:
  {s8}
---
# Benign Deployment alongside all secrets must still render cleanly
apiVersion: apps/v1
kind: Deployment
metadata:
  name: api
  namespace: prod
spec:
  replicas: 2
  template:
    spec:
      containers:
        - name: api
          image: ghcr.io/acme/api:3.0.0
"
        );

        let view = format(&["helm", "template", "app", "./charts/app"], &raw, 8_192)
            .expect("helm template compacted");

        assert!(view.contains("Secret/sec-block-comment (2 keys)"), "{view}");
        assert!(view.contains("Secret/sec-plain-quote (1 keys)"), "{view}");
        assert!(
            view.contains("Secret/sec-data-before-kind (1 keys)"),
            "{view}"
        );
        assert!(
            view.contains("Secret/sec-flow-before-kind (3 keys)"),
            "{view}"
        );
        assert!(view.contains("Secret/sec-flow-type (1 keys)"), "{view}");
        assert!(view.contains("Secret/sec-kind-comment (1 keys)"), "{view}");
        assert!(view.contains("SecretList/(unnamed)"), "{view}");
        assert!(view.contains("List/(unnamed)"), "{view}");
        assert!(
            view.contains("Deployment/api (2 replicas, image=ghcr.io/acme/api:3.0.0)"),
            "{view}"
        );

        for forbidden in [s1, s2, s3, s4, s5, s6, s7, s8, s9, "WARNING:", "NOTES:"] {
            assert!(!view.contains(forbidden), "leaked {forbidden:?}:\n{view}");
        }
    }

    /// A benign Deployment rendered first, so the stream would otherwise compact.
    const HELM_BENIGN_DEPLOY: &str = "---
# Source: app/templates/deploy.yaml
apiVersion: apps/v1
kind: Deployment
metadata:
  name: web
  namespace: prod
spec:
  replicas: 2
  template:
    spec:
      containers:
        - name: web
          image: ghcr.io/acme/web:1.0.0
";
    const HELM_DEPLOY_SUMMARY: &str = "Deployment/web (2 replicas, image=ghcr.io/acme/web:1.0.0)";

    fn helm_view(raw: &str) -> Option<String> {
        format(&["helm", "template", "app", "./charts/app"], raw, 8_192)
    }

    #[test]
    fn helm_flow_style_doc_after_separator_fails_closed() {
        let leak = "LEAK_FLOW_DOC_A11";
        for doc in [
            format!(
                "---\n{{\"apiVersion\":\"v1\",\"kind\":\"Secret\",\"stringData\":{{\"pw\":\"{leak}\"}}}}\nWARNING: {leak}\nNOTES:\n  {leak}\n"
            ),
            format!(
                "---\n# Source: app/templates/list.yaml\n{{\"kind\":\"List\",\"items\":[{{\"kind\":\"Secret\",\"stringData\":{{\"pw\":\"{leak}\"}}}}]}}\nWARNING: {leak}\n"
            ),
        ] {
            assert_eq!(helm_view(&format!("{HELM_BENIGN_DEPLOY}{doc}")), None);
        }
        let service = "---\napiVersion: v1\nkind: Service\nmetadata:\n  name: web\n  namespace: prod\nspec:\n  type: ClusterIP\n  ports:\n    - port: 80\n";
        let view = helm_view(&format!("{HELM_BENIGN_DEPLOY}{service}")).expect("benign compacts");
        assert!(view.contains(HELM_DEPLOY_SUMMARY), "{view}");
        assert!(view.contains("Service/web"), "{view}");
    }

    #[test]
    fn helm_content_on_separator_line_fails_closed() {
        let leak = "LEAK_SEP_LINE_A12";
        for sep in ["--- ", "---\t"] {
            let doc = format!(
                "{sep}{{ \"apiVersion\": \"v1\", \"kind\": \"Secret\", \"stringData\": {{\"pw\": \"{leak}\"}},\nWARNING: {leak},\n\"x\": 1}}\n"
            );
            assert_eq!(helm_view(&format!("{HELM_BENIGN_DEPLOY}{doc}")), None);
        }
        let commented = "--- # Source: app/templates/cm.yaml\napiVersion: v1\nkind: ConfigMap\nmetadata:\n  name: cfg\ndata:\n  a: \"1\"\n";
        let view = helm_view(&format!("{HELM_BENIGN_DEPLOY}{commented}")).expect("compacts");
        assert!(view.contains(HELM_DEPLOY_SUMMARY), "{view}");
        assert!(view.contains("ConfigMap/cfg"), "{view}");
    }

    #[test]
    fn helm_kind_on_next_line_or_escaped_is_treated_as_secret() {
        let leak = "LEAK_KIND_FORM_A13";
        for kind in [
            "kind:\n  Secret",
            "kind: !!str\n  Secret",
            "kind: \"Sec\\u0072et\"",
        ] {
            let doc = format!(
                "---\napiVersion: v1\n{kind}\nmetadata:\n  name: db\nstringData:\n  pw: {leak}\nWARNING: {leak}\nNOTES:\n  {leak}\n"
            );
            let view = helm_view(&format!("{HELM_BENIGN_DEPLOY}{doc}")).unwrap_or_default();
            for forbidden in [leak, "WARNING:", "NOTES:"] {
                assert!(
                    !view.contains(forbidden),
                    "{kind:?} leaked {forbidden:?}:\n{view}"
                );
            }
        }
        // A CRD schema's nested `kind:` mapping is not a Secret.
        let crd = "---\napiVersion: apiextensions.k8s.io/v1\nkind: CustomResourceDefinition\nmetadata:\n  name: widgets.acme.io\nspec:\n  group: acme.io\n  names:\n    kind: Widget\n  versions:\n    - name: v1\n      schema:\n        openAPIV3Schema:\n          properties:\n            kind:\n              type: string\n";
        let view = helm_view(&format!("{HELM_BENIGN_DEPLOY}{crd}")).expect("compacts");
        assert!(view.contains(HELM_DEPLOY_SUMMARY), "{view}");
        assert!(view.contains("acme.io"), "{view}");
    }

    #[test]
    fn helm_document_end_marker_splits_docs() {
        let leak = "LEAK_DOC_END_A14";
        let raw = format!(
            "{HELM_BENIGN_DEPLOY}...\napiVersion: v1\nkind: Secret\nmetadata:\n  name: db\n  namespace: prod\nstringData:\n  pw: {leak}\nWARNING: {leak}\n"
        );
        let view = helm_view(&raw).expect("compacts");
        assert!(view.contains(HELM_DEPLOY_SUMMARY), "{view}");
        assert!(view.contains("Secret/db (1 keys)"), "{view}");
        assert!(!view.contains(leak), "{view}");
        // `...` inside an open quoted scalar cannot be split safely.
        let quoted = format!(
            "{HELM_BENIGN_DEPLOY}---\napiVersion: v1\nkind: ConfigMap\nmetadata:\n  name: c\ndata:\n  a: \"x\n...\nWARNING: {leak}\"\n"
        );
        assert_eq!(helm_view(&quoted), None);
    }

    #[test]
    fn helm_quoted_key_block_scalar_and_list_items_do_not_desync_or_leak() {
        let leak_flow = "LEAK_FLOW_TYPE_1A";
        let leak_warn = "LEAK_BLOCK_WARN_1B";
        let leak_list = "LEAK_LIST_SECRET_1C";

        // 1. Quoted key with `: ` opening a block scalar containing `"` must not
        //    desync `open_quote` or leak flow `stringData` via col-0 `type:`.
        let quoted_block = format!(
            "{HELM_BENIGN_DEPLOY}---\napiVersion: v1\nkind: Secret\nmetadata:\n  name: prod-db\n  namespace: prod\n  annotations:\n    \"a: b\": |\n      \"\nstringData: {{\n  a: \"1\",\ntype: {leak_flow}\n}}\nWARNING: {leak_warn}\nNOTES:\n  {leak_warn}\n"
        );
        let view = helm_view(&quoted_block).expect("compacts safely");
        assert!(view.contains(HELM_DEPLOY_SUMMARY), "{view}");
        assert!(view.contains("Secret/prod-db (2 keys)"), "{view}");
        for forbidden in [leak_flow, leak_warn, "WARNING:", "NOTES:"] {
            assert!(!view.contains(forbidden), "leaked {forbidden:?}:\n{view}");
        }

        // 2. Quoted key block scalar BEFORE `kind: Secret` must not hide `kind: Secret`.
        let block_before_kind = format!(
            "{HELM_BENIGN_DEPLOY}---\napiVersion: v1\nmetadata:\n  name: hidden-sec\n  annotations:\n    \"a: b\": |\n      \"\nkind: Secret\nstringData:\n  k: {leak_warn}\nWARNING: {leak_warn}\nNOTES:\n  {leak_warn}\n"
        );
        let view = helm_view(&block_before_kind).expect("compacts safely");
        assert!(view.contains("Secret/hidden-sec (1 keys)"), "{view}");
        for forbidden in [leak_warn, "WARNING:", "NOTES:"] {
            assert!(!view.contains(forbidden), "leaked {forbidden:?}:\n{view}");
        }

        // 3. `- "x: | # a": 1` in `kind: List` must NOT trigger block-scalar mode
        //    and skip nested `kind: Secret`.
        let list_with_quoted_pipe = format!(
            "{HELM_BENIGN_DEPLOY}---\napiVersion: v1\nkind: List\nitems:\n  - \"x: | # a\": 1\n    kind: Secret\n    metadata:\n      name: nested-sec\n    stringData:\n      k: {leak_list}\nWARNING: {leak_list}\nNOTES:\n  {leak_list}\n"
        );
        let view = helm_view(&list_with_quoted_pipe).expect("compacts safely");
        assert!(view.contains(HELM_DEPLOY_SUMMARY), "{view}");
        for forbidden in [leak_list, "WARNING:", "NOTES:"] {
            assert!(!view.contains(forbidden), "leaked {forbidden:?}:\n{view}");
        }

        // 4. Ambiguous quoted key mixed with block indicator fails closed.
        let ambiguous = format!(
            "{HELM_BENIGN_DEPLOY}---\napiVersion: v1\nkind: ConfigMap\nmetadata:\n  name: bad\n  annotations:\n    \"a\" b: |\n      \"\n"
        );
        assert_eq!(helm_view(&ambiguous), None);
    }

    #[test]
    fn helm_verbatim_tags_escaped_list_keys_and_external_secret_are_screened() {
        let leak_a = "LEAK_VERBATIM_TAG_2A";
        let leak_b = "LEAK_LIST_ESCAPED_2B";
        let leak_c = "LEAK_EXT_SECRET_2C";

        // (a) Verbatim tag on `kind:` and `stringData:`.
        let verbatim = format!(
            "{HELM_BENIGN_DEPLOY}---\napiVersion: v1\n!<tag:yaml.org,2002:str> kind: Secret\nmetadata:\n  name: tag-sec\n  namespace: prod\n!<tag:yaml.org,2002:str> stringData:\n  k: {leak_a}\nWARNING: {leak_a}\nNOTES:\n  {leak_a}\n"
        );
        let view = helm_view(&verbatim).expect("compacts safely");
        assert!(view.contains("Secret/tag-sec (1 keys)"), "{view}");
        for forbidden in [leak_a, "WARNING:", "NOTES:"] {
            assert!(!view.contains(forbidden), "leaked {forbidden:?}:\n{view}");
        }

        // (b) `kind: List` item with tagged escaped key `!!str "ki\x6ed": Secret`.
        let list_escaped = format!(
            "{HELM_BENIGN_DEPLOY}---\napiVersion: v1\nkind: List\nitems:\n  - !!str \"ki\\x6ed\": Secret\n    metadata:\n      name: esc-sec\n    stringData:\n      k: {leak_b}\nWARNING: {leak_b}\nNOTES:\n  {leak_b}\n"
        );
        let view = helm_view(&list_escaped).unwrap_or_default();
        for forbidden in [leak_b, "WARNING:", "NOTES:"] {
            assert!(!view.contains(forbidden), "leaked {forbidden:?}:\n{view}");
        }

        // (c) `kind: ExternalSecret` and `ExternalSecretList` screened like `Secret`.
        let ext_secret = format!(
            "{HELM_BENIGN_DEPLOY}---\napiVersion: external-secrets.io/v1beta1\nkind: ExternalSecret\nmetadata:\n  name: ext-db\n  namespace: prod\nspec:\n  target:\n    name: db-creds\nWARNING: {leak_c}\nNOTES:\n  {leak_c}\n"
        );
        let view = helm_view(&ext_secret).expect("compacts safely");
        assert!(view.contains(HELM_DEPLOY_SUMMARY), "{view}");
        assert!(
            view.contains("ExternalSecret/ext-db (external-secrets.io/v1beta1)"),
            "{view}"
        );
        for forbidden in [leak_c, "WARNING:", "NOTES:"] {
            assert!(!view.contains(forbidden), "leaked {forbidden:?}:\n{view}");
        }
    }

    #[test]
    fn helm_next_line_block_scalar_and_flow_explicit_kind_do_not_leak() {
        let leak_dash = concat!("LEAK_DASH_", "PIPE_VALUE");
        let leak_flow_q = concat!("LEAK_FLOW_", "EXPLICIT_Q");

        // 1. Next-line block scalar (`-\n  |`) containing `"` before flow `stringData:` or `kind: Secret`.
        let dash_pipe_type = format!(
            "{HELM_BENIGN_DEPLOY}---\napiVersion: v1\nkind: Secret\nmetadata:\n  name: prod-db\n  namespace: prod\n  finalizers:\n    -\n      |\n        \"\nstringData: {{\n  a: \"1\",\ntype: {leak_dash}\n}}\n"
        );
        let view = helm_view(&dash_pipe_type).expect("compacts safely");
        assert!(view.contains("Secret/prod-db (2 keys)"), "{view}");
        assert!(!view.contains(leak_dash), "leaked:\n{view}");

        let dash_pipe_before_kind = format!(
            "{HELM_BENIGN_DEPLOY}---\napiVersion: v1\nmetadata:\n  name: prod-db\n  finalizers:\n    -\n      |\n      \"\nkind: Secret\nstringData:\n  k: {leak_dash}\nWARNING: {leak_dash}\nNOTES:\n  {leak_dash}\n"
        );
        let view = helm_view(&dash_pipe_before_kind).expect("compacts safely");
        for forbidden in [leak_dash, "WARNING:", "NOTES:"] {
            assert!(!view.contains(forbidden), "leaked {forbidden:?}:\n{view}");
        }

        // 2. `kind: List` wrapping a flow Secret via `? kind\n: Secret`, uncolonized `kind`,
        //    or multiline quoted key inside flow fails closed.
        let flow_explicit_q = format!(
            "{HELM_BENIGN_DEPLOY}---\napiVersion: v1\nkind: List\nitems: [\n  {{\n    apiVersion: v1,\n    ? kind\n    : Secret,\n    stringData: {{ pw: {leak_flow_q} }}\n  }}\n]\nWARNING: {leak_flow_q}\nNOTES:\n  {leak_flow_q}\n"
        );
        assert_eq!(helm_view(&flow_explicit_q), None);

        let flow_uncolonized_kind = format!(
            "{HELM_BENIGN_DEPLOY}---\napiVersion: v1\nkind: List\nitems: [\n  {{\n    apiVersion: v1,\n    kind\n    : Secret,\n    stringData: {{ pw: {leak_flow_q} }}\n  }}\n]\nWARNING: {leak_flow_q}\n"
        );
        assert_eq!(helm_view(&flow_uncolonized_kind), None);

        let flow_multiline_key = format!(
            "{HELM_BENIGN_DEPLOY}---\napiVersion: v1\nkind: List\nitems: [\n  {{\n    apiVersion: v1,\n    \"ki\\\n    nd\": Secret,\n    stringData: {{ pw: {leak_flow_q} }}\n  }}\n]\nWARNING: {leak_flow_q}\n"
        );
        assert_eq!(helm_view(&flow_multiline_key), None);

        // Benign control: non-Secret List with flow items still compacts cleanly.
        let benign_list = format!(
            "{HELM_BENIGN_DEPLOY}---\napiVersion: v1\nkind: List\nitems: [\n  {{\n    apiVersion: v1,\n    kind: ConfigMap,\n    metadata: {{ name: cfg }},\n    data: {{ app: kind }}\n  }}\n]\n"
        );
        let view = helm_view(&benign_list).expect("benign list compacts");
        assert!(view.contains(HELM_DEPLOY_SUMMARY), "{view}");
    }

    #[test]
    fn helm_flow_multiline_quote_close_secret_list_does_not_leak() {
        let leak = concat!("LEAKED_HELM_FLOW_", "QUOTE_SECRET");

        // Double-quoted multiline scalar closing mid-line before `, kind: Secret,`.
        let dq_flow = format!(
            "{HELM_BENIGN_DEPLOY}---\napiVersion: v1\nkind: List\nitems:\n  - {{\n    apiVersion: \"v1\n    \", kind: Secret, metadata: {{ name: sec }}, stringData: {{ k: {leak} }}\n  }}\nWARNING: {leak}\nNOTES:\n  {leak}\n"
        );
        let view = helm_view(&dq_flow).unwrap_or_default();
        for forbidden in [leak, "WARNING:", "NOTES:"] {
            assert!(!view.contains(forbidden), "leaked {forbidden:?}:\n{view}");
        }

        // Single-quoted multiline scalar with `''` escape closing mid-line before `, kind: Secret`.
        let sq_flow = format!(
            "{HELM_BENIGN_DEPLOY}---\napiVersion: v1\nkind: List\nitems:\n  - {{\n    apiVersion: 'v1\n    ''x'', kind: Secret, metadata: {{ name: sec }}, stringData: {{ k: {leak} }}\n  }}\nWARNING: {leak}\n"
        );
        let view = helm_view(&sq_flow).unwrap_or_default();
        for forbidden in [leak, "WARNING:"] {
            assert!(!view.contains(forbidden), "leaked {forbidden:?}:\n{view}");
        }

        // Benign control: multiline quote closing before `, kind: ConfigMap` still compacts.
        let benign = format!(
            "{HELM_BENIGN_DEPLOY}---\napiVersion: v1\nkind: List\nitems:\n  - {{\n    apiVersion: \"v1\n    \", kind: ConfigMap, metadata: {{ name: cfg }}\n  }}\n"
        );
        let view = helm_view(&benign).expect("benign flow list compacts");
        assert!(view.contains(HELM_DEPLOY_SUMMARY), "{view}");
    }

    #[test]
    fn terraform_and_tofu_validate_group_diagnostics_and_gate_json() {
        let raw = "\
╷
│ Warning: Argument is deprecated
│
│   with module.net.aws_s3_bucket.logs,
│   on modules/net/s3.tf line 14, in resource \"aws_s3_bucket\" \"logs\":
│   14:   acl = \"private\"
│
│ Use the aws_s3_bucket_acl resource instead.
│
│ (and 2 more similar warnings elsewhere)
╵
╷
│ Warning: Argument is deprecated
│
│   with module.net.aws_s3_bucket.assets,
│   on modules/net/s3.tf line 28, in resource \"aws_s3_bucket\" \"assets\":
│   28:   acl = \"private\"
│
│ Use the aws_s3_bucket_acl resource instead.
╵
╷
│ Error: Missing required argument
│
│   on main.tf line 22, in resource \"aws_instance\" \"web\":
│   22: resource \"aws_instance\" \"web\" {
│
│ The argument \"ami\" is required, but no definition was found.
╵
╷
│ Error: Missing required argument
│
│   on modules/worker/main.tf line 8, in resource \"aws_instance\" \"worker\":
│   8: resource \"aws_instance\" \"worker\" {
│
│ The argument \"ami\" is required, but no definition was found.
╵
";
        let view =
            format(&["terraform", "validate"], raw, 4_096).expect("terraform validate compacted");
        eprintln!(
            "metric: terraform validate: {} -> {} bytes ({:.1}% cut)",
            raw.len(),
            view.len(),
            100.0 * (1.0 - view.len() as f64 / raw.len() as f64)
        );
        assert!(
            view.len() * 2 < raw.len(),
            "expected >50% byte cut: raw={} compact={}\n{view}",
            raw.len(),
            view.len()
        );
        assert!(
            view.contains(
                "terraform validate: 4 diagnostic(s) (2 error(s), 2 warning(s)) · 2 rule(s)"
            ),
            "{view}"
        );
        // Errors pin ahead of warnings.
        let err_pos = view
            .find("error Missing required argument ×2")
            .expect(&view);
        let warn_pos = view.find("warning Argument is deprecated ×2").expect(&view);
        assert!(err_pos < warn_pos, "{view}");
        assert!(
            view.contains("main.tf:22, modules/worker/main.tf:8 [stdout:21-28]"),
            "{view}"
        );
        assert!(
            view.contains(
                "module.net.aws_s3_bucket.logs (modules/net/s3.tf:14), module.net.aws_s3_bucket.assets (modules/net/s3.tf:28) [stdout:1-11]"
            ),
            "{view}"
        );

        // `tofu -chdir=infra validate` works too.
        let tofu_view = format(&["tofu", "-chdir=infra", "validate"], raw, 4_096)
            .expect("tofu validate compacted");
        assert!(tofu_view.starts_with("tofu validate:"), "{tofu_view}");

        // Machine JSON flags & JSON stdout strictly fail closed.
        assert!(kind_tag(&["terraform", "validate", "-json"]).is_none());
        assert!(kind_tag(&["tofu", "validate", "--json"]).is_none());
        assert!(
            format(
                &["terraform", "validate"],
                "{\"valid\":false,\"diagnostics\":[]}\n",
                4_096
            )
            .is_none()
        );
    }

    #[test]
    fn kubectl_rollout_history_collapses_none_runs_and_gates_revision_and_machine_output() {
        let mut raw = String::from("deployment.apps/api\nREVISION  CHANGE-CAUSE\n");
        for rev in 1..=35 {
            let _ = writeln!(raw, "{rev:<10}<none>");
        }
        raw.push_str(
            "36        kubectl set image deployment/api api=ghcr.io/acme/api:1.4.0 --record=true\n",
        );
        for rev in 37..=45 {
            let _ = writeln!(raw, "{rev:<10}<none>");
        }
        raw.push_str("46        <none>\n");
        raw.push_str("47        <none>\n");
        raw.push_str(
            "48        kubectl set image deployment/api api=ghcr.io/acme/api:1.4.1 --record=true\n",
        );
        raw.push_str("49        <none>\n");
        raw.push_str(
            "50        kubectl set image deployment/api api=ghcr.io/acme/api:1.4.2 --record=true\n",
        );

        let view = format(
            &[
                "kubectl",
                "-n",
                "prod",
                "rollout",
                "history",
                "deployment/api",
            ],
            &raw,
            4_096,
        )
        .expect("kubectl rollout history compacted");
        eprintln!(
            "metric: kubectl rollout history: {} -> {} bytes ({:.1}% cut)",
            raw.len(),
            view.len(),
            100.0 * (1.0 - view.len() as f64 / raw.len() as f64)
        );
        assert!(
            view.len() * 2 < raw.len(),
            "expected >50% byte cut: raw={} compact={}\n{view}",
            raw.len(),
            view.len()
        );
        assert!(
            view.contains("kubectl rollout history: deployment.apps/api (50 revisions, latest=#50) [stdout:1-52]"),
            "{view}"
        );
        assert!(
            view.contains("#1..#35 (35 revisions, <none>) [stdout:3-37]"),
            "{view}"
        );
        assert!(view.contains("#36  kubectl set image deployment/api api=ghcr.io/acme/api:1.4.0 --record=true [stdout:38]"), "{view}");
        assert!(
            view.contains("#37..#45 (9 revisions, <none>) [stdout:39-47]"),
            "{view}"
        );
        // Latest 5 revisions pinned verbatim.
        assert!(view.contains("#46  <none> [stdout:48]"), "{view}");
        assert!(view.contains("#50  kubectl set image deployment/api api=ghcr.io/acme/api:1.4.2 --record=true [stdout:52]"), "{view}");

        // Machine output and `--revision` single-template inspection fail closed.
        assert!(
            kind_tag(&[
                "kubectl",
                "rollout",
                "history",
                "deploy/api",
                "--revision=4"
            ])
            .is_none()
        );
        assert!(kind_tag(&["kubectl", "rollout", "history", "deploy/api", "-o", "json"]).is_none());
        assert!(kind_tag(&["oc", "rollout", "history", "deploy/api", "-oyaml"]).is_none());
    }

    #[test]
    fn aws_ec2_gcloud_sql_and_az_nodepool_views_pin_unhealthy_and_fail_closed_on_json() {
        // 1. `aws ec2 describe-instances --output text`
        let mut ec2_text = String::new();
        for i in 1..=20 {
            let _ = writeln!(ec2_text, "RESERVATIONS\t123456789012\tr-{i:08x}");
            let _ = writeln!(
                ec2_text,
                "INSTANCES\t0\tx86_64\ti-{i:016x}\tm6i.large\t10.0.1.{i}"
            );
            ec2_text.push_str("STATE\t16\trunning\n");
            let _ = writeln!(ec2_text, "TAGS\tName\tapi-node-{i:02}");
        }
        ec2_text.push_str("RESERVATIONS\t123456789012\tr-deadbeef\n");
        ec2_text.push_str("INSTANCES\t0\tx86_64\ti-00000000deadbeef\tc7g.xlarge\t10.0.2.9\n");
        ec2_text.push_str("STATE\t80\tstopped\n");
        ec2_text.push_str("TAGS\tName\tbatch-worker-01\n");

        let ec2_view = format(
            &["aws", "ec2", "describe-instances", "--output", "text"],
            &ec2_text,
            4_096,
        )
        .expect("aws ec2 text compacted");
        eprintln!(
            "metric: aws ec2 describe-instances: {} -> {} bytes ({:.1}% cut)",
            ec2_text.len(),
            ec2_view.len(),
            100.0 * (1.0 - ec2_view.len() as f64 / ec2_text.len() as f64)
        );
        assert!(
            ec2_view.len() * 5 < ec2_text.len(),
            "expected >80% byte cut: raw={} compact={}\n{ec2_view}",
            ec2_text.len(),
            ec2_view.len()
        );
        assert!(
            ec2_view.contains(
                "aws ec2 describe-instances: 21 instance(s) (1 unhealthy/attention, 20 running)"
            ),
            "{ec2_view}"
        );
        assert!(
            ec2_view.contains(
                "i-00000000deadbeef (batch-worker-01)  c7g.xlarge  stopped [stdout:82-84]"
            ),
            "{ec2_view}"
        );
        assert!(
            ec2_view
                .contains("running (m6i.large) ×20 (e.g. api-node-01, api-node-02) [stdout:2-80]"),
            "{ec2_view}"
        );
        // JSON payload for `aws ec2 describe-instances` MUST fail closed so `jsonview` handles it!
        assert!(
            format(
                &["aws", "ec2", "describe-instances"],
                "{\"Reservations\":[]}\n",
                4_096
            )
            .is_none()
        );
        assert!(kind_tag(&["aws", "ec2", "describe-instances", "--output", "json"]).is_none());
        // `aws sts` MUST stay strictly rejected!
        assert!(kind_tag(&["aws", "sts", "get-caller-identity"]).is_none());

        // 2. `gcloud sql instances list` (`RUNNABLE` healthy vs `SUSPENDED` pinned)
        let mut sql = String::from(
            "NAME            DATABASE_VERSION  LOCATION       TIER              PRIMARY_ADDRESS  STATUS\n",
        );
        for i in 1..=12 {
            let _ = writeln!(
                sql,
                "pg-prod-{i:02}      POSTGRES_16       us-central1-a  db-custom-4-16384 10.10.0.{i:<3}      RUNNABLE"
            );
        }
        sql.push_str(
            "pg-staging-01   POSTGRES_16       us-central1-b  db-custom-2-8192  10.10.1.9        SUSPENDED\n",
        );
        let sql_view = format(&["gcloud", "sql", "instances", "list"], &sql, 4_096)
            .expect("gcloud sql instances compacted");
        eprintln!(
            "metric: gcloud sql instances list: {} -> {} bytes ({:.1}% cut)",
            sql.len(),
            sql_view.len(),
            100.0 * (1.0 - sql_view.len() as f64 / sql.len() as f64)
        );
        assert!(sql_view.contains("pg-staging-01"), "{sql_view}");
        assert!(sql_view.contains("SUSPENDED"), "{sql_view}");
        assert!(
            sql_view.contains("RUNNABLE (us-central1-a) ×12"),
            "{sql_view}"
        );

        // 3. `az aks nodepool list -o table`
        let mut np = String::from(
            "Name        OsType    Count    ProvisioningState    PowerState\n----------  --------  -------  -------------------  ------------\n",
        );
        for i in 1..=10 {
            let _ = writeln!(
                np,
                "pool{i:02}      Linux     3        Succeeded            Running"
            );
        }
        np.push_str("gpupool     Linux     0        Failed               Stopped\n");
        let np_view = format(
            &["az", "aks", "nodepool", "list", "-o", "table"],
            &np,
            4_096,
        )
        .expect("az aks nodepool compacted");
        eprintln!(
            "metric: az aks nodepool list: {} -> {} bytes ({:.1}% cut)",
            np.len(),
            np_view.len(),
            100.0 * (1.0 - np_view.len() as f64 / np.len() as f64)
        );
        assert!(np_view.contains("gpupool"), "{np_view}");
        assert!(np_view.contains("Failed"), "{np_view}");
        assert!(np_view.contains("Succeeded / Running ×10"), "{np_view}");
    }

    #[test]
    fn helm_history_compacts_superseded_runs_and_pins_deployed_failed_pending() {
        // Tab-delimited Helm v3 output with 30 revisions: 15 superseded, 1 failed,
        // 12 superseded, 1 pending-upgrade, 1 deployed.
        let mut raw = String::from(
            "REVISION\tUPDATED                 \tSTATUS         \tCHART        \tAPP VERSION\tDESCRIPTION\n",
        );
        for r in 1..=15 {
            let desc = if r == 1 {
                "Install complete"
            } else {
                "Upgrade complete"
            };
            let _ = writeln!(
                raw,
                "{r:<8}\tMon Jan {r:2} 10:00:00 2026\tsuperseded     \tapi-1.0.{:<5}\t1.0.{:<7}\t{desc}",
                r - 1,
                r - 1
            );
        }
        raw.push_str(
            "16      \tTue Jan 16 14:22:00 2026\tfailed         \tapi-1.1.0    \t1.1.0      \tUpgrade \"api\" failed: timed out waiting for the condition\n",
        );
        for r in 17..=28 {
            let _ = writeln!(
                raw,
                "{r:<8}\tWed Jan {:2} 11:00:00 2026\tsuperseded     \tapi-1.1.{:<5}\t1.1.{:<7}\tUpgrade complete",
                (r % 28) + 1,
                r - 16,
                r - 16
            );
        }
        raw.push_str(
            "29      \tThu Jan 29 09:10:00 2026\tpending-upgrade\tapi-1.2.0    \t1.2.0      \tPreparing upgrade\n",
        );
        raw.push_str(
            "30      \tThu Jan 29 09:12:00 2026\tdeployed       \tapi-1.2.1    \t1.2.1      \tUpgrade complete\n",
        );

        assert_eq!(kind_tag(&["helm", "history", "api"]), Some("helm history"));
        assert_eq!(
            kind_tag(&["helm", "-n", "prod", "history", "api", "--max", "50"]),
            Some("helm history")
        );

        let view = format(&["helm", "history", "api"], &raw, 4_096).expect("helm history");
        let pct = 100.0 * (1.0 - view.len() as f64 / raw.len() as f64);
        eprintln!(
            "metric: helm history (30 revs): {} -> {} bytes ({pct:.1}% cut)",
            raw.len(),
            view.len()
        );
        assert!(pct >= 75.0, "expected >=75% cut, got {pct:.1}%:\n{view}");
        assert!(
            view.contains("helm history: 30 revisions (deployed=#30, 1 failed, 1 pending/attention, 27 superseded) [stdout:1-31]"),
            "{view}"
        );
        assert!(
            view.contains("#1..#15  superseded ×15 (api-1.0.0..api-1.0.14) [stdout:2-16]"),
            "{view}"
        );
        assert!(
            view.contains(
                "#16  failed  api-1.1.0 (app 1.1.0)  Upgrade \"api\" failed: timed out waiting for the condition [stdout:17]"
            ),
            "{view}"
        );
        assert!(
            view.contains("#17..#28  superseded ×12 (api-1.1.1..api-1.1.12) [stdout:18-29]"),
            "{view}"
        );
        assert!(
            view.contains(
                "#29  pending-upgrade  api-1.2.0 (app 1.2.0)  Preparing upgrade [stdout:30]"
            ),
            "{view}"
        );
        assert!(
            view.contains("#30  deployed  api-1.2.1 (app 1.2.1)  Upgrade complete [stdout:31]"),
            "{view}"
        );

        // Space-aligned variant (no tabs) parses identically.
        let space_raw = raw.replace('\t', "  ");
        let space_view =
            format(&["helm", "history", "api"], &space_raw, 4_096).expect("space helm history");
        assert!(
            space_view.contains("#1..#15  superseded ×15") && space_view.contains("#16  failed"),
            "{space_view}"
        );

        // Tight budget pins failed/pending/deployed ahead of superseded runs.
        let tight = format(&["helm", "history", "api"], &raw, 420).expect("tight helm history");
        assert!(tight.len() <= 420 && tight.len() < view.len(), "{tight}");
        assert!(
            tight.contains("#16  failed")
                && tight.contains("#29  pending-upgrade")
                && tight.contains("#30  deployed")
                && tight.contains("more history entry(ies) [stdout:2-29]"),
            "{tight}"
        );

        // Machine output flags and JSON/YAML payloads fail closed.
        for rejected in [
            &["helm", "history", "api", "-o", "json"][..],
            &["helm", "history", "api", "-o", "yaml"][..],
            &["helm", "history", "api", "--output", "json"][..],
            &["helm", "history", "api", "--output=yaml"][..],
            &["helm", "history", "api", "-oyaml"][..],
            &["helm", "history", "api", "--debug"][..],
            &["helm", "history", "api", "--help"][..],
        ] {
            assert_eq!(kind_tag(rejected), None, "must reject: {rejected:?}");
            assert!(format(rejected, &raw, 4_096).is_none());
        }
        assert!(format(&["helm", "history", "api"], "[{\"revision\":1}]\n", 4_096).is_none());
    }

    #[test]
    fn helm_status_pins_unhealthy_resources_folds_healthy_and_long_notes() {
        let mut raw = String::from(
            "\
NAME: payments
LAST DEPLOYED: Thu Jan 29 09:12:00 2026
NAMESPACE: prod
STATUS: deployed
REVISION: 30
TEST SUITE: None
HOOKS:
---
# Source: payments/templates/tests/smoke.yaml
NAME: payments-smoke-test
LAST RUN: Thu Jan 29 09:12:10 2026
PHASE: Succeeded
---
# Source: payments/templates/hooks/migrate.yaml
NAME: payments-db-migrate
LAST RUN: Thu Jan 29 09:12:15 2026
PHASE: Failed
RESOURCES:
==> v1/ServiceAccount
NAME            SECRETS   AGE
payments-sa     1         45d
payments-job    1         45d
payments-admin  1         45d

==> v1/ConfigMap
NAME                 DATA   AGE
payments-config      14     45d
payments-flags       9      45d
payments-routes      6      45d
payments-locales     12     45d

==> v1/Pod(related)
NAME                             READY   STATUS             RESTARTS   AGE
",
        );
        for i in 1..=20 {
            let _ = writeln!(
                raw,
                "payments-api-7f9b8c-pod{i:02}        1/1     Running            0          2d"
            );
        }
        raw.push_str(
            "payments-api-7f9b8c-bad99        0/1     CrashLoopBackOff   9          8m\n\n\
==> apps/v1/Deployment
NAME              READY   UP-TO-DATE   AVAILABLE   AGE
payments-api      19/20   20           19          45d
payments-web      4/4     4            4           45d

NOTES:
======================================================================
Thank you for installing payments 1.2.1!
Service URL: https://payments.internal.example.com
WARNING: Legacy webhook endpoint /v1/hook is deprecated and will be removed in 2.0.
",
        );
        for i in 1..=18 {
            let _ = writeln!(
                raw,
                "Step {i:02}: run `kubectl -n prod port-forward svc/payments-api 8080:80` to inspect local diagnostics and review documentation section {i}."
            );
        }

        assert_eq!(
            kind_tag(&["helm", "status", "payments", "--show-resources"]),
            Some("helm status")
        );
        let view = format(
            &["helm", "status", "payments", "--show-resources"],
            &raw,
            4_096,
        )
        .expect("helm status compacted");
        let pct = 100.0 * (1.0 - view.len() as f64 / raw.len() as f64);
        eprintln!(
            "metric: helm status --show-resources: {} -> {} bytes ({pct:.1}% cut)",
            raw.len(),
            view.len()
        );
        assert!(pct >= 60.0, "expected >=60% cut, got {pct:.1}%:\n{view}");
        assert!(
            view.contains("helm status: payments (ns=prod, status=deployed, rev=30"),
            "{view}"
        );
        assert!(
            view.contains("hook payments-db-migrate phase=Failed [stdout:"),
            "{view}"
        );
        assert!(view.contains("1 succeeded hook(s) [stdout:"), "{view}");
        assert!(
            view.contains(
                "[v1/Pod(related)] payments-api-7f9b8c-bad99 0/1 CrashLoopBackOff 9 8m [stdout:"
            ),
            "{view}"
        );
        assert!(
            view.contains("[apps/v1/Deployment] payments-api 19/20 20 19 45d [stdout:"),
            "{view}"
        );
        assert!(
            view.contains("v1/Pod(related): 20 healthy, 1 unhealthy"),
            "{view}"
        );
        assert!(view.contains("v1/ConfigMap: 4 healthy"), "{view}");
        assert!(
            view.contains("WARNING: Legacy webhook endpoint /v1/hook is deprecated"),
            "{view}"
        );
        assert!(
            view.contains("https://payments.internal.example.com"),
            "{view}"
        );
        assert!(
            view.contains("Notes: 22 lines (19 folded) [stdout:"),
            "{view}"
        );

        // Machine output flags & debug fail closed.
        for rejected in [
            &["helm", "status", "payments", "-o", "json"][..],
            &["helm", "status", "payments", "-o", "yaml"][..],
            &["helm", "status", "payments", "--output=json"][..],
            &["helm", "status", "payments", "-ojson"][..],
            &["helm", "status", "payments", "--debug"][..],
        ] {
            assert_eq!(kind_tag(rejected), None, "must reject: {rejected:?}");
        }
        assert!(
            format(
                &["helm", "status", "payments"],
                "{\"name\":\"payments\"}\n",
                4_096
            )
            .is_none()
        );
    }

    #[test]
    fn az_webapp_containerapp_and_gcloud_run_services_pin_unhealthy_and_gate_machine_formats() {
        // 1. `az webapp list -o table`
        let mut webapp = String::from(
            "\
Name               Location    State      AvailabilityState    ResourceGroup    DefaultHostName
-----------------  ----------  ---------  -------------------  ---------------  -----------------------------------------
",
        );
        for i in 1..=25 {
            let _ = writeln!(
                webapp,
                "web-frontend-{i:02}    eastus      Running    Normal               rg-prod          web-frontend-{i:02}.azurewebsites.net"
            );
        }
        webapp.push_str(
            "web-checkout-01    eastus      Stopped    Normal               rg-prod          web-checkout-01.azurewebsites.net\n",
        );
        webapp.push_str(
            "web-billing-01     eastus      Running    Limited              rg-prod          web-billing-01.azurewebsites.net\n",
        );
        let wa_view = format(&["az", "webapp", "list", "-o", "table"], &webapp, 4_096)
            .expect("az webapp list compacted");
        let wa_pct = 100.0 * (1.0 - wa_view.len() as f64 / webapp.len() as f64);
        eprintln!(
            "metric: az webapp list (27 apps): {} -> {} bytes ({wa_pct:.1}% cut)",
            webapp.len(),
            wa_view.len()
        );
        assert!(wa_pct >= 75.0, "got {wa_pct:.1}%:\n{wa_view}");
        assert!(wa_view.contains("Attention (2):"), "{wa_view}");
        assert!(
            wa_view.contains("web-checkout-01") && wa_view.contains("[stdout:28]"),
            "{wa_view}"
        );
        assert!(
            wa_view.contains("web-billing-01") && wa_view.contains("[stdout:29]"),
            "{wa_view}"
        );
        assert!(
            wa_view.contains("Running / Normal (eastus, rg-prod) ×25")
                && wa_view.contains("[stdout:3-27]"),
            "{wa_view}"
        );

        // 2. `az containerapp list -o table` (must inspect BOTH ProvisioningState and RunningStatus!)
        let mut capp = String::from(
            "\
Name               Location    ResourceGroup    ProvisioningState    RunningStatus    Fqdn
-----------------  ----------  ---------------  -------------------  ---------------  ----------------------------------------------------------
",
        );
        for i in 1..=24 {
            let _ = writeln!(
                capp,
                "ca-worker-{i:02}       eastus      rg-prod          Succeeded            Running          ca-worker-{i:02}.wittysea-1234.eastus.azurecontainerapps.io"
            );
        }
        capp.push_str(
            "ca-jobs-stopped    eastus      rg-prod          Succeeded            Stopped          ca-jobs-stopped.wittysea-1234.eastus.azurecontainerapps.io\n",
        );
        capp.push_str(
            "ca-api-failed      eastus      rg-prod          Failed               Degraded         ca-api-failed.wittysea-1234.eastus.azurecontainerapps.io\n",
        );
        let ca_view = format(&["az", "containerapp", "list", "-o", "table"], &capp, 4_096)
            .expect("az containerapp list compacted");
        let ca_pct = 100.0 * (1.0 - ca_view.len() as f64 / capp.len() as f64);
        eprintln!(
            "metric: az containerapp list (26 apps): {} -> {} bytes ({ca_pct:.1}% cut)",
            capp.len(),
            ca_view.len()
        );
        assert!(ca_pct >= 75.0, "got {ca_pct:.1}%:\n{ca_view}");
        assert!(ca_view.contains("Attention (2):"), "{ca_view}");
        assert!(
            ca_view.contains("ca-jobs-stopped")
                && ca_view.contains("Stopped")
                && ca_view.contains("[stdout:27]"),
            "{ca_view}"
        );
        assert!(
            ca_view.contains("ca-api-failed")
                && ca_view.contains("Degraded")
                && ca_view.contains("[stdout:28]"),
            "{ca_view}"
        );
        assert!(
            ca_view.contains("Succeeded / Running (eastus, rg-prod) ×24")
                && ca_view.contains("[stdout:3-26]"),
            "{ca_view}"
        );

        // 3. `gcloud run services list` with `✓` (U+2713) checkmarks and `!` degraded service.
        let mut grun = String::from(
            "   SERVICE              REGION       URL                                              LAST DEPLOYED BY        LAST DEPLOYED AT\n",
        );
        for i in 1..=20 {
            let _ = writeln!(
                grun,
                "✓  svc-edge-{i:02}          us-central1  https://svc-edge-{i:02}-abc-uc.a.run.app          deploy@acme.iam         2026-01-29T09:00:00Z"
            );
        }
        grun.push_str(
            "!  svc-checkout-err     us-central1  https://svc-checkout-err-abc-uc.a.run.app      deploy@acme.iam         2026-01-29T09:05:00Z\n",
        );
        let gr_view = format(&["gcloud", "run", "services", "list"], &grun, 4_096)
            .expect("gcloud run services compacted");
        let gr_pct = 100.0 * (1.0 - gr_view.len() as f64 / grun.len() as f64);
        eprintln!(
            "metric: gcloud run services list (21 svcs): {} -> {} bytes ({gr_pct:.1}% cut)",
            grun.len(),
            gr_view.len()
        );
        assert!(gr_pct >= 80.0, "got {gr_pct:.1}%:\n{gr_view}");
        assert!(
            gr_view.contains("svc-checkout-err") && gr_view.contains("[stdout:22]"),
            "{gr_view}"
        );
        assert!(
            gr_view.contains("READY (us-central1) ×20") && gr_view.contains("[stdout:2-21]"),
            "{gr_view}"
        );

        // 4. Machine output formats fail closed (including attached `-ojson`, `-oyaml`, and repeated flags).
        for rejected in [
            &["gcloud", "run", "services", "list", "--format", "json"][..],
            &["gcloud", "run", "services", "list", "--format=yaml"][..],
            &[
                "gcloud", "run", "services", "list", "--format", "table", "--format", "json",
            ][..],
            &["az", "webapp", "list", "-o", "json"][..],
            &["az", "webapp", "list", "-o", "yaml"][..],
            &["az", "webapp", "list", "-ojson"][..],
            &["az", "webapp", "list", "-oyaml"][..],
            &["az", "webapp", "list", "-o"][..],
            &["az", "webapp", "list", "-o", "table", "-o", "json"][..],
            &["az", "webapp", "list", "--output", "json"][..],
            &["az", "webapp", "list", "--output=yaml"][..],
            &["az", "containerapp", "list", "-o", "json"][..],
            &["az", "containerapp", "list", "-o", "yaml"][..],
            &["az", "containerapp", "list", "--output", "json"][..],
            &["az", "containerapp", "list", "--output=yaml"][..],
        ] {
            assert_eq!(kind_tag(rejected), None, "must reject: {rejected:?}");
        }
        assert!(format(&["az", "webapp", "list"], "[{\"name\":\"web\"}]\n", 4_096).is_none());
        assert!(
            format(
                &["az", "containerapp", "list"],
                "[{\"name\":\"ca\"}]\n",
                4_096
            )
            .is_none()
        );
    }

    #[test]
    fn gcloud_format_and_helm_status_handle_multibyte_utf8_without_panicking() {
        // Byte 5 falls inside multibyte UTF-8 in `gcloud --format`.
        assert_eq!(
            kind_tag(&["gcloud", "compute", "instances", "list", "--format", "ééé"]),
            None
        );
        assert_eq!(
            kind_tag(&["gcloud", "compute", "instances", "list", "--format=abéé"]),
            None
        );
        assert!(
            kind_tag(&[
                "gcloud",
                "compute",
                "instances",
                "list",
                "--format",
                "table(name,status)"
            ])
            .is_some()
        );

        // Byte 8 falls inside multibyte UTF-8 in `is_helm_attention`.
        assert!(!is_helm_attention("pendingé"));
        assert!(!is_helm_attention("aéééé"));
        assert!(is_helm_attention("pending-upgrade"));
        assert!(is_helm_attention("PENDING-ROLLBACK"));
        assert!(is_helm_attention("failed"));
    }
}
