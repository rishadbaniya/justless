use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::io::{self, BufRead, BufReader, ErrorKind, Write};
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::capture::{self, Run};
use justless_core::text::{MCP_MAX_LIMIT as MAX_LIMIT, Report, Stream, millis};
pub use justless_core::text::{human_bytes, now_ms, utc_date};
pub use justless_core::text::{open_regular, signed_bytes};
use justless_core::workspace::{Workspace, lock_state, write_json};

/// Programs whose second word names a subcommand rather than an argument.
const SUBCOMMANDS: &[&str] = &[
    "alembic",
    "bazel",
    "biome",
    "brew",
    "bun",
    "bundle",
    "cabal",
    "cargo",
    "composer",
    "conda",
    "dart",
    "deno",
    "docker",
    "dotnet",
    "flutter",
    "flyctl",
    "gh",
    "git",
    "glab",
    "go",
    "golangci-lint",
    "gradle",
    "gradlew",
    "hatch",
    "helm",
    "jj",
    "just",
    "justless",
    "kubectl",
    "kustomize",
    "make",
    "maturin",
    "mise",
    "mix",
    "mvn",
    "mvnw",
    "nerdctl",
    "nix",
    "npm",
    "nx",
    "pdm",
    "pip",
    "pip3",
    "pixi",
    "pnpm",
    "podman",
    "poetry",
    "pre-commit",
    "prisma",
    "pulumi",
    "ruff",
    "rustup",
    "rye",
    "skopeo",
    "stack",
    "swift",
    "terraform",
    "terragrunt",
    "tofu",
    "trivy",
    "turbo",
    "uv",
    "vitest",
    "wrangler",
    "yarn",
    "zig",
];

/// Known Compose subcommands kept as a third word of `docker compose …` /
/// `podman compose …` labels so distinct container operations stay separate
/// without ever exposing service names, files or secrets.
const COMPOSE_SUBCOMMANDS: &[&str] = &[
    "build", "config", "down", "exec", "images", "logs", "ls", "ps", "pull", "restart", "run",
    "start", "stop", "up",
];

/// Known Kubernetes resource nouns kept as a third word of `kubectl get …`
/// labels so distinct resource inventories (`kubectl get events`, `svc`, `pods`,
/// …) stay separate without ever exposing arbitrary names, namespaces or secrets.
const KUBECTL_RESOURCES: &[&str] = &[
    "pods",
    "po",
    "deployments",
    "deploy",
    "statefulsets",
    "sts",
    "daemonsets",
    "ds",
    "replicasets",
    "rs",
    "jobs",
    "nodes",
    "no",
    "events",
    "ev",
    "svc",
    "services",
    "ing",
    "ingresses",
    "pvc",
    "pvcs",
    "cj",
    "cronjobs",
];

/// Skip leading rustup `+TOOLCHAIN` and safe Cargo global options (`-q`,
/// `--quiet`, `-v`, `-vv`, `--verbose`, `--locked`, `--frozen`, `--offline`,
/// `--color <WHEN>`, `-Z <FLAG>`) before the Cargo subcommand.
fn cargo_label_args<'a, 'b>(args: &'a [&'b str]) -> &'a [&'b str] {
    let mut rest = justless_shell::filters::cargo_args(args);
    loop {
        match rest {
            [
                "-q" | "--quiet" | "-v" | "-vv" | "--verbose" | "--locked" | "--frozen"
                | "--offline",
                tail @ ..,
            ] => {
                rest = tail;
            }
            ["--color", when, tail @ ..] if matches!(*when, "auto" | "always" | "never") => {
                rest = tail;
            }
            [flag, tail @ ..]
                if matches!(*flag, "--color=auto" | "--color=always" | "--color=never") =>
            {
                rest = tail;
            }
            ["-Z", value, tail @ ..] if !value.is_empty() && !value.starts_with('-') => {
                rest = tail;
            }
            [flag, tail @ ..] if flag.starts_with("-Z") && flag.len() > 2 => {
                rest = tail;
            }
            _ => return rest,
        }
    }
}

/// A command label without arguments, such as `cargo test`, `make` or `mysql`.
/// Only programs known to take subcommands keep their second word, so host,
/// database and file names never appear in a label.
pub fn label(words: &[&str]) -> String {
    let owned = justless_shell::wrappers::hook_effective(words);
    let refs: Vec<&str> = match &owned {
        Some(unwrapped) => unwrapped.iter().map(String::as_str).collect(),
        None => words.to_vec(),
    };
    let words = justless_shell::filters::unwrap_tool(&refs);
    let Some((program, rest)) = words.split_first() else {
        return "other".into();
    };
    let program = Path::new(program)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(program);
    if program.is_empty()
        || program.starts_with(['-', '.'])
        || !program
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '+'))
    {
        return "other".into();
    }
    if matches!(program, "python" | "python3")
        && let ["-m", module @ ("pytest" | "unittest"), ..] = rest
    {
        return format!("{program} -m {module}");
    }
    let rest = match program {
        "git" => justless_shell::filters::git_display_subcommand(rest),
        "cargo" => cargo_label_args(rest),
        "pnpm" | "npm" | "yarn" => {
            justless_shell::filters::js_workspace_args(program, rest).unwrap_or(&[])
        }
        _ => rest,
    };
    if program == "kubectl"
        && let ["get", resource, ..] = rest
        && KUBECTL_RESOURCES.contains(resource)
    {
        return format!("kubectl get {resource}");
    }
    if matches!(program, "docker" | "podman")
        && let ["compose", compose_rest @ ..] = rest
        && let Some([sub, ..]) = justless_shell::filters::compose_subcommand(compose_rest)
        && COMPOSE_SUBCOMMANDS.contains(sub)
    {
        return format!("{program} compose {sub}");
    }
    match rest.first() {
        Some(sub)
            if SUBCOMMANDS.contains(&program)
                && sub.starts_with(|c: char| c.is_ascii_lowercase())
                && sub.chars().all(|c| c.is_ascii_lowercase() || c == '-') =>
        {
            format!("{program} {sub}")
        }
        _ => program.to_owned(),
    }
}

pub fn age(ms: u64) -> String {
    let seconds = now_ms().saturating_sub(ms) / 1000;
    match seconds {
        0..60 => format!("{seconds}s ago"),
        60..3600 => format!("{}m ago", seconds / 60),
        3600..86400 => format!("{}h ago", seconds / 3600),
        _ => format!("{}d ago", seconds / 86400),
    }
}

pub fn skipped(id: &str, error: &anyhow::Error) {
    eprintln!("justless: skipped run {id}: {error:#}");
}

/// A run record is written once, when its command finishes. Records modified
/// this long before a `since_ms` window are skipped without being read.
const RECORD_SLACK_MS: u64 = 60_000;

pub fn valid_run_id(id: &str) -> bool {
    id.strip_prefix("run-").is_some_and(|suffix| {
        !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
    })
}

/// Largest `record.json` kept in memory while sorting `records`. Larger files
/// stream their completion stamp and re-stream on demand so `resume` (`.take(5)`)
/// never buffers huge diagnostic records for runs it will not read.
const INLINE_RECORD_CAP: u64 = 64 * 1024;

/// Recorded runs ordered by completion time, newest first unless `oldest`.
/// A record that cannot be read is skipped with a warning naming its run, so
/// the others stay readable. The iterator never yields an error.
pub fn records(
    workspace: &Workspace,
    oldest: bool,
) -> Result<impl Iterator<Item = Result<Run>> + '_> {
    /// The ordering field, read without decoding the whole record.
    #[derive(Deserialize)]
    struct Stamp {
        #[serde(default)]
        completed_ms: u64,
    }
    enum Source {
        /// Raw `record.json` bytes already read from disk, decoded lazily when
        /// the caller consumes this entry so small files are opened at most once.
        Json(Vec<u8>),
        /// Oversized `record.json` whose stamp was streamed; decoded on demand.
        OnDisk,
        /// Unfinished run directory that has `stdout` but no `record.json`.
        Unfinished,
    }
    let path = workspace.state.join("runs");
    let mut entries = Vec::new();
    if path.exists() {
        for entry in fs::read_dir(&path)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let id = entry.file_name().to_string_lossy().into_owned();
            let directory = entry.path();
            let record = directory.join("record.json");
            let file = match open_regular(&record) {
                Ok(file) => file,
                // A run that Justless could not finish has streams but may lack a
                // record. It sorts by the last write to its output.
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    if let Ok(modified) =
                        fs::metadata(directory.join("stdout")).and_then(|meta| meta.modified())
                    {
                        entries.push((millis(modified), id, Source::Unfinished));
                    }
                    continue;
                }
                Err(e) => {
                    skipped(&id, &anyhow::Error::new(e).context("read run record"));
                    continue;
                }
            };
            let meta = file.metadata().ok();
            let fallback_ms = || {
                meta.as_ref()
                    .and_then(|m| m.modified().ok())
                    .map_or(0, millis)
            };
            if meta.as_ref().is_some_and(|m| m.len() <= INLINE_RECORD_CAP) {
                let mut bytes = Vec::with_capacity(meta.as_ref().map_or(0, |m| m.len() as usize));
                if let Err(e) = io::Read::read_to_end(&mut &file, &mut bytes) {
                    skipped(&id, &anyhow::Error::new(e).context("read run record"));
                    continue;
                }
                let completed =
                    match serde_json::from_slice::<Stamp>(&bytes).context("decode run record") {
                        Ok(stamp) if stamp.completed_ms > 0 => stamp.completed_ms,
                        Ok(_) => fallback_ms(),
                        Err(error) => {
                            skipped(&id, &error);
                            continue;
                        }
                    };
                entries.push((completed, id, Source::Json(bytes)));
            } else {
                let completed = match serde_json::from_reader::<_, Stamp>(BufReader::new(file))
                    .context("decode run record")
                {
                    Ok(stamp) if stamp.completed_ms > 0 => stamp.completed_ms,
                    Ok(_) => fallback_ms(),
                    Err(error) => {
                        skipped(&id, &error);
                        continue;
                    }
                };
                entries.push((completed, id, Source::OnDisk));
            }
        }
    }
    entries.sort_unstable_by(|a, b| {
        let order = a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1));
        if oldest { order } else { order.reverse() }
    });
    Ok(entries
        .into_iter()
        .filter_map(move |(completed, id, source)| {
            let loaded = match source {
                Source::Json(bytes) => decode_run(&id, &bytes, completed),
                Source::OnDisk => {
                    decode_run_file(&id, &path.join(&id).join("record.json"), completed)
                }
                Source::Unfinished => capture::load(workspace, &id).map(|(_, mut run)| {
                    if run.completed_ms == 0 {
                        run.completed_ms = completed;
                    }
                    if run.family.is_empty() {
                        run.family = "legacy".into();
                    }
                    run
                }),
            };
            match loaded {
                Ok(run) => Some(Ok(run)),
                Err(error) => {
                    skipped(&id, &error);
                    None
                }
            }
        }))
}

fn finalize_run(id: &str, mut run: Run, completed: u64) -> Result<Run> {
    if run.id != id {
        anyhow::bail!("run record does not match its directory");
    }
    if run.completed_ms == 0 {
        run.completed_ms = completed;
    }
    if run.family.is_empty() {
        run.family = "legacy".into();
    }
    Ok(run)
}

fn decode_run(id: &str, bytes: &[u8], completed: u64) -> Result<Run> {
    if !valid_run_id(id) {
        anyhow::bail!("invalid run ID");
    }
    let run: Run = serde_json::from_slice(bytes).context("decode run record")?;
    finalize_run(id, run, completed)
}

fn decode_run_file(id: &str, path: &Path, completed: u64) -> Result<Run> {
    if !valid_run_id(id) {
        anyhow::bail!("invalid run ID");
    }
    let file = open_regular(path).context("read run record")?;
    let run: Run = serde_json::from_reader(BufReader::new(file)).context("decode run record")?;
    finalize_run(id, run, completed)
}

/// A later request that printed part of a run's output again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Retrieval {
    /// `log` replaying whole streams.
    Full,
    /// `log` with a line range.
    Range,
    /// `search` within the run.
    Search,
    /// `context --run`.
    Context,
    /// Lines of the run that `history TEXT`, `lookup --logs` or `pack` printed.
    Excerpt,
    /// A replay with `--unredacted`, counted on top of its full, range or search
    /// request, which carries the bytes.
    Unredacted,
}

/// How often a run's output was retrieved after its preview, in `recalls.json`
/// beside the run. Records written before bytes were counted hold only the counts.
#[derive(Default, Serialize, Deserialize)]
pub struct Recalls {
    #[serde(default)]
    pub full: u64,
    #[serde(default)]
    pub range: u64,
    #[serde(default)]
    pub search: u64,
    #[serde(default)]
    pub context: u64,
    /// Replays with `--unredacted`, counted on top of the full, range or search call.
    #[serde(default)]
    pub unredacted: u64,
    #[serde(default)]
    pub excerpts: u64,
    /// The bytes printed by the retrievals that `measured` counts.
    #[serde(default)]
    bytes: u64,
    /// Retrievals whose bytes are in `bytes`. The rest of each count was made
    /// before bytes were counted, or by a caller that failed to record them.
    #[serde(default)]
    measured: Measured,
}

#[derive(Default, Serialize, Deserialize)]
struct Measured {
    #[serde(default)]
    full: u64,
    #[serde(default)]
    range: u64,
    #[serde(default)]
    search: u64,
    #[serde(default)]
    context: u64,
    #[serde(default)]
    excerpts: u64,
}

impl Recalls {
    fn count(&mut self, retrieval: Retrieval) {
        match retrieval {
            Retrieval::Full => self.full += 1,
            Retrieval::Range => self.range += 1,
            Retrieval::Search => self.search += 1,
            Retrieval::Context => self.context += 1,
            Retrieval::Excerpt => self.excerpts += 1,
            Retrieval::Unredacted => self.unredacted += 1,
        }
    }

    fn measure(&mut self, retrieval: Retrieval, bytes: u64) {
        let measured = &mut self.measured;
        match retrieval {
            Retrieval::Full => measured.full += 1,
            Retrieval::Range => measured.range += 1,
            Retrieval::Search => measured.search += 1,
            Retrieval::Context => measured.context += 1,
            Retrieval::Excerpt => measured.excerpts += 1,
            Retrieval::Unredacted => return,
        }
        self.bytes = self.bytes.saturating_add(bytes);
    }

    pub fn replayed(&self, directory: &Path) -> Replayed {
        let measured = &self.measured;
        let full = self.full.saturating_sub(measured.full);
        // A whole replay prints both archived streams, so their size bounds it.
        let archive = || {
            ["stdout", "stderr"]
                .iter()
                .filter_map(|stream| fs::metadata(directory.join(stream)).ok())
                .map(|meta| meta.len())
                .sum::<u64>()
        };
        Replayed {
            measured: self.bytes,
            estimated: if full > 0 {
                full.saturating_mul(archive())
            } else {
                0
            },
            estimated_replays: full,
            unmeasured: self.range.saturating_sub(measured.range)
                + self.search.saturating_sub(measured.search)
                + self.context.saturating_sub(measured.context)
                + self.excerpts.saturating_sub(measured.excerpts),
        }
    }
}

/// What later retrievals of a run printed after its preview.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Replayed {
    /// Bytes measured as they were printed.
    pub measured: u64,
    /// Whole replays recorded without their size, each estimated as the size of
    /// the run's archived streams.
    pub estimated: u64,
    pub estimated_replays: u64,
    /// Range, search, context and excerpt requests recorded without their size.
    /// Nothing bounds them, so they are counted but not subtracted.
    pub unmeasured: u64,
}

impl Replayed {
    /// Every byte subtracted from the run's savings: measured and estimated.
    pub fn bytes(&self) -> u64 {
        self.measured.saturating_add(self.estimated)
    }

    pub fn add(&mut self, other: Replayed) {
        self.measured += other.measured;
        self.estimated += other.estimated;
        self.estimated_replays += other.estimated_replays;
        self.unmeasured += other.unmeasured;
    }
}

/// What later retrievals of the run in `directory` printed. A damaged
/// `recalls.json` counts as no retrieval, with a warning unless `quiet`.
pub fn replayed(directory: &Path, quiet: bool) -> Replayed {
    let path = directory.join("recalls.json");
    let recalls: Recalls = if quiet {
        get(&path).unwrap_or_default()
    } else {
        get_or_warn(&path)
    };
    recalls.replayed(directory)
}

/// Savings net of later retrievals: raw output minus what the agent received at
/// first and every byte it retrieved afterwards. Negative when the retrievals
/// cost more than the preview saved.
pub fn net_bytes(raw: u64, shown: u64, replayed: u64) -> i64 {
    let signed = |bytes: u64| i64::try_from(bytes).unwrap_or(i64::MAX);
    signed(raw)
        .saturating_sub(signed(shown))
        .saturating_sub(signed(replayed))
}

#[derive(Default, Serialize, Deserialize)]
pub struct Activity {
    pub bypasses: BTreeMap<String, u64>,
    pub reads: Vec<Read>,
    pub repeat_reads: u64,
    #[serde(default)]
    last_pack: BTreeMap<String, String>,
    /// Views of symbols read before that printed only what changed, see
    /// `crate::seen`.
    #[serde(default)]
    pub deltas: Deltas,
    /// Source outlines printed by `justless read` (CLI or MCP) instead of reading
    /// the full file, alongside follow-up `expand` bytes on those outlined files.
    #[serde(default)]
    pub outlines: Outlines,
    /// Semantic code-graph invocations (`map`, `query`, `path`, `context`,
    /// `pack`, `review`) and their measured bytes vs. referenced files.
    #[serde(default, skip_serializing_if = "GraphUsage::is_empty")]
    pub graph: GraphUsage,
    /// Commands the Claude Code command hook left as written for Claude Code to
    /// judge, for a permission rule or in `auto` mode, by the permission mode the
    /// session reported. See `left_by_permissions`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    permission_leaves: BTreeMap<String, u64>,
    /// The distinct range reads of each file by each session, newest session
    /// first, for the outline hint. See `should_hint_outline`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    range_reads: Vec<SessionReads>,
}

impl Activity {
    /// Adds a linked worktree's measured outlines, changed-since-read views and
    /// code-graph use, for `stats`.
    pub fn include_worktree(&mut self, other: &Activity) {
        let (outlines, theirs) = (&mut self.outlines, &other.outlines);
        outlines.views = outlines.views.saturating_add(theirs.views);
        outlines.whole_bytes = outlines.whole_bytes.saturating_add(theirs.whole_bytes);
        outlines.shown_bytes = outlines.shown_bytes.saturating_add(theirs.shown_bytes);
        outlines.expanded_bytes = outlines
            .expanded_bytes
            .saturating_add(theirs.expanded_bytes);
        let (deltas, theirs) = (&mut self.deltas, &other.deltas);
        deltas.views = deltas.views.saturating_add(theirs.views);
        deltas.whole_bytes = deltas.whole_bytes.saturating_add(theirs.whole_bytes);
        deltas.shown_bytes = deltas.shown_bytes.saturating_add(theirs.shown_bytes);
        self.graph.add(&other.graph);
    }
}

/// The distinct range reads of a file that earn a session the outline hint.
const HINT_READS: usize = 3;
/// The longest outline hint.
const HINT_BYTES: usize = 110;
/// The sessions, and the large files of each, whose range reads `activity.json`
/// keeps.
const HINT_SESSIONS: usize = 6;
const HINT_FILES: usize = 32;

/// One session's range reads, newest file first.
#[derive(Serialize, Deserialize)]
struct SessionReads {
    session: String,
    files: Vec<FileReads>,
}

/// The distinct line ranges one session read of one file.
#[derive(Serialize, Deserialize)]
struct FileReads {
    file: String,
    /// Up to [`HINT_READS`] ranges, as `read --shell-range` names them.
    ranges: Vec<String>,
    /// The session was given the outline hint for this file.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    hinted: bool,
}

/// Measured semantic code-graph invocations (`map`, `query`, `path`, `context`,
/// `pack`, `review`) and their printed bytes vs. the full on-disk sizes of the
/// distinct workspace files they referenced.
#[derive(Default, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct GraphUsage {
    pub calls: u64,
    pub shown_bytes: u64,
    pub referenced_file_bytes: u64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub by_command: BTreeMap<String, u64>,
}

impl GraphUsage {
    pub fn is_empty(&self) -> bool {
        self.calls == 0
            && self.shown_bytes == 0
            && self.referenced_file_bytes == 0
            && self.by_command.is_empty()
    }

    pub fn net_saved_bytes(&self) -> i64 {
        net_bytes(self.referenced_file_bytes, self.shown_bytes, 0)
    }

    fn add(&mut self, other: &Self) {
        self.calls = self.calls.saturating_add(other.calls);
        self.shown_bytes = self.shown_bytes.saturating_add(other.shown_bytes);
        self.referenced_file_bytes = self
            .referenced_file_bytes
            .saturating_add(other.referenced_file_bytes);
        for (command, calls) in &other.by_command {
            let total = self.by_command.entry(command.clone()).or_default();
            *total = total.saturating_add(*calls);
        }
    }

    pub fn json(&self) -> serde_json::Value {
        let net = self.net_saved_bytes();
        serde_json::json!({
            "calls": self.calls,
            "shown_bytes": self.shown_bytes,
            "referenced_file_bytes": self.referenced_file_bytes,
            "net_saved_bytes": net,
            "estimated_tokens_net_saved": justless_core::tokens_core::Content::Code.tokens_signed(net),
            "by_command": self.by_command,
        })
    }

    pub fn line(&self) -> String {
        let net = self.net_saved_bytes();
        let breakdown = if self.by_command.is_empty() {
            String::new()
        } else {
            let parts: Vec<String> = self
                .by_command
                .iter()
                .map(|(cmd, n)| format!("{cmd} ×{n}"))
                .collect();
            format!(" ({})", parts.join(", "))
        };
        format!(
            "Code graph: {} call(s){breakdown} printed {} instead of {} across referenced files, net {} kept out (≈{} tokens, estimated at {:.2} bytes per token for code)",
            self.calls,
            human_bytes(self.shown_bytes),
            human_bytes(self.referenced_file_bytes),
            signed_bytes(net),
            justless_core::tokens_core::Content::Code.tokens_signed(net),
            justless_core::tokens_core::Content::Code.bytes_per_token(),
        )
    }
}

/// Measured code-graph usage totals from a project's `activity.json`, quietly
/// returning zeros when unreadable or absent.
#[cfg_attr(not(test), allow(dead_code))]
pub fn graph_usage(workspace: &Workspace) -> GraphUsage {
    let activity: Activity = get(&workspace.state.join("activity.json")).unwrap_or_default();
    activity.graph
}

/// Records one semantic code-graph command invocation (`map`, `query`, `path`,
/// `context`, `pack`, `review`) with its printed bytes and the sum of distinct
/// referenced workspace file sizes. Fail-silent and only writes when the
/// workspace's `.justless/` state directory already exists.
pub fn record_graph_use(
    workspace: &Workspace,
    command: &str,
    shown_bytes: u64,
    referenced_file_bytes: u64,
) {
    if !workspace.state.is_dir() || command.is_empty() {
        return;
    }
    let _ = update(
        &workspace.state.join("activity.json"),
        |a: &mut Activity| {
            a.graph.calls = a.graph.calls.saturating_add(1);
            a.graph.shown_bytes = a.graph.shown_bytes.saturating_add(shown_bytes);
            a.graph.referenced_file_bytes = a
                .graph
                .referenced_file_bytes
                .saturating_add(referenced_file_bytes);
            *a.graph.by_command.entry(command.to_owned()).or_default() += 1;
        },
    );
}

/// Sums on-disk byte lengths of distinct workspace-relative `files` using
/// metadata only (never reading file bodies). Rejects non-normal path
/// components, direct symlinks, intermediate directory symlinks, and missing
/// files silently via `workspace.source_path`.
pub fn referenced_file_bytes<'a>(
    workspace: &Workspace,
    files: impl IntoIterator<Item = &'a str>,
) -> u64 {
    let mut seen = HashSet::new();
    let mut total = 0u64;
    for file in files {
        if file.is_empty() || !seen.insert(file) {
            continue;
        }
        if let Ok(path) = workspace.source_path(file)
            && let Ok(meta) = fs::symlink_metadata(&path)
            && meta.is_file()
        {
            total = total.saturating_add(meta.len());
        }
    }
    total
}

/// Records one code-graph invocation by stat-ing distinct referenced files only
/// when the workspace's `.justless/` state directory already exists.
pub fn record_graph_files<'a>(
    workspace: &Workspace,
    command: &str,
    shown_bytes: u64,
    files: impl IntoIterator<Item = &'a str>,
) {
    if !workspace.state.is_dir() || command.is_empty() {
        return;
    }
    let referenced = referenced_file_bytes(workspace, files);
    record_graph_use(workspace, command, shown_bytes, referenced);
}

/// How many views printed changes since an earlier read instead of the whole
/// source, and the bytes of the whole views and of what they printed.
#[derive(Default, Serialize, Deserialize)]
pub struct Deltas {
    views: u64,
    whole_bytes: u64,
    shown_bytes: u64,
}

/// Maximum distinct outlined files remembered in `Outlines::seen` so
/// `activity.json` stays bounded while preventing double-counting past the
/// 32-entry `Activity::reads` window.
const MAX_OUTLINE_SEEN: usize = 512;

/// Measured bytes for `justless read` outlines and follow-up `expand` calls on
/// those outlined files.
#[derive(Default, Serialize, Deserialize)]
pub struct Outlines {
    views: u64,
    whole_bytes: u64,
    shown_bytes: u64,
    expanded_bytes: u64,
    /// Last outlined digest per workspace-relative file path, used to avoid
    /// double-counting `whole_bytes` and to attribute follow-up `expand` bytes
    /// even after `Activity::reads` rotates past 32 entries.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    seen: BTreeMap<String, String>,
}

/// Measured source outline and follow-up `expand` totals for `stats` and
/// `stats --all`.
#[derive(Clone, Copy, Default)]
pub struct OutlinesSummary {
    pub views: u64,
    pub whole_bytes: u64,
    pub shown_bytes: u64,
    pub expanded_bytes: u64,
}

impl OutlinesSummary {
    pub fn from_activity(outlines: &Outlines) -> Self {
        Self {
            views: outlines.views,
            whole_bytes: outlines.whole_bytes,
            shown_bytes: outlines.shown_bytes,
            expanded_bytes: outlines.expanded_bytes,
        }
    }

    pub fn add(&mut self, other: &Self) {
        self.views += other.views;
        self.whole_bytes += other.whole_bytes;
        self.shown_bytes += other.shown_bytes;
        self.expanded_bytes += other.expanded_bytes;
    }

    pub fn saved_bytes(&self) -> i64 {
        net_bytes(self.whole_bytes, self.shown_bytes, 0)
    }

    pub fn net_saved_bytes(&self) -> i64 {
        net_bytes(self.whole_bytes, self.shown_bytes, self.expanded_bytes)
    }

    pub fn json(&self) -> serde_json::Value {
        let saved = self.saved_bytes();
        let net = self.net_saved_bytes();
        serde_json::json!({
            "views": self.views,
            "whole_bytes": self.whole_bytes,
            "shown_bytes": self.shown_bytes,
            "expanded_bytes": self.expanded_bytes,
            "saved_bytes": saved,
            "net_saved_bytes": net,
            "estimated_tokens_saved": justless_core::tokens_core::Content::Code.tokens_signed(saved),
            "estimated_tokens_net_saved": justless_core::tokens_core::Content::Code.tokens_signed(net),
        })
    }

    pub fn line(&self) -> String {
        let net = self.net_saved_bytes();
        let expanded = if self.expanded_bytes > 0 {
            format!(" (+{} expanded)", human_bytes(self.expanded_bytes))
        } else {
            String::new()
        };
        format!(
            "Source outlines: {} view(s) printed {} instead of {}{expanded}, net {} kept out (≈{} tokens, estimated at {:.2} bytes per token for code)",
            self.views,
            human_bytes(self.shown_bytes),
            human_bytes(self.whole_bytes),
            signed_bytes(net),
            justless_core::tokens_core::Content::Code.tokens_signed(net),
            justless_core::tokens_core::Content::Code.bytes_per_token()
        )
    }
}

/// Measured source outline totals from a project's `activity.json`, quietly
/// returning zeros when unreadable or absent.
pub fn outlines_summary(workspace: &Workspace) -> OutlinesSummary {
    let activity: Activity = get(&workspace.state.join("activity.json")).unwrap_or_default();
    OutlinesSummary::from_activity(&activity.outlines)
}

/// Measured repeat-read / delta totals recorded by `seen::Memory` (`context`,
/// `pack`, and session `read`/`expand` dedup) for `stats` and `stats --all`.
#[derive(Clone, Copy, Default)]
pub struct DeltasSummary {
    pub views: u64,
    pub whole_bytes: u64,
    pub shown_bytes: u64,
}

impl DeltasSummary {
    pub fn from_activity(deltas: &Deltas) -> Self {
        Self {
            views: deltas.views,
            whole_bytes: deltas.whole_bytes,
            shown_bytes: deltas.shown_bytes,
        }
    }

    pub fn add(&mut self, other: &Self) {
        self.views += other.views;
        self.whole_bytes += other.whole_bytes;
        self.shown_bytes += other.shown_bytes;
    }

    pub fn saved_bytes(&self) -> u64 {
        self.whole_bytes.saturating_sub(self.shown_bytes)
    }

    pub fn json(&self) -> serde_json::Value {
        let saved = self.saved_bytes();
        serde_json::json!({
            "views": self.views,
            "whole_bytes": self.whole_bytes,
            "shown_bytes": self.shown_bytes,
            "saved_bytes": saved,
            "estimated_tokens_saved": justless_core::tokens_core::Content::Code.tokens(saved),
        })
    }

    pub fn line(&self) -> String {
        let saved = self.saved_bytes();
        format!(
            "Changed since read: {} view(s) printed {} instead of {}, {} kept out (≈{} tokens, estimated at {:.2} bytes per token for code)",
            self.views,
            human_bytes(self.shown_bytes),
            human_bytes(self.whole_bytes),
            human_bytes(saved),
            justless_core::tokens_core::Content::Code.tokens(saved),
            justless_core::tokens_core::Content::Code.bytes_per_token()
        )
    }
}

/// Measured repeat-read delta totals from a project's `activity.json`, quietly
/// returning zeros when unreadable or absent.
pub fn deltas_summary(workspace: &Workspace) -> DeltasSummary {
    let activity: Activity = get(&workspace.state.join("activity.json")).unwrap_or_default();
    DeltasSummary::from_activity(&activity.deltas)
}

/// Measured on-disk archived tool results under `.justless/observations/`
/// (created by `justless mask` or `justless proxy`) for `stats` and `stats --all`.
#[derive(Clone, Copy, Default)]
pub struct ObservationsSummary {
    pub archived_results: u64,
    pub archived_bytes: u64,
}

impl ObservationsSummary {
    pub fn add(&mut self, other: &Self) {
        self.archived_results += other.archived_results;
        self.archived_bytes += other.archived_bytes;
    }

    pub fn json(&self, recalls: &ArchiveRecalls) -> serde_json::Value {
        let net = net_bytes(self.archived_bytes, 0, recalls.bytes);
        serde_json::json!({
            "archived_results": self.archived_results,
            "archived_bytes": self.archived_bytes,
            "recalled_count": recalls.count,
            "recalled_bytes": recalls.bytes,
            "net_archived_bytes": net,
            "estimated_tokens_archived": justless_core::tokens_core::Content::Logs.tokens(self.archived_bytes),
        })
    }

    pub fn line(&self, recalls: &ArchiveRecalls) -> String {
        let ratio = justless_core::tokens_core::Content::Logs.bytes_per_token();
        let tokens = justless_core::tokens_core::Content::Logs.tokens(self.archived_bytes);
        if recalls.count > 0 {
            let net = net_bytes(self.archived_bytes, 0, recalls.bytes);
            format!(
                "Archived tool results: {} result(s) ({}, ≈{} tokens estimated at {:.2} bytes per token for logs), {} recalled ({} net)",
                self.archived_results,
                human_bytes(self.archived_bytes),
                tokens,
                ratio,
                human_bytes(recalls.bytes),
                signed_bytes(net),
            )
        } else {
            format!(
                "Archived tool results: {} result(s) ({}, ≈{} tokens estimated at {:.2} bytes per token for logs)",
                self.archived_results,
                human_bytes(self.archived_bytes),
                tokens,
                ratio,
            )
        }
    }
}

fn is_observation_file(name: &str) -> bool {
    name.strip_suffix(".json").is_some_and(|id| {
        id.len() == 64
            && id
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    })
}

/// Count unique archived tool-result files stored under `.justless/observations/`
/// and their measured bytes on disk.
pub fn observations_summary(workspace: &Workspace) -> ObservationsSummary {
    let Ok(entries) = fs::read_dir(workspace.state.join("observations")) else {
        return ObservationsSummary::default();
    };
    let mut summary = ObservationsSummary::default();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !is_observation_file(name) || !entry.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        if let Ok(meta) = entry.metadata() {
            summary.archived_results += 1;
            summary.archived_bytes += meta.len();
        }
    }
    summary
}

#[derive(Serialize, Deserialize)]
pub struct Read {
    file: String,
    digest: String,
    from: usize,
    to: usize,
    /// The file's outline rather than its lines, with `from` and `to` 0.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    outline: bool,
}

pub fn get<T: serde::de::DeserializeOwned + Default>(path: &Path) -> Result<T> {
    match open_regular(path) {
        Ok(file) => Ok(serde_json::from_reader(BufReader::new(file))?),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(e.into()),
    }
}

/// Reads state for a report, warning about a damaged file instead of failing.
pub fn get_or_warn<T: serde::de::DeserializeOwned + Default>(path: &Path) -> T {
    get(path).unwrap_or_else(|error| {
        eprintln!(
            "justless: ignored unreadable {}: {error:#} (run `justless doctor` to check local state)",
            path.display()
        );
        T::default()
    })
}

fn update<T: serde::de::DeserializeOwned + Serialize + Default>(
    path: &Path,
    f: impl FnOnce(&mut T),
) -> Result<()> {
    let _guard = lock_state(&path.with_extension("lock"))?;
    let mut value = get::<T>(path)?;
    f(&mut value);
    write_json(path, &value)
}

/// Records a retrieval of the run in `directory` and the bytes it printed.
/// Unredacted reads also increment a separate counter without adding bytes twice.
pub fn recall(directory: &Path, retrieval: Retrieval, bytes: Option<u64>) {
    let _ = update(&directory.join("recalls.json"), |r: &mut Recalls| {
        r.count(retrieval);
        if let Some(bytes) = bytes {
            r.measure(retrieval, bytes);
        }
    });
}

/// Records the bytes that excerpts of several runs printed, such as the
/// matching lines of `history TEXT`, as one retrieval of each run.
pub fn excerpts(workspace: &Workspace, printed: &BTreeMap<String, u64>) {
    for (id, &bytes) in printed {
        if let Ok((directory, _)) = capture::load(workspace, id) {
            recall(&directory, Retrieval::Excerpt, Some(bytes));
        }
    }
}

/// The archived tool results that `justless recall` printed, one JSON line each
/// with its time and size. They came from the agent's client, not from a run.
const ARCHIVE_RECALLS: &str = "archive-recalls.jsonl";

#[derive(Serialize, Deserialize)]
struct ArchiveRecall {
    ms: u64,
    bytes: u64,
    #[serde(default)]
    proxy: bool,
}

/// Records that `justless recall` printed `bytes` of an archived tool result.
pub fn recalled_archive(workspace: &Workspace, bytes: u64, proxy: bool) {
    if workspace.prepare_state().is_err() {
        return;
    }
    let Ok(mut line) = serde_json::to_vec(&ArchiveRecall {
        ms: now_ms(),
        bytes,
        proxy,
    }) else {
        return;
    };
    line.push(b'\n');
    crate::statusline::append(&workspace.state.join(ARCHIVE_RECALLS), &line);
}

#[derive(Clone, Copy, Default)]
pub struct ArchiveRecalls {
    pub count: u64,
    pub bytes: u64,
    pub proxy_bytes: u64,
}

impl ArchiveRecalls {
    pub fn add(&mut self, other: &Self) {
        self.count += other.count;
        self.bytes += other.bytes;
        self.proxy_bytes += other.proxy_bytes;
    }

    pub fn json(&self) -> serde_json::Value {
        serde_json::json!({
            "recalls": self.count,
            "bytes": self.bytes,
        })
    }
}

/// How many archived tool results `justless recall` printed since `since_ms`,
/// and their bytes. Streams line by line so long logs stay O(1) in memory and
/// truncated lines are skipped cleanly.
pub fn archive_recalls(state: &Path, since_ms: u64) -> ArchiveRecalls {
    let Ok(file) = open_regular(&state.join(ARCHIVE_RECALLS)) else {
        return ArchiveRecalls::default();
    };
    let mut reader = BufReader::new(file);
    let mut line = String::new();
    let mut total = ArchiveRecalls::default();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(recall) = serde_json::from_str::<ArchiveRecall>(trimmed)
                    && recall.ms >= since_ms
                {
                    total.count += 1;
                    total.bytes += recall.bytes;
                    if recall.proxy {
                        total.proxy_bytes += recall.bytes;
                    }
                }
            }
        }
    }
    total
}

/// Records that the agent was shown lines `from..=to` of the workspace file
/// `file`, whose bytes have `digest` ([`capture::source_digest`]), for `resume`,
/// the compaction handoff and their `[source changed]` notices. Each command
/// that prints source lines calls it once per range it printed. The same range
/// of unchanged source shown again counts as a repeated read in `stats`.
pub fn saw_source(workspace: &Workspace, file: &str, from: usize, to: usize, digest: String) {
    saw_range(workspace, file, from, to, digest, false);
}

/// Records that the agent was shown `file`'s outline: its revision, rows and
/// line ranges, but not its lines. A file keeps one outline entry whatever the
/// page, and it never counts as a repeated read.
pub fn saw_outline(workspace: &Workspace, file: &str, digest: String) {
    saw_range(workspace, file, 0, 0, digest, true);
}

/// Records an outline printed by `justless read` (CLI or MCP) together with its
/// measured file and output sizes for `stats`. Re-outlining or paging through an
/// already-outlined unchanged file adds only `shown_bytes`, never double-counting
/// `whole_bytes`.
pub fn saw_outline_measured(
    workspace: &Workspace,
    file: &str,
    digest: String,
    file_bytes: u64,
    shown_bytes: u64,
) {
    if workspace.prepare_state().is_err() {
        return;
    }
    let _ = update(
        &workspace.state.join("activity.json"),
        |a: &mut Activity| {
            let already_outlined = a
                .outlines
                .seen
                .get(file)
                .is_some_and(|seen| seen == &digest)
                || a.reads
                    .iter()
                    .any(|r| r.file == file && r.digest == digest && r.outline);
            if !already_outlined {
                a.outlines.whole_bytes += file_bytes;
            }
            a.outlines.views += 1;
            a.outlines.shown_bytes += shown_bytes;
            if !a.outlines.seen.contains_key(file)
                && a.outlines.seen.len() >= MAX_OUTLINE_SEEN
                && let Some(victim) = a
                    .outlines
                    .seen
                    .keys()
                    .find(|path| !a.reads.iter().any(|r| &r.file == *path))
                    .cloned()
            {
                a.outlines.seen.remove(&victim);
            }
            if a.outlines.seen.contains_key(file) || a.outlines.seen.len() < MAX_OUTLINE_SEEN {
                a.outlines.seen.insert(file.to_owned(), digest.clone());
            }
            record_read(a, file, 0, 0, digest, true);
        },
    );
}

/// Records a source slice printed by `justless expand` (CLI or MCP). When the
/// same unchanged file was outlined, its `shown_bytes` are subtracted from net
/// outline savings in `stats`.
pub fn saw_expand(
    workspace: &Workspace,
    file: &str,
    from: usize,
    to: usize,
    digest: String,
    shown_bytes: u64,
) {
    if workspace.prepare_state().is_err() {
        return;
    }
    let _ = update(
        &workspace.state.join("activity.json"),
        |a: &mut Activity| {
            let was_outlined = a
                .outlines
                .seen
                .get(file)
                .is_some_and(|seen| seen == &digest)
                || a.reads
                    .iter()
                    .any(|r| r.file == file && r.digest == digest && r.outline);
            if was_outlined {
                a.outlines.expanded_bytes += shown_bytes;
            }
            record_read(a, file, from, to, digest, false);
        },
    );
}

pub fn saw_range(
    workspace: &Workspace,
    file: &str,
    from: usize,
    to: usize,
    digest: String,
    outline: bool,
) {
    if workspace.prepare_state().is_err() {
        return;
    }
    let _ = update(
        &workspace.state.join("activity.json"),
        |a: &mut Activity| record_read(a, file, from, to, digest, outline),
    );
}

/// Records that `session` read lines `ranges` of the workspace file `file`, of
/// `lines` lines and `bytes` bytes, and says whether to suggest the file's outline
/// now: on the session's third distinct range read of a file of at least 150
/// lines or 6 KiB whose outline was not printed. Each session hears it once per
/// file, and a range read again never counts twice. Outlines are recorded without
/// a session, so an outline of the file printed in any session counts.
pub fn should_hint_outline(
    workspace: &Workspace,
    session: &str,
    file: &str,
    ranges: &str,
    (lines, bytes): (usize, usize),
) -> bool {
    if lines < 150 && bytes < 6 * 1024 || workspace.prepare_state().is_err() {
        return false;
    }
    let mut hint = false;
    let updated = update(
        &workspace.state.join("activity.json"),
        |a: &mut Activity| {
            let outlined = a.outlines.seen.contains_key(file)
                || a.reads
                    .iter()
                    .any(|read| read.file == file && read.outline && read.to == 0);
            let mut entry = match a.range_reads.iter().position(|s| s.session == session) {
                Some(at) => a.range_reads.remove(at),
                None => SessionReads {
                    session: session.to_owned(),
                    files: Vec::new(),
                },
            };
            let mut reads = match entry.files.iter().position(|f| f.file == file) {
                Some(at) => entry.files.remove(at),
                None => FileReads {
                    file: file.to_owned(),
                    ranges: Vec::new(),
                    hinted: false,
                },
            };
            if reads.ranges.len() < HINT_READS && !reads.ranges.iter().any(|seen| seen == ranges) {
                reads.ranges.push(ranges.to_owned());
                hint = reads.ranges.len() == HINT_READS && !outlined && !reads.hinted;
                reads.hinted |= hint;
            }
            entry.files.insert(0, reads);
            entry.files.truncate(HINT_FILES);
            a.range_reads.insert(0, entry);
            a.range_reads.truncate(HINT_SESSIONS);
        },
    );
    updated.is_ok() && hint
}

/// The one-line note `should_hint_outline` calls for, at most [`HINT_BYTES`]:
/// the commands for the file's outline and for a symbol, with the file's name and
/// size where they fit, or with `FILE` to fill in when even the commands with
/// the path, or with `--root`, would not.
pub fn outline_hint(workspace: &Workspace, file: &str, lines: usize) -> String {
    let justless = workspace.invocation().files;
    let quoted = justless_core::workspace::shell_path(file);
    let outline = format!("`{justless} read {quoted} --outline`");
    let query = format!(" or `{justless} query SYM`");
    let reads = format!("justless: {HINT_READS} range reads");
    [
        format!("{reads} of {quoted} ({lines} lines); try {outline}{query}."),
        format!("{reads} ({lines} lines); try {outline}{query}."),
        format!("{reads}; try {outline}{query}."),
        format!("{reads}; try {outline}."),
    ]
    .into_iter()
    .find(|hint| hint.len() <= HINT_BYTES)
    .unwrap_or_else(|| {
        format!("{reads} of one file; try `justless read FILE --outline` or `justless query SYM`.")
    })
}

fn record_read(
    a: &mut Activity,
    file: &str,
    from: usize,
    to: usize,
    digest: String,
    outline: bool,
) {
    if let Some(i) = a
        .reads
        .iter()
        .position(|r| r.file == file && r.from == from && r.to == to && r.outline == outline)
    {
        let old = a.reads.remove(i);
        if old.digest == digest && !outline {
            a.repeat_reads += 1;
        }
    }
    a.reads.insert(
        0,
        Read {
            file: file.into(),
            digest,
            from,
            to,
            outline,
        },
    );
    a.reads.truncate(32);
}

/// Records that `views` views printed `shown` bytes of changes since an
/// earlier read where their whole views would have printed `whole`.
pub fn saw_delta(workspace: &Workspace, views: u64, whole: u64, shown: u64) {
    if workspace.prepare_state().is_err() {
        return;
    }
    let _ = update(
        &workspace.state.join("activity.json"),
        |a: &mut Activity| {
            a.deltas.views += views;
            a.deltas.whole_bytes += whole;
            a.deltas.shown_bytes += shown;
        },
    );
}

pub fn saw_pack(workspace: &Workspace, files: BTreeMap<String, String>) {
    if !files.is_empty() {
        let _ = update(
            &workspace.state.join("activity.json"),
            |a: &mut Activity| a.last_pack = files,
        );
    }
}

pub fn bypass(workspace: &Workspace, command: &str) {
    if !workspace.state.is_dir() || justless_core::text::previewing() {
        return;
    }
    let Some(word) = command.split_whitespace().next() else {
        return;
    };
    let family = match word {
        "justless" => return,
        "git" | "cargo" | "pytest" | "go" | "npm" | "rg" | "python" | "python3" | "cat" | "ls"
        | "sed" | "grep" | "find" | "pnpm" | "yarn" | "make" => word,
        _ => "other",
    };
    let _ = update(
        &workspace.state.join("activity.json"),
        |a: &mut Activity| *a.bypasses.entry(family.to_owned()).or_default() += 1,
    );
}

/// Counts a command the Claude Code command hook left as written because of the
/// permission rules, or of `auto` mode, in the permission mode `mode` that the
/// session reported, so `doctor` sees a mode no settings file shows, such as one
/// from `--permission-mode`, `--settings` or a switch during the session. Only a count
/// per mode is kept, never the command: a mode Claude Code documents by name, and
/// any other as `other`.
pub fn left_by_permissions(workspace: &Workspace, mode: &str) {
    if !workspace.state.is_dir() {
        return;
    }
    let mode = match mode {
        "default" | "acceptEdits" | "dontAsk" | "bypassPermissions" | "auto" | "plan" => mode,
        _ => "other",
    };
    let _ = update(
        &workspace.state.join("activity.json"),
        |a: &mut Activity| *a.permission_leaves.entry(mode.to_owned()).or_default() += 1,
    );
}

/// Byte totals for a group of runs. `preview_bytes` is what the agent received
/// at first, footers included. Later retrievals are kept apart from it.
#[derive(Default, Serialize)]
pub struct Totals {
    pub raw_bytes: u64,
    pub preview_bytes: u64,
    /// Bytes that later retrievals printed, as measured.
    pub replayed_bytes: u64,
    /// Whole replays recorded without their size, estimated from the archive.
    pub estimated_replay_bytes: u64,
    /// Raw output minus the preview and every measured or estimated retrieval.
    pub net_saved_bytes: i64,
}

impl Totals {
    pub fn add(&mut self, raw: u64, shown: u64, replayed: Replayed) {
        self.raw_bytes += raw;
        self.preview_bytes += shown;
        self.replayed_bytes += replayed.measured;
        self.estimated_replay_bytes += replayed.estimated;
        self.net_saved_bytes =
            self.net_saved_bytes
                .saturating_add(net_bytes(raw, shown, replayed.bytes()));
    }

    /// Savings at first preview, before any retrieval.
    pub fn initial(&self) -> u64 {
        self.raw_bytes.saturating_sub(self.preview_bytes)
    }
}

/// Tokens in command output, at the bytes per token measured for logs, for the status
/// line and `discover`, which do not read archives. `stats` classifies each run with
/// [`crate::tokens`].
pub fn estimated_tokens(bytes: u64) -> u64 {
    justless_core::tokens_core::Content::Logs.tokens(bytes)
}

/// One project's run count and byte totals, counted as `stats` counts them.
#[derive(Default, Serialize)]
pub struct Summary {
    pub runs: u64,
    pub raw_bytes: u64,
    pub preview_bytes: u64,
    /// Bytes later retrievals printed, measured or estimated.
    pub replayed_bytes: u64,
    pub net_saved_bytes: i64,
    /// Saved bytes by content type, for the token estimate.
    #[serde(skip)]
    pub estimate: justless_core::tokens_core::Estimate,
}

impl Summary {
    pub fn add(&mut self, other: &Summary) {
        self.runs += other.runs;
        self.raw_bytes += other.raw_bytes;
        self.preview_bytes += other.preview_bytes;
        self.replayed_bytes += other.replayed_bytes;
        self.net_saved_bytes = self.net_saved_bytes.saturating_add(other.net_saved_bytes);
        self.estimate.merge(&other.estimate);
    }

    pub fn saved_bytes(&self) -> u64 {
        self.raw_bytes.saturating_sub(self.preview_bytes)
    }
}

/// Lightweight projection of `capture::Run` for `summary`, validating all
/// required `Run` fields while skipping unused collections with zero allocations.
#[derive(Deserialize)]
struct SummaryRecord {
    id: String,
    #[serde(rename = "status")]
    _status: serde::de::IgnoredAny,
    raw_bytes: u64,
    preview_bytes: usize,
    #[serde(default)]
    completed_ms: u64,
    #[serde(default)]
    footer_bytes: usize,
    #[serde(rename = "diagnostics")]
    _diagnostics: serde::de::IgnoredAny,
    #[serde(rename = "source_digests")]
    _source_digests: serde::de::IgnoredAny,
}

#[derive(Default, Deserialize)]
pub struct SummaryKind {
    #[serde(default)]
    pub kind: String,
}

pub fn add_run_estimate(
    estimate: &mut justless_core::tokens_core::Estimate,
    directory: &Path,
    raw_bytes: u64,
    shown: u64,
    replayed_bytes: u64,
) -> Option<(justless_core::tokens_core::Content, i64, i64)> {
    let initial = net_bytes(raw_bytes, shown, 0);
    let net = net_bytes(raw_bytes, shown, replayed_bytes);
    // An uncompacted run with zero initial and zero net savings adds (0, 0) to
    // its bucket, so skip opening and classifying its archived streams.
    if initial != 0 || net != 0 {
        let content = justless_core::tokens_core::run_content(directory);
        estimate.add(content, initial, net);
        Some((content, initial, net))
    } else {
        None
    }
}

/// The totals of the runs in a project's archive that finished at or after
/// `since_ms`, as the `stats` timeline counts them, quietly skipping unreadable runs.
pub fn summary(workspace: &Workspace, since_ms: u64) -> Summary {
    let mut totals = Totals::default();
    let mut estimate = justless_core::tokens_core::Estimate::default();
    let mut runs = 0;
    let Ok(entries) = fs::read_dir(workspace.state.join("runs")) else {
        return Summary::default();
    };
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let name = entry.file_name();
        let Some(id) = name.to_str() else {
            continue;
        };
        if !valid_run_id(id) {
            continue;
        }
        let directory = entry.path();
        let record_path = directory.join("record.json");
        let (raw_bytes, preview_bytes, footer_bytes, completed_ms) =
            match fs::metadata(&record_path) {
                Ok(meta) => {
                    let modified = meta.modified().map_or(u64::MAX, millis);
                    if since_ms > 0 && modified.saturating_add(RECORD_SLACK_MS) < since_ms {
                        continue;
                    }
                    let Ok(file) = open_regular(&record_path) else {
                        continue;
                    };
                    let Ok(record) =
                        serde_json::from_reader::<_, SummaryRecord>(BufReader::new(file))
                    else {
                        continue;
                    };
                    if record.id != id {
                        continue;
                    }
                    let completed = if record.completed_ms > 0 {
                        record.completed_ms
                    } else {
                        meta.modified().map_or(0, millis)
                    };
                    (
                        record.raw_bytes,
                        record.preview_bytes,
                        record.footer_bytes,
                        completed,
                    )
                }
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    let Ok(modified) =
                        fs::metadata(directory.join("stdout")).and_then(|meta| meta.modified())
                    else {
                        continue;
                    };
                    (0, 0, 0, millis(modified))
                }
                Err(_) => continue,
            };
        if completed_ms < since_ms || completed_ms == 0 {
            continue;
        }
        let recalls: Recalls = get(&directory.join("recalls.json")).unwrap_or_default();
        let shown = (preview_bytes + footer_bytes) as u64;
        let later = recalls.replayed(&directory);
        totals.add(raw_bytes, shown, later);
        let _ = add_run_estimate(&mut estimate, &directory, raw_bytes, shown, later.bytes());
        runs += 1;
    }
    Summary {
        runs,
        raw_bytes: totals.raw_bytes,
        preview_bytes: totals.preview_bytes,
        replayed_bytes: totals.replayed_bytes + totals.estimated_replay_bytes,
        net_saved_bytes: totals.net_saved_bytes,
        estimate,
    }
}

pub fn history(
    workspace: &Workspace,
    needle: Option<&str>,
    oldest: bool,
    limit: usize,
    cap: usize,
) -> Result<()> {
    let runs = records(workspace, oldest)?;
    if let Some(needle) = needle {
        return search_runs(workspace, runs, needle, oldest, limit, cap);
    }
    let mut report = Report::new(cap);
    let justless = workspace.justless();
    let mut count = 0;
    for run in runs {
        let run = run?;
        report.line(format!(
            "{} · {} · {} · {} (epoch ms {})",
            run.id,
            command(&run),
            outcome(&run, &justless),
            age(run.completed_ms),
            run.completed_ms
        ));
        count += 1;
        if count >= limit || report.clipped {
            break;
        }
    }
    if count == 0 {
        report.line("No matching captured runs.");
    }
    report.finish()
}

/// Lists the lines that contain `needle` in `runs`, in their order, up to
/// `limit` and within `cap` bytes. Every run is searched to the end, so a last
/// line can count the matches left out. Within a run that the limit cuts,
/// each stream keeps a place and a failed run's failure lines come first, as
/// in `search`. The first failed run listed keeps a place when the runs before
/// it passed, and so does a stream whose matches all lie past the cut.
fn search_runs(
    workspace: &Workspace,
    runs: impl Iterator<Item = Result<Run>>,
    needle: &str,
    oldest: bool,
    limit: usize,
    cap: usize,
) -> Result<()> {
    let mut found = Vec::new();
    let mut earlier = 0;
    for run in runs {
        let run = run?;
        let directory = workspace.state.join("runs").join(&run.id);
        // A run past the limit keeps only the first line of each kind, which
        // a stream left out may need.
        let keep = limit.saturating_sub(earlier).max(1);
        match capture::Found::scan(
            &directory,
            Stream::select("both"),
            needle,
            run.may_have_failed(),
            keep,
        ) {
            Ok(matches) if matches.total() > 0 => {
                earlier += matches.total();
                found.push((run, matches));
            }
            Ok(_) => {}
            Err(error) => skipped(&run.id, &error),
        }
    }
    let mut all = capture::Tally::default();
    for (_, matches) in &found {
        all.add(&matches.tally());
    }
    let total = all.total();
    if total == 0 {
        let mut report = Report::new(cap);
        report.line("No matching captured runs.");
        return report.finish();
    }
    let failed = found.iter().position(|(run, _)| run.may_have_failed());
    // The lines for `want` places. Each run gets the places the runs before it
    // left. When that leaves out every match of the runs that failed, such as
    // an older failure under a newer passing run's matches, the first failed
    // run shows its best line in the place of the last line listed. When a
    // stream's matches are all left out, such as an older failed run's stderr
    // under a newer run's stdout, the first run with one shows it in the place
    // of the last line listed before that.
    let lines = |want: usize| {
        let mut places = Vec::with_capacity(found.len());
        let mut left = want;
        for (_, matches) in &found {
            let take = left.min(matches.total());
            places.push(take);
            left -= take;
        }
        let cut = want < total && want >= 2;
        let mut reserved = None;
        if cut
            && let Some(failed) = failed
            && places[failed] == 0
            && let Some(last) = places.iter().rposition(|&take| take > 0)
        {
            places[last] -= 1;
            places[failed] = 1;
            reserved = Some(failed);
        }
        let mut pinned = Vec::new();
        if cut {
            for stream in [Stream::Stdout, Stream::Stderr] {
                let listed = found.iter().zip(&places).any(|((_, matches), &take)| {
                    matches.choose(take).iter().any(|line| line.0 == stream)
                });
                let first = found
                    .iter()
                    .enumerate()
                    .find_map(|(index, (_, matches))| Some((index, matches.first(stream)?)));
                let last = (0..places.len())
                    .rev()
                    .find(|&index| places[index] > 0 && Some(index) != reserved);
                if let (false, Some(first), Some(last)) = (listed, first, last) {
                    places[last] -= 1;
                    pinned.push(first);
                }
            }
        }
        let mut lines = Vec::new();
        for (index, ((run, matches), &take)) in found.iter().zip(&places).enumerate() {
            let mut chosen = matches.choose(take);
            for (_, line) in pinned.iter().filter(|(pinned, _)| *pinned == index) {
                if !chosen.contains(line) {
                    chosen.push(*line);
                }
            }
            for (stream, n, excerpt) in chosen {
                let line = format!(
                    "[{}] {} {} {}:{n}: {excerpt}",
                    age(run.completed_ms),
                    run.id,
                    run.family,
                    stream.name()
                );
                lines.push((index, stream, line));
            }
        }
        lines
    };
    // The notice in its fullest form first. When that leaves no room for a
    // match, as under a small --budget, the run count and the hint are dropped,
    // and then the counts per stream.
    let notice = |form: usize, tally: &capture::Tally, runs: usize, budget: bool| {
        let shown = tally.shown();
        if form == 2 {
            return format!("[{shown} of {total} matches shown]\n");
        }
        if form == 1 {
            return format!("[{shown} of {total} matches shown ({tally})]\n");
        }
        // MCP takes no `limit` above its cap, so past it the hint narrows
        // the search or turns it around instead.
        let hint = match (total > limit, budget) {
            (true, _) if total > MAX_LIMIT && oldest => {
                "narrow TEXT, or drop --oldest for the newest first".to_owned()
            }
            (true, _) if total > MAX_LIMIT => {
                "narrow TEXT, or use --oldest for the oldest first".to_owned()
            }
            (true, true) => format!("--limit {total} and a larger --budget show all"),
            (true, false) => format!("--limit {total} shows all"),
            _ => "a larger --budget shows all".to_owned(),
        };
        format!(
            "[{shown} of {total} matches shown from {runs} of {} matching runs ({tally}); {hint}]\n",
            found.len()
        )
    };
    // The output with one form of the notice, and the matches it shows.
    let attempt = |form: usize| {
        // Room for the notice, set aside once matches are left out. Every
        // number in it is at most the one in this form.
        let widest = notice(form, &all.every_shown(), found.len(), true).len();
        let mut want = limit.min(total);
        let mut room = if want < total { widest } else { 0 };
        loop {
            let mut report = Report::new(cap.saturating_sub(room));
            let mut tally = all;
            let mut listed = Vec::new();
            let mut shown = 0;
            let mut printed = BTreeMap::new();
            for (index, stream, line) in lines(want) {
                let before = report.left();
                report.line(line);
                let bytes = before - report.left();
                if bytes > 0 {
                    *printed.entry(found[index].0.id.clone()).or_insert(0u64) += bytes as u64;
                }
                if report.clipped {
                    break;
                }
                tally.show(stream);
                if listed.last() != Some(&index) {
                    listed.push(index);
                }
                shown += 1;
            }
            // When the budget leaves out lines the limit allowed, the lines
            // that fit are chosen again, so that cut also keeps each stream's
            // place and puts a failure first.
            if report.clipped && room == 0 {
                room = widest;
                continue;
            }
            if report.clipped && shown > 0 && shown < want {
                want = shown;
                continue;
            }
            let budget = shown < limit.min(total);
            // Lines chosen again to fit still mark the budget as reached.
            report.clipped |= budget;
            let mut output = report.into_string();
            if tally.shown() < total {
                output.push_str(&notice(form, &tally, listed.len(), budget));
            }
            return (output, tally, printed);
        }
    };
    // The fullest notice that leaves room for matches of as many streams as
    // any form does, so a larger budget never shows fewer streams. With no
    // room for any match, the shortest.
    let covered = |tally: &capture::Tally| {
        [Stream::Stdout, Stream::Stderr]
            .into_iter()
            .filter(|&stream| tally.of(stream).0 > 0)
            .count()
    };
    let mut attempts = (0..3).map(attempt).collect::<Vec<_>>();
    let most = attempts
        .iter()
        .map(|(_, tally, _)| covered(tally))
        .max()
        .unwrap_or_default();
    let (output, _, printed) = match attempts
        .iter()
        .position(|(_, tally, _)| most > 0 && covered(tally) == most)
    {
        Some(form) => attempts.swap_remove(form),
        None => attempts.pop().unwrap_or_default(),
    };
    io::stdout().lock().write_all(output.as_bytes())?;
    excerpts(workspace, &printed);
    Ok(())
}

/// How lists name a run: its command label, or the output family when that is
/// more specific, as for `kubectl get pods`, or adds detail, as for `pytest`.
fn command(run: &Run) -> String {
    let (label, family) = (run.label.as_str(), run.family.as_str());
    if label.is_empty() || family.starts_with(label) {
        family.to_owned()
    } else if matches!(family, "other" | "legacy") || label.starts_with(family) {
        label.to_owned()
    } else {
        format!("{label} ({family})")
    }
}

pub fn resume(workspace: &Workspace, cap: usize) -> Result<()> {
    print!("{}", activity_text(workspace, cap)?);
    Ok(())
}

/// The compaction handoff: [`activity_text`] for the summary or the restarted
/// session. The hook also forgets the symbols `context` and `pack` remember for
/// the session (see `crate::seen::forget`), since compaction drops the source the
/// agent was shown.
pub fn resume_text(workspace: &Workspace, cap: usize) -> Result<String> {
    activity_text(workspace, cap)
}

/// Whether `resume` has recorded runs, reads or a pack to show.
pub fn has_activity(workspace: &Workspace) -> bool {
    let activity: Activity = get_or_warn(&workspace.state.join("activity.json"));
    !activity.reads.is_empty() || !activity.last_pack.is_empty() || has_any_run(workspace)
}

/// Checks whether at least one readable run exists, stopping at the first match
/// instead of reading and sorting the whole run archive.
fn has_any_run(workspace: &Workspace) -> bool {
    let Ok(entries) = fs::read_dir(workspace.state.join("runs")) else {
        return false;
    };
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let name = entry.file_name();
        let Some(id) = name.to_str() else {
            continue;
        };
        if !valid_run_id(id) {
            continue;
        }
        let directory = entry.path();
        match open_regular(&directory.join("record.json")) {
            Ok(file) => {
                if serde_json::from_reader::<_, SummaryRecord>(BufReader::new(file))
                    .is_ok_and(|record| record.id == id)
                {
                    return true;
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                if fs::metadata(directory.join("stdout"))
                    .and_then(|meta| meta.modified())
                    .is_ok()
                {
                    return true;
                }
            }
            Err(_) => {}
        }
    }
    false
}

/// Recent runs, inspected source and the last pack, with stale source marked.
/// Returns `None` inside the text when the project has no recorded activity.
fn activity_text(workspace: &Workspace, cap: usize) -> Result<String> {
    let mut report = Report::new(cap);
    let activity: Activity = get_or_warn(&workspace.state.join("activity.json"));
    let justless = workspace.justless();
    let mut has_runs = false;
    let mut redactor: Option<Option<&'static justless_core::redact::Redactor>> = None;
    let mut digests: HashMap<String, Option<String>> = HashMap::new();
    for run in records(workspace, false)?.take(5) {
        let run = run?;
        has_runs = true;
        report.line(format!(
            "{} · {} · {}{}{}",
            run.id,
            command(&run),
            outcome(&run, &justless),
            if run.unchanged {
                " · unchanged output"
            } else {
                ""
            },
            run.summary
                .headline()
                .map(|h| {
                    match *redactor
                        .get_or_insert_with(|| justless_core::redact::for_workspace(workspace))
                    {
                        Some(redactor) => redactor.text(&h).into_owned(),
                        None => h,
                    }
                })
                .map(|h| format!(" · {}", justless_core::text::short(&h, 160)))
                .unwrap_or_default()
        ));
        for d in run.diagnostics.iter().take(2) {
            let stale = run
                .source_digests
                .get(&d.location.file)
                .is_some_and(|old| !current_cached(workspace, &mut digests, &d.location.file, old));
            report.line(format!(
                "  {}:{} -> {}{}",
                d.stream.name(),
                d.log_line,
                d.location,
                if stale { " [source changed]" } else { "" }
            ));
        }
    }
    // Source ranges and the last pack share the space the runs leave. The pack
    // keeps up to half of it, so neither list crowds out the other. A line that
    // does not fit whole is left out, and files are hashed only while their
    // lines can still fit.
    let room = report.left();
    let mut pack = Vec::new();
    let mut pack_bytes = 0;
    for (file, digest) in &activity.last_pack {
        if pack_bytes >= room {
            break;
        }
        let line = format!(
            "Last pack: {file}{}",
            if current_cached(workspace, &mut digests, file, digest) {
                ""
            } else {
                " [source changed]"
            }
        );
        pack_bytes += line.len() + 1;
        pack.push(line);
    }
    let reserve = pack_bytes.min(room / 2);
    let mut dropped = pack.len() < activity.last_pack.len();
    // Activity keeps the 32 most recent ranges and outlines, newest first.
    // Multiple non-outline `Read` ranges on the same file with the same
    // staleness coalesce onto one compact line (`Read file:10-40, 120-160`),
    // keeping each file's position at its most recent read and preserving
    // `[source changed]` accurately per range.
    if report.left() <= reserve {
        dropped |= !activity.reads.is_empty();
    } else {
        let items = coalesce_reads(workspace, &activity.reads, &mut digests);
        for item in items {
            if report.clipped {
                break;
            }
            let avail = report.left().saturating_sub(reserve);
            match item {
                ResumeRead::Outline {
                    file,
                    from,
                    to,
                    stale,
                } => {
                    let suffix = if stale { " [source changed]" } else { "" };
                    let line = if from > 0 {
                        format!("Outline {file}:{from}-{to}{suffix}")
                    } else {
                        format!("Outline {file}{suffix}")
                    };
                    if line.len() + 1 > avail {
                        dropped = true;
                        break;
                    }
                    report.line(line);
                }
                ResumeRead::Ranges {
                    file,
                    stale,
                    ranges,
                } => {
                    let full = format_read_ranges(file, &ranges, stale);
                    if full.len() < avail {
                        report.line(full);
                        continue;
                    }
                    // When the budget is too tight for every range on this file,
                    // keep as many newest ranges as fit and mark the rest clipped.
                    let fit = (1..ranges.len()).rev().find_map(|keep| {
                        let line = format_read_ranges(file, &ranges[..keep], stale);
                        (line.len() < avail).then_some(line)
                    });
                    if let Some(line) = fit {
                        report.line(line);
                    }
                    dropped = true;
                    break;
                }
            }
        }
    }
    for line in pack {
        if line.len() + 1 > report.left() {
            dropped = true;
            break;
        }
        report.line(line);
    }
    report.clipped |= dropped;
    if !has_runs && activity.reads.is_empty() && activity.last_pack.is_empty() {
        report.line("No recorded project activity yet.");
    }
    Ok(report.into_string())
}

enum ResumeRead<'a> {
    Outline {
        file: &'a str,
        from: usize,
        to: usize,
        stale: bool,
    },
    Ranges {
        file: &'a str,
        stale: bool,
        /// Inspected `(from, to)` line spans in newest-first order.
        ranges: Vec<(usize, usize)>,
    },
}

fn coalesce_reads<'a>(
    workspace: &Workspace,
    reads: &'a [Read],
    digests: &mut HashMap<String, Option<String>>,
) -> Vec<ResumeRead<'a>> {
    let mut items: Vec<ResumeRead<'a>> = Vec::new();
    let mut groups: HashMap<(&'a str, bool), usize> = HashMap::new();
    for read in reads.iter().take(32) {
        let stale = !current_cached(workspace, digests, &read.file, &read.digest);
        if read.outline {
            items.push(ResumeRead::Outline {
                file: &read.file,
                from: read.from,
                to: read.to,
                stale,
            });
            continue;
        }
        let key = (read.file.as_str(), stale);
        if let Some(&index) = groups.get(&key) {
            if let ResumeRead::Ranges { ranges, .. } = &mut items[index]
                && !ranges.contains(&(read.from, read.to))
            {
                ranges.push((read.from, read.to));
            }
        } else {
            groups.insert(key, items.len());
            items.push(ResumeRead::Ranges {
                file: &read.file,
                stale,
                ranges: vec![(read.from, read.to)],
            });
        }
    }
    items
}

fn format_read_ranges(file: &str, ranges: &[(usize, usize)], stale: bool) -> String {
    let mut sorted = ranges.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let mut out =
        String::with_capacity(6 + file.len() + sorted.len() * 12 + usize::from(stale) * 17);
    let _ = write!(out, "Read {file}:");
    for (i, (from, to)) in sorted.into_iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        let _ = write!(out, "{from}-{to}");
    }
    if stale {
        out.push_str(" [source changed]");
    }
    out
}

fn current_cached(
    workspace: &Workspace,
    cache: &mut HashMap<String, Option<String>>,
    file: &str,
    old: &str,
) -> bool {
    if let Some(cached) = cache.get(file) {
        return cached.as_deref() == Some(old);
    }
    let digest = workspace
        .source_path(file)
        .ok()
        .and_then(|p| fs::read(p).ok())
        .map(|b| capture::source_digest(&b));
    let matches = digest.as_deref() == Some(old);
    cache.insert(file.to_owned(), digest);
    matches
}

/// `justless` starts the command that replays an unfinished run.
fn outcome(run: &Run, justless: &str) -> String {
    if run.unfinished {
        format!("unfinished, output so far in {justless} log")
    } else {
        // A run the Bash post-command hook recorded from a pipe or a list holds the
        // whole line's status, and says so.
        format!(
            "exit {}",
            justless_core::text::exit_status_label(
                run.status,
                &run.note,
                &run.label,
                !run.pieces.is_empty()
            )
        )
    }
}

/// How long a run directory without a record or a lock can still be starting.
/// Justless locks a new run before it writes the run's first record.
const STARTING_MS: u64 = 60 * 1000;
/// How long an unfinished run without a lock file, recorded where locks are
/// unavailable or by an earlier Justless, counts as still in progress.
const UNLOCKED_MS: u64 = 24 * 60 * 60 * 1000;

/// Whether another Justless process is still recording this run. That process
/// holds the run's lock for as long as it lives, so a free lock means it was killed
/// and the run is pruned like any other. A finished run has no lock file.
fn in_flight(directory: &std::path::Path, age_ms: u64) -> bool {
    #[derive(Deserialize)]
    struct State {
        #[serde(default)]
        unfinished: bool,
    }
    let record = directory.join("record.json");
    match capture::recording(directory) {
        // The first record is written once the lock is held, so a free lock without
        // a record can belong to a run that is just starting.
        Some(recording) => recording || age_ms < STARTING_MS && !record.exists(),
        // Only a recent run can still be in progress, so older records stay unread.
        None => {
            age_ms < UNLOCKED_MS
                && match open_regular(&record) {
                    Ok(mut file) => {
                        let mut head = Vec::new();
                        if io::Read::read_to_end(
                            &mut io::Read::take(&mut file, INLINE_RECORD_CAP),
                            &mut head,
                        )
                        .is_err()
                        {
                            return false;
                        }
                        // Finished records omit `unfinished` (`skip_serializing_if = Not::not`),
                        // so a fast byte check skips JSON parsing for finished runs.
                        if (head.len() as u64) < INLINE_RECORD_CAP {
                            head.windows(12).any(|w| w == b"\"unfinished\"")
                                && serde_json::from_slice::<State>(&head)
                                    .is_ok_and(|state| state.unfinished)
                        } else {
                            open_regular(&record)
                                .ok()
                                .and_then(|f| {
                                    serde_json::from_reader::<_, State>(BufReader::new(f)).ok()
                                })
                                .is_some_and(|state| state.unfinished)
                        }
                    }
                    Err(_) => age_ms < STARTING_MS,
                }
        }
    }
}

struct Stored {
    id: String,
    modified: u64,
    referenced: bool,
    files: Vec<(u64, u64, u64)>,
}

const PRUNE_STATE: &str = "prune-state.json";
/// Small caps (tight budgets or tests) always run an exact full scan, which is
/// already sub-millisecond with only a handful of runs.
const FAST_PRUNE_MIN_RUNS: usize = 16;
const FAST_PRUNE_MIN_BYTES: u64 = 1024 * 1024;
/// Re-audit exact disk usage at least this often even while under the limits.
const PRUNE_AUDIT_INTERVAL: usize = 64;
/// Maximum oldest removable runs cached in `prune-state.json` for O(1) steady-state eviction.
const PRUNE_QUEUE_CAP: usize = PRUNE_AUDIT_INTERVAL;
/// Per-run upper-bound headroom for metadata files (`record.json`, `replays.json`,
/// `recalls.json`) beyond raw stream lengths.
const PRUNE_META_HEADROOM: u64 = 4096;

#[derive(Default, Serialize, Deserialize)]
struct PruneState {
    upper_bytes: u64,
    known_dirs: usize,
    runs_since_audit: usize,
    in_flight: bool,
    /// Bounded tail of oldest removable kept `(id, exclusive_bytes)` from the
    /// last full `prune()`, stored newest-to-oldest so `.pop()` yields the single
    /// oldest removable candidate in O(1). Only non-`current`, non-baseline runs
    /// enter this queue.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    oldest: Vec<(String, u64)>,
}

fn valid_run_dir_name(id: &str) -> bool {
    if !id.starts_with("run-") || id.len() <= "run-".len() {
        return false;
    }
    let mut components = std::path::Path::new(id).components();
    matches!(components.next(), Some(std::path::Component::Normal(_)))
        && components.next().is_none()
}

fn load_prune_state(workspace: &Workspace) -> Option<PruneState> {
    let bytes = justless_core::text::read_regular(&workspace.state.join(PRUNE_STATE)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn save_prune_state(workspace: &Workspace, state: &PruneState) {
    if let Ok(bytes) = serde_json::to_vec(state) {
        let _ = fs::write(workspace.state.join(PRUNE_STATE), bytes);
    }
}

/// Amortized retention check called after recording a single run under
/// `capture.lock`. Skips the O(N_runs + N_baselines) disk scan when:
/// - `dir_count <= max_runs` and `next_bytes <= max_bytes`, or
/// - `dir_count == max_runs + 1` and `next_bytes <= max_bytes`, evicting the
///   single oldest cached removable run in O(1) syscalls after verifying it is
///   not `current`, is a real directory, and is not in-flight (non-baseline was
///   verified at the last audit, and `capture` only ever points baselines at
///   newly created runs).
///
/// Falls back to a full `prune()` every `PRUNE_AUDIT_INTERVAL` runs, whenever
/// the cached queue empties, or whenever any bound or check cannot be verified.
pub fn prune_after_run(
    workspace: &Workspace,
    current: &str,
    added_bytes: u64,
    drained: bool,
    max_runs: usize,
    max_bytes: u64,
) -> usize {
    let runs = workspace.state.join("runs");
    if !drained
        && max_runs >= FAST_PRUNE_MIN_RUNS
        && max_bytes >= FAST_PRUNE_MIN_BYTES
        && let Some(mut state) = load_prune_state(workspace)
        && !state.in_flight
        && state.runs_since_audit < PRUNE_AUDIT_INTERVAL
        && let Ok(entries) = fs::read_dir(&runs)
    {
        let dir_count = entries
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .is_some_and(|n| n.starts_with("run-"))
                    && entry.file_type().is_ok_and(|t| t.is_dir())
            })
            .count();
        let added = added_bytes.saturating_add(PRUNE_META_HEADROOM);
        let next_bytes = state.upper_bytes.saturating_add(added);
        if dir_count <= max_runs
            && dir_count == state.known_dirs.saturating_add(1)
            && next_bytes <= max_bytes
        {
            state.upper_bytes = next_bytes;
            state.known_dirs = dir_count;
            state.runs_since_audit += 1;
            save_prune_state(workspace, &state);
            return 0;
        }
        if dir_count == max_runs.saturating_add(1)
            && dir_count == state.known_dirs.saturating_add(1)
            && next_bytes <= max_bytes
            && let Some((evict_id, evict_bytes)) = state.oldest.pop()
            && evict_id != current
            && valid_run_dir_name(&evict_id)
        {
            let candidate = runs.join(&evict_id);
            if fs::symlink_metadata(&candidate).is_ok_and(|meta| meta.is_dir()) {
                let now = now_ms();
                let modified = fs::metadata(candidate.join("record.json"))
                    .or_else(|_| fs::metadata(&candidate))
                    .and_then(|meta| meta.modified())
                    .map_or(now, millis);
                if !in_flight(&candidate, now.saturating_sub(modified))
                    && fs::remove_dir_all(&candidate).is_ok()
                {
                    state.upper_bytes = next_bytes.saturating_sub(evict_bytes);
                    state.known_dirs = max_runs;
                    state.runs_since_audit += 1;
                    save_prune_state(workspace, &state);
                    return 1;
                }
            }
        }
    }
    prune(workspace, current, max_runs, max_bytes)
}

/// Delete the oldest runs beyond `max_runs` or `max_bytes`. The current run and runs
/// that another live Justless process is still recording are always kept, and runs
/// that a rerun compares against go last. The caller holds the capture lock.
/// Returns the number of deleted runs.
pub fn prune(workspace: &Workspace, current: &str, max_runs: usize, max_bytes: u64) -> usize {
    let runs = workspace.state.join("runs");
    let Ok(entries) = fs::read_dir(&runs) else {
        return 0;
    };
    let baselines: BTreeMap<String, Vec<std::path::PathBuf>> =
        fs::read_dir(workspace.state.join("baselines"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| {
                let id = io::read_to_string(open_regular(&entry.path()).ok()?).ok()?;
                Some((id.trim().to_owned(), entry.path()))
            })
            .fold(BTreeMap::new(), |mut map, (id, path)| {
                map.entry(id).or_default().push(path);
                map
            });
    let now = now_ms();
    let mut stored = Vec::new();
    let mut in_flight_count = 0usize;
    for entry in entries.flatten() {
        let id = entry.file_name().to_string_lossy().into_owned();
        if !id.starts_with("run-") || !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let directory = entry.path();
        let modified = fs::metadata(directory.join("record.json"))
            .or_else(|_| fs::metadata(&directory))
            .and_then(|meta| meta.modified())
            .map_or(now, millis);
        if id != current && in_flight(&directory, now.saturating_sub(modified)) {
            in_flight_count += 1;
            continue;
        }
        let files = fs::read_dir(&directory)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|file| file.metadata().ok())
            .map(|meta| file_identity(&meta))
            .collect();
        stored.push(Stored {
            referenced: baselines.contains_key(&id),
            id,
            modified,
            files,
        });
    }
    // Keep the current run, then runs that reruns compare against, then the newest.
    stored.sort_by_key(|run| {
        (
            run.id != current,
            !run.referenced,
            std::cmp::Reverse(run.modified),
        )
    });
    // Files that kept runs hold. A file shared through hard links stays on disk while
    // any kept run links it, so it counts once, against the first run kept with it.
    // A deleted run holds nothing, so an older run that shares its file pays for it.
    let mut held = std::collections::BTreeSet::new();
    let mut removable = Vec::new();
    let (mut count, mut bytes, mut deleted) = (0usize, 0u64, 0usize);
    for run in stored {
        let added: Vec<_> = run
            .files
            .iter()
            .filter(|(device, inode, _)| *inode == 0 || !held.contains(&(*device, *inode)))
            .collect();
        let size: u64 = added.iter().map(|(_, _, size)| size).sum();
        let keep =
            run.id == current || (count < max_runs && bytes.saturating_add(size) <= max_bytes);
        if !keep && fs::remove_dir_all(runs.join(&run.id)).is_ok() {
            deleted += 1;
            for baseline in baselines.get(&run.id).into_iter().flatten() {
                let _ = fs::remove_file(baseline);
            }
            continue;
        }
        count += 1;
        bytes = bytes.saturating_add(size);
        held.extend(added.iter().map(|(device, inode, _)| (*device, *inode)));
        if keep && run.id != current && !run.referenced {
            removable.push((run.id, size));
        }
    }
    let start = removable.len().saturating_sub(PRUNE_QUEUE_CAP);
    let oldest = removable.split_off(start);
    save_prune_state(
        workspace,
        &PruneState {
            upper_bytes: bytes,
            known_dirs: count + in_flight_count,
            runs_since_audit: 0,
            in_flight: in_flight_count > 0,
            oldest,
        },
    );
    deleted
}

fn file_identity(meta: &fs::Metadata) -> (u64, u64, u64) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), meta.ino(), meta.len())
    }
    #[cfg(not(unix))]
    {
        (0, 0, meta.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::SystemTime;
    use tempfile::TempDir;

    fn temp_workspace() -> (TempDir, Workspace) {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let ws = Workspace::discover(Some(&root)).unwrap();
        (dir, ws)
    }

    /// Pruning read the record of each recent run without a lock, which blocked
    /// every `justless run` for good when that record was a named pipe.
    #[cfg(unix)]
    #[test]
    fn prune_skips_a_run_record_that_is_a_named_pipe() {
        let (_dir, ws) = temp_workspace();
        let record = ws.state.join("runs/run-fifo/record.json");
        fs::create_dir_all(record.parent().unwrap()).unwrap();
        let made = std::process::Command::new("mkfifo")
            .arg(&record)
            .status()
            .unwrap();
        assert!(made.success());
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(prune(&ws, "run-current", 0, 0));
        });
        let pruned = receiver.recv_timeout(std::time::Duration::from_secs(30));
        if pruned.is_err() {
            // A writer releases the blocked open, so the thread ends.
            drop(fs::OpenOptions::new().write(true).open(&record));
            panic!("prune blocked on a named pipe");
        }
    }

    #[test]
    fn outline_hint_fires_once_on_a_sessions_third_distinct_range_of_a_large_file() {
        let (_dir, ws) = temp_workspace();
        let big = (300, 9000);
        let hint = |session: &str, file: &str, ranges: &str, size: (usize, usize)| {
            should_hint_outline(&ws, session, file, ranges, size)
        };
        // A range read again, another session and another file count apart.
        assert!(!hint("s1", "src/big.rs", "10-40", big));
        assert!(!hint("s1", "src/big.rs", "10-40", big));
        assert!(!hint("s1", "src/big.rs", "41-80", big));
        assert!(!hint("s2", "src/big.rs", "81-120", big));
        assert!(!hint("s1", "src/other.rs", "1-30", big));
        // The third distinct range calls for it, once.
        assert!(hint("s1", "src/big.rs", "81-120", big));
        for ranges in ["121-160", "10-40", "81-120", "+200"] {
            assert!(!hint("s1", "src/big.rs", ranges, big), "{ranges}");
        }
        assert!(!hint("s2", "src/big.rs", "10-40", big));
        assert!(hint("s2", "src/big.rs", "+5", big));
        // A file of 150 lines or 6 KiB is large enough, and a smaller one is not.
        for (session, size, fires) in [
            ("a", (149, 6143), false),
            ("b", (150, 10), true),
            ("c", (3, 6144), true),
        ] {
            assert!(!hint(session, "x.rs", "1-10", size));
            assert!(!hint(session, "x.rs", "11-20", size));
            assert_eq!(hint(session, "x.rs", "21-30", size), fires, "{session}");
        }
        // Never after an outline of the file: `read --outline`, also of an earlier
        // version or in another session, or a Claude Code Read outline. A range
        // outline is not one.
        saw_outline_measured(&ws, "src/outlined.rs", "old".into(), 9000, 400);
        saw_outline(&ws, "src/read.rs", "digest".into());
        saw_range(&ws, "src/ranged.rs", 1, 90, "digest".into(), true);
        for file in ["src/outlined.rs", "src/read.rs", "src/ranged.rs"] {
            let hints: Vec<bool> = ["1-10", "11-20", "21-30", "31-40"]
                .into_iter()
                .map(|ranges| hint("s3", file, ranges, big))
                .collect();
            let fires = file == "src/ranged.rs";
            assert_eq!(hints, [false, false, fires, false], "{file}");
        }
    }

    #[test]
    fn outline_hint_state_loads_from_older_activity_and_stays_bounded() {
        let (_dir, ws) = temp_workspace();
        ws.prepare_state().unwrap();
        let path = ws.state.join("activity.json");
        // A file written before the outline hint existed.
        fs::write(
            &path,
            r#"{"bypasses":{"cat a.rs":2},"reads":[],"repeat_reads":4}"#,
        )
        .unwrap();
        for ranges in ["1-10", "11-20"] {
            assert!(!should_hint_outline(&ws, "s", "a.rs", ranges, (200, 0)));
        }
        let before = fs::read_to_string(&path).unwrap();
        let activity: serde_json::Value = serde_json::from_str(&before).unwrap();
        assert_eq!(activity["bypasses"]["cat a.rs"], 2);
        assert_eq!(activity["repeat_reads"], 4);
        assert_eq!(
            activity["range_reads"],
            serde_json::json!([{"session": "s", "files": [{"file": "a.rs", "ranges": ["1-10", "11-20"]}]}])
        );
        assert!(should_hint_outline(&ws, "s", "a.rs", "21-30", (200, 0)));
        // Small files are not tracked, and only the latest sessions and files are.
        for session in 0..HINT_SESSIONS + 3 {
            for file in 0..HINT_FILES + 3 {
                let file = format!("f{file}.rs");
                should_hint_outline(&ws, &session.to_string(), &file, "1-2", (1, 1));
                should_hint_outline(&ws, &session.to_string(), &file, "1-2", (500, 0));
            }
        }
        let activity: Activity = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(activity.range_reads.len(), HINT_SESSIONS);
        assert_eq!(
            activity.range_reads[0].session,
            (HINT_SESSIONS + 2).to_string()
        );
        assert!(
            activity
                .range_reads
                .iter()
                .all(|session| session.files.len() == HINT_FILES)
        );
        assert_eq!(
            activity.range_reads[0].files[0].file,
            format!("f{}.rs", HINT_FILES + 2)
        );
    }

    #[test]
    fn outline_hint_is_one_line_of_at_most_110_bytes() {
        let (_dir, ws) = temp_workspace();
        fs::create_dir_all(ws.root.join(".git")).unwrap();
        fs::create_dir_all(ws.root.join("web")).unwrap();
        let at_root = ws.working_in(&ws.root);
        let below = ws.working_in(&ws.root.join("web"));
        let generic = "justless: 3 range reads of one file; try `justless read FILE --outline` or `justless query SYM`.";
        // Each shorter form drops what fits least: the name, then the size, then
        // the query, then the path.
        for (file, lines, expected) in [
            (
                "a.rs",
                300,
                "justless: 3 range reads of a.rs (300 lines); try `justless read a.rs --outline` or `justless query SYM`.",
            ),
            (
                "src/lib/cart.ts",
                1200,
                "justless: 3 range reads (1200 lines); try `justless read src/lib/cart.ts --outline` or `justless query SYM`.",
            ),
            (
                "-notes.md",
                400,
                "justless: 3 range reads (400 lines); try `justless read ./-notes.md --outline` or `justless query SYM`.",
            ),
            (
                "src/components/Button.tsx",
                1200,
                "justless: 3 range reads; try `justless read src/components/Button.tsx --outline` or `justless query SYM`.",
            ),
            (
                "web/src/components/forms/CheckoutForm.tsx",
                800,
                "justless: 3 range reads; try `justless read web/src/components/forms/CheckoutForm.tsx --outline`.",
            ),
            (
                "my docs/x.md",
                400,
                "justless: 3 range reads (400 lines); try `justless read 'my docs/x.md' --outline` or `justless query SYM`.",
            ),
            (&format!("src/{}.rs", "x".repeat(90)), 9000, generic),
        ] {
            let hint = outline_hint(&at_root, file, lines);
            assert_eq!(hint, expected, "{file}");
            assert!(hint.len() <= 110, "{hint}");
        }
        // Below the root the commands need `--root`, which leaves room only for the
        // outline command, or with a long root for none.
        let root = justless_core::workspace::shell_quote(&ws.root);
        let hint = outline_hint(&below, "a.rs", 300);
        let outline =
            format!("justless: 3 range reads; try `justless --root {root} read a.rs --outline`.");
        let expected = if outline.len() <= 110 {
            &outline
        } else {
            generic
        };
        assert_eq!(hint, expected);
    }

    #[test]
    fn resume_coalesces_same_file_ranges_preserving_recency_and_staleness() {
        let (_dir, ws) = temp_workspace();
        let agents_body = "fn a() {}\n".repeat(500);
        let history_body = "fn h() {}\n".repeat(100);
        fs::create_dir_all(ws.root.join("src")).unwrap();
        fs::write(ws.root.join("src/agents.rs"), &agents_body).unwrap();
        fs::write(ws.root.join("src/history.rs"), &history_body).unwrap();
        let agents_digest = capture::source_digest(agents_body.as_bytes());
        let history_digest = capture::source_digest(history_body.as_bytes());

        // Older stale ranges, an outline, another file, and three current ranges
        // on `src/agents.rs` (interleaved with `src/history.rs`).
        saw_source(&ws, "src/agents.rs", 60, 80, "old-digest".into());
        saw_source(&ws, "src/agents.rs", 1, 5, "old-digest".into());
        saw_outline(&ws, "src/agents.rs", agents_digest.clone());
        saw_source(&ws, "src/agents.rs", 10, 40, agents_digest.clone());
        saw_source(&ws, "src/history.rs", 5, 20, history_digest);
        saw_source(&ws, "src/agents.rs", 120, 160, agents_digest.clone());
        saw_source(&ws, "src/agents.rs", 400, 440, agents_digest);

        let text = resume_text(&ws, 4000).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines,
            vec![
                "Read src/agents.rs:10-40, 120-160, 400-440",
                "Read src/history.rs:5-20",
                "Outline src/agents.rs",
                "Read src/agents.rs:1-5, 60-80 [source changed]",
            ],
            "{text}"
        );
    }

    #[test]
    fn resume_coalescing_frees_budget_and_trims_oldest_ranges_when_tight() {
        let (_dir, ws) = temp_workspace();
        fs::create_dir_all(ws.root.join("src")).unwrap();
        let body = "pub fn line() {}\n".repeat(1000);
        for name in ["alpha_module.rs", "beta_module.rs", "gamma_module.rs"] {
            let path = format!("src/{name}");
            fs::write(ws.root.join(&path), &body).unwrap();
            let digest = capture::source_digest(body.as_bytes());
            for block in 0..8 {
                let from = block * 50 + 1;
                let to = from + 30;
                saw_source(&ws, &path, from, to, digest.clone());
            }
        }

        // 24 distinct ranges across 3 files collapse to 3 lines, well under 1800 bytes.
        let text = resume_text(&ws, 1800).unwrap();
        assert!(text.len() <= 1800, "len={}", text.len());
        assert!(!text.contains("[context budget reached]"), "{text}");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3, "{text}");
        assert!(lines[0].starts_with("Read src/gamma_module.rs:1-31, 51-81, "));
        assert!(lines[2].starts_with("Read src/alpha_module.rs:1-31, 51-81, "));

        // Under a tight cap smaller than a full 8-range line, keep newest ranges
        // that fit and emit the budget marker instead of dropping the whole file.
        let tight = resume_text(&ws, 85).unwrap();
        assert!(tight.len() <= 85, "tight len={}: {tight}", tight.len());
        assert!(tight.contains("Read src/gamma_module.rs:"), "{tight}");
        assert!(tight.contains("351-381"), "newest range missing: {tight}");
        assert!(tight.ends_with("[context budget reached]\n"), "{tight}");
    }

    #[test]
    fn label_unwraps_wave2_wrappers_and_keeps_allowlisted_subcommands() {
        for (words, expected) in [
            (&["timeout", "60", "cargo", "test"][..], "cargo test"),
            (&["nice", "-n", "5", "bazel", "test", "//..."], "bazel test"),
            (&["stdbuf", "-oL", "zig", "build"], "zig build"),
            (
                &["env", "RUST_BACKTRACE=1", "podman", "images"],
                "podman images",
            ),
            (
                &["python3", "-m", "unittest", "discover"],
                "python3 -m unittest",
            ),
            (&["python", "-m", "pytest", "tests/"], "python -m pytest"),
            (
                &["kubectl", "get", "events", "-n", "secret-ns"],
                "kubectl get events",
            ),
            (
                &["kubectl", "get", "svc", "my-secret-svc"],
                "kubectl get svc",
            ),
            (&["kubectl", "get", "secrets", "my-secret"], "kubectl get"),
            (&["sh", "-c", "echo secret-arg"], "sh"),
        ] {
            assert_eq!(label(words), expected, "{words:?}");
        }
    }

    #[test]
    fn label_handles_cargo_toolchains_js_workspaces_compose_and_modern_clis() {
        assert!(
            SUBCOMMANDS.windows(2).all(|w| w[0] < w[1]),
            "SUBCOMMANDS must stay strictly alphabetically sorted"
        );
        assert!(
            COMPOSE_SUBCOMMANDS.windows(2).all(|w| w[0] < w[1]),
            "COMPOSE_SUBCOMMANDS must stay strictly alphabetically sorted"
        );

        for (words, expected) in [
            // Cargo +toolchain and safe global flags
            (&["cargo", "+nightly", "fmt", "--all"][..], "cargo fmt"),
            (
                &["cargo", "+1.91.0", "clippy", "--all-targets"],
                "cargo clippy",
            ),
            (
                &[
                    "cargo",
                    "+nightly-2026-01-01",
                    "-Z",
                    "unstable-options",
                    "test",
                ],
                "cargo test",
            ),
            (&["cargo", "--color", "always", "fmt"], "cargo fmt"),
            (
                &["cargo", "--color=never", "-q", "--locked", "build"],
                "cargo build",
            ),
            (&["cargo", "-Zunstable-options", "check"], "cargo check"),
            (&["cargo", "+../evil", "fmt"], "cargo"),
            (&["cargo", "-Z", "fmt"], "cargo"),
            (&["cargo", "--color", "bad", "fmt"], "cargo"),
            // JS workspace flags (never leaking package or directory names)
            (
                &["pnpm", "--filter", "@secret-org/web", "test"],
                "pnpm test",
            ),
            (&["pnpm", "-F", "packages/api", "build"], "pnpm build"),
            (&["pnpm", "-r", "lint"], "pnpm lint"),
            (
                &["pnpm", "-F", "web", "run", "my-secret-script"],
                "pnpm run",
            ),
            (&["npm", "--prefix", "web", "test"], "npm test"),
            (&["npm", "-w", "@acme/app", "ci"], "npm ci"),
            (&["npm", "--workspaces", "run", "secret"], "npm run"),
            (&["yarn", "--cwd", "app", "build"], "yarn build"),
            (&["yarn", "workspace", "@acme/app", "test"], "yarn test"),
            (&["pnpm", "-C", "/tmp", "test"], "pnpm"),
            (&["npm", "--prefix", "../outside", "test"], "npm"),
            (&["yarn", "--cwd", "/etc", "build"], "yarn"),
            (&["yarn", "workspace", "../outside", "test"], "yarn"),
            (&["yarn", "workspace"], "yarn"),
            // Docker / Podman compose allowlisted subcommands
            (&["docker", "compose", "ps", "-a"], "docker compose ps"),
            (
                &[
                    "docker",
                    "compose",
                    "-f",
                    "compose.yml",
                    "-p",
                    "myproj",
                    "logs",
                    "--tail",
                    "50",
                    "secret-svc",
                ],
                "docker compose logs",
            ),
            (
                &["podman", "compose", "up", "-d", "secret-svc"],
                "podman compose up",
            ),
            (
                &["docker", "compose", "exec", "-T", "secret-svc", "env"],
                "docker compose exec",
            ),
            (
                &["docker", "compose", "exec", "-T", "web", "pytest"],
                "pytest",
            ),
            (&["docker", "compose", "secret-service"], "docker compose"),
            (
                &["docker", "compose", "-f", "../outside.yml", "ps"],
                "docker compose",
            ),
            // Modern dev CLIs with strict subcommands
            (&["glab", "mr", "list"], "glab mr"),
            (&["just", "test"], "just test"),
            (&["mise", "install", "node@22"], "mise install"),
            (&["jj", "status"], "jj status"),
            (&["terragrunt", "plan"], "terragrunt plan"),
            (&["pulumi", "preview", "--stack", "prod"], "pulumi preview"),
            (&["turbo", "run", "build"], "turbo run"),
            (&["nx", "affected", "-t", "test"], "nx affected"),
            (&["biome", "check", "src/"], "biome check"),
            (&["prisma", "migrate", "deploy"], "prisma migrate"),
            (&["alembic", "upgrade", "head"], "alembic upgrade"),
            (&["wrangler", "deploy", "--env", "prod"], "wrangler deploy"),
            (&["flyctl", "status", "-a", "secret-app"], "flyctl status"),
            (&["maturin", "develop", "--release"], "maturin develop"),
            (&["pre-commit", "run", "--all-files"], "pre-commit run"),
            (&["kustomize", "build", "overlays/prod"], "kustomize build"),
            (&["trivy", "image", "secret:latest"], "trivy image"),
            (&["nerdctl", "ps", "-a"], "nerdctl ps"),
            (
                &["skopeo", "inspect", "docker://secret/img"],
                "skopeo inspect",
            ),
            // Privacy: non-subcommand tools and non-subword tokens never leak
            (&["psql", "prod-secret-db"], "psql"),
            (&["ssh", "prod-secret-host"], "ssh"),
            (&["curl", "https://secret.internal/token"], "curl"),
            (&["mysql", "billing"], "mysql"),
            (&["just", "../secret-path"], "just"),
            (&["glab", "TOKEN_ABC123"], "glab"),
        ] {
            assert_eq!(label(words), expected, "{words:?}");
        }
    }

    #[test]
    fn deltas_and_observations_summaries_measure_bytes_and_label_estimates() {
        let (_dir, ws) = temp_workspace();
        saw_delta(&ws, 3, 12_000, 1_500);
        let deltas = deltas_summary(&ws);
        assert_eq!(deltas.views, 3);
        assert_eq!(deltas.saved_bytes(), 10_500);
        let deltas_json = deltas.json();
        assert_eq!(deltas_json["saved_bytes"], 10_500);
        assert!(deltas_json["estimated_tokens_saved"].as_u64().unwrap() > 0);
        let deltas_line = deltas.line();
        assert!(deltas_line.contains("Changed since read: 3 view(s)"));
        assert!(deltas_line.contains("estimated at"));
        assert!(!deltas_line.contains("÷ 4"));

        // Write two valid 64-hex observation archives plus decoy entries that must be ignored.
        let obs_dir = ws.state.join("observations");
        fs::create_dir_all(obs_dir.join("nested")).unwrap();
        let id_a = format!("{}.json", "a".repeat(64));
        let id_b = format!("{}.json", "1".repeat(64));
        fs::write(obs_dir.join(id_a), "x".repeat(4_096)).unwrap();
        fs::write(obs_dir.join(id_b), "y".repeat(2_048)).unwrap();
        fs::write(obs_dir.join("not-a-hash.json"), "z".repeat(9_999)).unwrap();
        fs::write(
            obs_dir
                .join("nested")
                .join(format!("{}.json", "b".repeat(64))),
            "w",
        )
        .unwrap();

        recalled_archive(&ws, 1_024, false);
        let recalls = archive_recalls(&ws.state, 0);
        assert_eq!(recalls.count, 1);
        assert_eq!(recalls.bytes, 1_024);

        let obs = observations_summary(&ws);
        assert_eq!(obs.archived_results, 2);
        assert_eq!(obs.archived_bytes, 6_144);
        let obs_json = obs.json(&recalls);
        assert_eq!(obs_json["archived_results"], 2);
        assert_eq!(obs_json["archived_bytes"], 6_144);
        assert_eq!(obs_json["recalled_bytes"], 1_024);
        assert_eq!(obs_json["net_archived_bytes"], 5_120);
        let obs_line = obs.line(&recalls);
        assert!(obs_line.contains("Archived tool results: 2 result(s) (6.0 KB"));
        assert!(obs_line.contains("1.0 KB recalled (5.0 KB net)"));
        assert!(obs_line.contains("estimated at"));
        assert!(!obs_line.contains("÷ 4"));
    }

    #[test]
    fn summary_has_activity_and_records_honor_windows_and_skip_corrupt_runs() {
        let (_dir, ws) = temp_workspace();
        assert!(!has_activity(&ws));

        let runs_dir = ws.state.join("runs");
        fs::create_dir_all(&runs_dir).unwrap();

        // Corrupt and partial records alone must not count as activity.
        for (id, body) in [
            ("run-empty", ""),
            (
                "run-partial",
                r#"{"id":"run-partial","status":0,"completed_ms":99999999999999}"#,
            ),
        ] {
            let d = runs_dir.join(id);
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("record.json"), body).unwrap();
        }
        assert!(!has_activity(&ws));

        let now = now_ms();
        let since = now.saturating_sub(7 * 86_400_000);
        let write_run = |id: &str, completed_ms: u64, raw: u64, preview: usize, stdout: &str| {
            let d = runs_dir.join(id);
            fs::create_dir_all(&d).unwrap();
            let rec = serde_json::json!({
                "id": id,
                "status": 0,
                "raw_bytes": raw,
                "preview_bytes": preview,
                "footer_bytes": 0,
                "completed_ms": completed_ms,
                "family": "cargo test",
                "diagnostics": [],
                "source_digests": {},
            });
            let path = d.join("record.json");
            fs::write(&path, rec.to_string()).unwrap();
            fs::write(d.join("stdout"), stdout).unwrap();
            fs::write(d.join("stderr"), "").unwrap();
            path
        };

        // 1. Synthetic old completed_ms with fresh mtime: must still be excluded by since_ms.
        write_run("run-synthold", 1_000, 10_000, 500, "old\n");

        // 2. Old run with old mtime (> 14 days ago): skipped by mtime pre-filter.
        let old_path = write_run(
            "run-aged",
            now.saturating_sub(14 * 86_400_000),
            10_000,
            500,
            "aged\n",
        );
        let aged_time = SystemTime::now() - std::time::Duration::from_secs(14 * 86_400);
        fs::File::options()
            .write(true)
            .open(&old_path)
            .unwrap()
            .set_modified(aged_time)
            .unwrap();

        // 3. Recent uncompacted run (zero saved, zero net).
        write_run("run-small", now - 2_000, 128, 128, "small\n");

        // 4. Recent compacted code run (newest completed_ms, but backdated mtime by 100s).
        let code_sample = "pub fn value() -> usize { 42 }\n".repeat(40);
        let newest_path = write_run(
            "run-newest",
            now - 1_000,
            code_sample.len() as u64,
            100,
            &code_sample,
        );
        let backdated = SystemTime::now() - std::time::Duration::from_secs(100);
        fs::File::options()
            .write(true)
            .open(&newest_path)
            .unwrap()
            .set_modified(backdated)
            .unwrap();

        assert!(has_activity(&ws));

        // `records` must still order strictly by completed_ms despite backdated mtime.
        let ordered: Vec<String> = records(&ws, false)
            .unwrap()
            .map(|r| r.unwrap().id)
            .collect();
        assert_eq!(
            ordered,
            vec!["run-newest", "run-small", "run-aged", "run-synthold"]
        );

        // `summary` must count only the 2 in-window runs and classify code savings accurately.
        let sum = summary(&ws, since);
        assert_eq!(sum.runs, 2);
        assert_eq!(sum.raw_bytes, 128 + code_sample.len() as u64);
        assert_eq!(sum.preview_bytes, 128 + 100);
        assert_eq!(sum.saved_bytes(), code_sample.len() as u64 - 100);
        assert_eq!(
            sum.estimate.json()["code"]["saved_bytes"],
            code_sample.len() as u64 - 100
        );
    }

    #[test]
    fn archive_recalls_streams_jsonl_and_skips_corrupt_or_old_lines() {
        let (_dir, ws) = temp_workspace();
        ws.prepare_state().unwrap();
        let now = now_ms();
        let since = now.saturating_sub(10_000);
        let log = format!(
            "{{\"ms\":{},\"bytes\":999,\"proxy\":false}}\n\
             \n\
             {{\"ms\":{},\"bytes\":1200,\"proxy\":false}}\n\
             {{\"ms\":{},\"bytes\":truncated\n\
             {{\"ms\":{},\"bytes\":3400,\"proxy\":true}}\n",
            now.saturating_sub(60_000),
            now.saturating_sub(2_000),
            now.saturating_sub(1_000),
            now.saturating_sub(500),
        );
        fs::write(ws.state.join(ARCHIVE_RECALLS), log).unwrap();

        let recalls = archive_recalls(&ws.state, since);
        assert_eq!(recalls.count, 2);
        assert_eq!(recalls.bytes, 4_600);
        assert_eq!(recalls.proxy_bytes, 3_400);
    }

    #[test]
    fn referenced_file_bytes_rejects_intermediate_directory_symlinks() {
        let (_dir, ws) = temp_workspace();
        let outside = TempDir::new().unwrap();
        let outside_file = outside.path().join("outside.txt");
        fs::write(&outside_file, "x".repeat(4096)).unwrap();

        let alpha = "fn alpha() -> u32 { 1 }\n";
        fs::write(ws.root.join("alpha.rs"), alpha).unwrap();
        std::os::unix::fs::symlink(outside.path(), ws.root.join("symdir")).unwrap();
        std::os::unix::fs::symlink(&outside_file, ws.root.join("direct.txt")).unwrap();

        assert_eq!(
            referenced_file_bytes(
                &ws,
                [
                    "alpha.rs",
                    "symdir/outside.txt",
                    "direct.txt",
                    "../outside.txt",
                ]
            ),
            alpha.len() as u64
        );
    }

    #[test]
    fn prune_after_run_evicts_steady_state_in_o1_and_respects_baselines_and_invariants() {
        let (_dir, ws) = temp_workspace();
        ws.prepare_state().unwrap();
        let runs = ws.state.join("runs");
        let baselines = ws.state.join("baselines");
        fs::create_dir_all(&runs).unwrap();
        fs::create_dir_all(&baselines).unwrap();

        let max_runs = 20usize;
        let max_bytes = 2 * 1024 * 1024u64;
        let make_run = |idx: usize, payload_len: usize| -> String {
            let id = format!("run-{idx:04}");
            let dir = runs.join(&id);
            fs::create_dir_all(&dir).unwrap();
            let rec = dir.join("record.json");
            fs::write(&rec, format!(r#"{{"id":"{id}","status":0}}"#)).unwrap();
            fs::write(dir.join("stdout"), vec![b'a'; payload_len]).unwrap();
            // Space mtimes distinctly (oldest first) using filetime via touch-like order:
            // use File::set_modified (std in Rust 1.75+) for deterministic oldest ordering.
            let stamp =
                SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000 + idx as u64);
            fs::File::options()
                .write(true)
                .open(&rec)
                .unwrap()
                .set_modified(stamp)
                .unwrap();
            id
        };

        // Populate exactly `max_runs` runs, marking run-0001 as a baseline so it
        // must never be queued or evicted before unreferenced runs.
        for i in 1..=max_runs {
            make_run(i, 1024);
        }
        fs::write(baselines.join("b1"), "run-0001\n").unwrap();

        // Seed PruneState with a full audit.
        assert_eq!(prune(&ws, "run-0020", max_runs, max_bytes), 0);
        let state = load_prune_state(&ws).expect("prune state saved");
        assert_eq!(state.known_dirs, max_runs);
        assert_eq!(state.runs_since_audit, 0);
        // run-0001 (baseline) and run-0020 (current) must not be in the queue;
        // oldest removable at the back of `oldest` must be run-0002.
        assert!(!state.oldest.iter().any(|(id, _)| id == "run-0001"));
        assert!(!state.oldest.iter().any(|(id, _)| id == "run-0020"));
        assert_eq!(state.oldest.last().unwrap().0, "run-0002");

        // 1. Steady-state 1-for-1 eviction: adding 1 run hits `max_runs + 1`,
        //    evicts run-0002 via the O(1) fast path (runs_since_audit -> 1), and
        //    preserves baseline run-0001.
        let r21 = make_run(21, 1024);
        assert_eq!(
            prune_after_run(&ws, &r21, 1024, false, max_runs, max_bytes),
            1
        );
        assert!(!runs.join("run-0002").exists());
        assert!(runs.join("run-0001").exists());
        let state = load_prune_state(&ws).unwrap();
        assert_eq!(state.runs_since_audit, 1);
        assert_eq!(state.known_dirs, max_runs);
        assert_eq!(state.oldest.last().unwrap().0, "run-0003");

        // 2. If the next queued candidate is now in-flight (unfinished recent
        //    record), fast eviction refuses to delete it and falls back to full
        //    `prune()` (which resets `runs_since_audit` to 0 and protects it).
        let now_stamp = SystemTime::now();
        let rec3 = runs.join("run-0003/record.json");
        fs::write(&rec3, r#"{"id":"run-0003","unfinished":true}"#).unwrap();
        fs::File::options()
            .write(true)
            .open(&rec3)
            .unwrap()
            .set_modified(now_stamp)
            .unwrap();
        let r22 = make_run(22, 1024);
        // With 1 in-flight run + 20 finished runs, fast eviction refuses to
        // delete `run-0003` and falls back to full `prune()`, which protects
        // `run-0003`, keeps the 20 finished runs, and records `in_flight = true`.
        assert_eq!(
            prune_after_run(&ws, &r22, 1024, false, max_runs, max_bytes),
            0
        );
        assert!(runs.join("run-0003").exists(), "in-flight run must be kept");
        let state = load_prune_state(&ws).unwrap();
        assert_eq!(state.runs_since_audit, 0);
        assert!(state.in_flight);

        // Finish run-0003 and re-audit so all 21 are finished (1 evicted -> 20 kept).
        fs::write(&rec3, r#"{"id":"run-0003","status":0}"#).unwrap();
        fs::File::options()
            .write(true)
            .open(&rec3)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_003))
            .unwrap();
        assert_eq!(prune(&ws, &r22, max_runs, max_bytes), 1);
        assert!(!runs.join("run-0003").exists());

        // 3. Audit interval trigger: when `runs_since_audit == PRUNE_AUDIT_INTERVAL`,
        //    `prune_after_run` falls back to full `prune()` and resets to 0.
        let mut st = load_prune_state(&ws).unwrap();
        st.runs_since_audit = PRUNE_AUDIT_INTERVAL;
        save_prune_state(&ws, &st);
        let r23 = make_run(23, 1024);
        assert_eq!(
            prune_after_run(&ws, &r23, 1024, false, max_runs, max_bytes),
            1
        );
        let st = load_prune_state(&ws).unwrap();
        assert_eq!(st.runs_since_audit, 0);
        assert_eq!(st.known_dirs, max_runs);

        // 4. Empty queue trigger: falls back to full `prune()` and refills queue.
        let mut st = load_prune_state(&ws).unwrap();
        st.oldest.clear();
        st.runs_since_audit = 5;
        save_prune_state(&ws, &st);
        let r24 = make_run(24, 1024);
        assert_eq!(
            prune_after_run(&ws, &r24, 1024, false, max_runs, max_bytes),
            1
        );
        let st = load_prune_state(&ws).unwrap();
        assert_eq!(st.runs_since_audit, 0);
        assert!(!st.oldest.is_empty());

        // 5. Exceeding `max_bytes` forces full `prune()` so byte cap always holds.
        let r25 = make_run(25, 1_500_000);
        let removed = prune_after_run(&ws, &r25, 1_500_000, false, max_runs, 1_510_000);
        assert!(removed >= 1);
        let st = load_prune_state(&ws).unwrap();
        assert_eq!(st.runs_since_audit, 0);
        assert!(st.upper_bytes <= 1_510_000);
        assert!(st.known_dirs <= max_runs);
    }
}
