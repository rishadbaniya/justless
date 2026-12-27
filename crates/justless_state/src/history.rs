use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::io::{self, BufRead, BufReader, ErrorKind, Read as _, Seek, SeekFrom, Write};
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::capture::{self, INLINE_RECORD_CAP, Run};
pub use crate::capture::{prune, prune_after_run};
pub use crate::label::label;
use justless_core::text::{MCP_MAX_LIMIT as MAX_LIMIT, Report, Stream, millis};
pub use justless_core::text::{human_bytes, now_ms, utc_date};
pub use justless_core::text::{open_regular, signed_bytes};
use justless_core::workspace::{Workspace, lock_state, write_json};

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
                .filter_map(|stream| {
                    fs::symlink_metadata(directory.join(stream))
                        .ok()
                        .filter(|meta| meta.is_file())
                })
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

/// Maximum bytes read from a local JSON state file (`recalls.json`, `activity.json`).
const RECORD_SCAN: u64 = 1 << 20;

pub fn get<T: serde::de::DeserializeOwned + Default>(path: &Path) -> Result<T> {
    match justless_core::text::read_regular_capped_nofollow(path, RECORD_SCAN) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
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

/// Maximum bytes scanned from the tail of `archive-recalls.jsonl`.
const ARCHIVE_RECALLS_SCAN: u64 = 256 << 10;
/// Maximum bytes buffered for a single JSONL line in `archive-recalls.jsonl`.
const ARCHIVE_RECALLS_LINE_CAP: usize = 4 * 1024;

/// Reads a single newline-delimited byte record into `buf` without allocating
/// past `cap`. Returns `Ok(None)` at EOF, `Ok(Some(true))` when the line fit
/// within `cap`, and `Ok(Some(false))` when an oversized line was skipped.
fn read_bounded_line(
    reader: &mut impl BufRead,
    buf: &mut Vec<u8>,
    cap: usize,
) -> io::Result<Option<bool>> {
    buf.clear();
    let mut any = false;
    let mut oversized = false;
    loop {
        let available = match reader.fill_buf() {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        if available.is_empty() {
            return Ok(any.then_some(!oversized));
        }
        any = true;
        let (consume, done) = match available.iter().position(|&b| b == b'\n') {
            Some(pos) => (pos + 1, true),
            None => (available.len(), false),
        };
        if !oversized {
            if buf.len().saturating_add(consume) <= cap {
                buf.extend_from_slice(&available[..consume]);
            } else {
                oversized = true;
                buf.clear();
            }
        }
        reader.consume(consume);
        if done {
            return Ok(Some(!oversized));
        }
    }
}

/// How many archived tool results `justless recall` printed since `since_ms`,
/// and their bytes. Tail-bounded, nofollow, and capped per line so huge files,
/// giant lines, invalid UTF-8 bytes, FIFOs, or symlinks never hang, OOM, or
/// truncate later recalls.
pub fn archive_recalls(state: &Path, since_ms: u64) -> ArchiveRecalls {
    let Ok(mut file) = justless_core::text::open_regular_nofollow(&state.join(ARCHIVE_RECALLS))
    else {
        return ArchiveRecalls::default();
    };
    let len = file.metadata().map_or(0, |meta| meta.len());
    let mut skipped_partial = false;
    if len > ARCHIVE_RECALLS_SCAN {
        if file
            .seek(SeekFrom::Start(len - ARCHIVE_RECALLS_SCAN))
            .is_err()
        {
            return ArchiveRecalls::default();
        }
        skipped_partial = true;
    }
    let mut reader = BufReader::new(file.take(ARCHIVE_RECALLS_SCAN));
    let mut buf = Vec::new();
    if skipped_partial && !matches!(read_bounded_line(&mut reader, &mut buf, 0), Ok(Some(_))) {
        return ArchiveRecalls::default();
    }
    let mut total = ArchiveRecalls::default();
    loop {
        match read_bounded_line(&mut reader, &mut buf, ARCHIVE_RECALLS_LINE_CAP) {
            Ok(None) | Err(_) => break,
            Ok(Some(false)) => continue,
            Ok(Some(true)) => {
                let text = String::from_utf8_lossy(&buf);
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(recall) = serde_json::from_str::<ArchiveRecall>(trimmed)
                    && recall.ms >= since_ms
                {
                    total.count = total.count.saturating_add(1);
                    total.bytes = total.bytes.saturating_add(recall.bytes);
                    if recall.proxy {
                        total.proxy_bytes = total.proxy_bytes.saturating_add(recall.bytes);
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
    let mut redactor: Option<Option<&'static justless_core::redact::Redactor>> = None;
    let mut count = 0;
    for run in runs {
        let run = run?;
        let raw_label = command(&run);
        let label = redact_display(workspace, &mut redactor, &raw_label);
        report.line(format!(
            "{} · {} · {} · {} (epoch ms {})",
            run.id,
            label,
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

fn redact_display<'a>(
    workspace: &Workspace,
    redactor: &mut Option<Option<&'static justless_core::redact::Redactor>>,
    text: &'a str,
) -> std::borrow::Cow<'a, str> {
    match *redactor.get_or_insert_with(|| justless_core::redact::for_workspace(workspace)) {
        Some(r) => r.text(text),
        None => std::borrow::Cow::Borrowed(text),
    }
}

/// Recent runs, inspected source and the last pack, with stale source marked.
/// Returns `None` inside the text when the project has no recorded activity.
fn activity_text(workspace: &Workspace, cap: usize) -> Result<String> {
    struct ResumeRun {
        latest: Run,
        label: String,
        key: Option<(String, String, String)>,
        count: usize,
        earliest_id: String,
        prior_status: Option<i32>,
    }

    let mut report = Report::new(cap);
    let activity: Activity = get_or_warn(&workspace.state.join("activity.json"));
    let justless = workspace.justless();
    let mut redactor: Option<Option<&'static justless_core::redact::Redactor>> = None;
    let mut digests: HashMap<String, Option<String>> = HashMap::new();
    // Coalesce repeated invocations of the exact same command in the same
    // directory (`command_key`, `cwd`, label) onto one high-signal entry
    // showing the latest run handle, latest exit status, and repeat span, so a
    // streak of retries never crowds out earlier distinct commands.
    let mut recent_runs: Vec<ResumeRun> = Vec::with_capacity(5);
    for run in records(workspace, false)?.take(32) {
        let run = run?;
        let label = command(&run);
        let key = (!run.unfinished && !run.command_key.is_empty())
            .then(|| (run.command_key.clone(), run.cwd.clone(), label.clone()));
        if let Some(ref k) = key
            && let Some(existing) = recent_runs
                .iter_mut()
                .find(|entry| entry.key.as_ref() == Some(k))
        {
            existing.count += 1;
            existing.earliest_id = run.id;
            if existing.prior_status.is_none() && run.status != existing.latest.status {
                existing.prior_status = Some(run.status);
            }
            continue;
        }
        if recent_runs.len() < 5 {
            let earliest_id = run.id.clone();
            recent_runs.push(ResumeRun {
                latest: run,
                label,
                key,
                count: 1,
                earliest_id,
                prior_status: None,
            });
        }
    }
    let has_runs = !recent_runs.is_empty();
    for entry in recent_runs {
        let run = entry.latest;
        let label = redact_display(workspace, &mut redactor, &entry.label);
        let repeat = if entry.count > 1 {
            match entry.prior_status {
                Some(prev) => format!(
                    " · ×{} (since {}, was exit {prev})",
                    entry.count, entry.earliest_id
                ),
                None => format!(" · ×{} (since {})", entry.count, entry.earliest_id),
            }
        } else {
            String::new()
        };
        let headline = run_headline(&run)
            .map(|h| redact_display(workspace, &mut redactor, &h).into_owned())
            .map(|h| format!(" · {}", justless_core::text::short(&h, 160)))
            .unwrap_or_default();
        report.line(format!(
            "{} · {} · {}{}{}{}",
            run.id,
            label,
            outcome(&run, &justless),
            repeat,
            if run.unchanged {
                " · unchanged output"
            } else {
                ""
            },
            headline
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
    // keeps up to half of it, so neither list crowds out the other. Fresh pack
    // files come before `[source changed]` ones (matching `Read`/`Outline`),
    // and files are hashed only while their lines can still fit.
    let room = report.left();
    let mut fresh_pack = Vec::new();
    let mut stale_pack = Vec::new();
    let mut pack_bytes = 0;
    let mut checked_pack = 0usize;
    let partition_pack = activity.last_pack.len() <= 128;
    for (file, digest) in &activity.last_pack {
        if !partition_pack && pack_bytes >= room {
            break;
        }
        checked_pack += 1;
        let fresh = current_cached(workspace, &mut digests, file, digest);
        let line = format!(
            "Last pack: {}{}",
            justless_core::workspace::display_path(file),
            if fresh { "" } else { " [source changed]" }
        );
        if partition_pack {
            if fresh {
                fresh_pack.push(line);
            } else {
                stale_pack.push(line);
            }
        } else {
            pack_bytes += line.len() + 1;
            fresh_pack.push(line);
        }
    }
    let mut pack = Vec::new();
    if partition_pack {
        for line in fresh_pack.into_iter().chain(stale_pack) {
            if pack_bytes >= room {
                break;
            }
            pack_bytes += line.len() + 1;
            pack.push(line);
        }
    } else {
        pack = fresh_pack;
    }
    let reserve = pack_bytes.min(room / 2);
    let mut dropped =
        pack.len() < activity.last_pack.len() || checked_pack < activity.last_pack.len();
    // Activity keeps the 32 most recent ranges and outlines, newest first.
    // Same-file `Read` ranges with matching staleness coalesce onto one compact
    // line (`Read file:10-40, 120-160`), redundant whole-file outlines are
    // subsumed, unchanged reads come before stale ones, and long tails of
    // `[source changed]` rows collapse to a single count line.
    if report.left() <= reserve {
        dropped |= !activity.reads.is_empty();
    } else {
        let items = coalesce_reads(workspace, &activity.reads, &mut digests);
        let (fresh, stale): (Vec<_>, Vec<_>) = items.into_iter().partition(|item| !item.stale());
        let stale_cap = stale.len().min(MAX_STALE_READS);
        let mut reads_clipped = false;
        for item in fresh.iter().chain(stale.iter().take(stale_cap)) {
            if report.clipped {
                reads_clipped = true;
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
                    let suffix = if *stale { " [source changed]" } else { "" };
                    let line = if *from > 0 {
                        format!("Outline {file}:{from}-{to}{suffix}")
                    } else {
                        format!("Outline {file}{suffix}")
                    };
                    if line.len() + 1 > avail {
                        reads_clipped = true;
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
                    let full = format_read_ranges(file, ranges, *stale);
                    if full.len() < avail {
                        report.line(full);
                        continue;
                    }
                    // When the budget is too tight for every range on this file,
                    // keep as many newest ranges as fit and mark the rest clipped.
                    let fit = (1..ranges.len()).rev().find_map(|keep| {
                        let line = format_read_ranges(file, &ranges[..keep], *stale);
                        (line.len() < avail).then_some(line)
                    });
                    if let Some(line) = fit {
                        report.line(line);
                    }
                    reads_clipped = true;
                    dropped = true;
                    break;
                }
            }
        }
        if !reads_clipped && !report.clipped && stale_cap < stale.len() {
            let avail = report.left().saturating_sub(reserve);
            let summary = format_stale_overflow(&stale[..stale_cap], &stale[stale_cap..]);
            if summary.len() < avail {
                report.line(summary);
            } else {
                dropped = true;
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

/// Maximum `[source changed]` read/outline rows shown in `resume` and
/// compaction handoffs before collapsing older changed files to one summary line.
const MAX_STALE_READS: usize = 6;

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

impl<'a> ResumeRead<'a> {
    fn file(&self) -> &'a str {
        match self {
            Self::Outline { file, .. } | Self::Ranges { file, .. } => file,
        }
    }

    fn stale(&self) -> bool {
        match self {
            Self::Outline { stale, .. } | Self::Ranges { stale, .. } => *stale,
        }
    }
}

fn coalesce_reads<'a>(
    workspace: &Workspace,
    reads: &'a [Read],
    digests: &mut HashMap<String, Option<String>>,
) -> Vec<ResumeRead<'a>> {
    let mut items: Vec<ResumeRead<'a>> = Vec::new();
    let mut groups: HashMap<(&'a str, bool), usize> = HashMap::new();
    let mut seen_outlines: HashSet<(&'a str, usize, usize)> = HashSet::new();
    let mut stale_whole_outline: HashMap<&'a str, usize> = HashMap::new();
    for read in reads.iter().take(32) {
        let stale = !current_cached(workspace, digests, &read.file, &read.digest);
        if read.outline {
            if !seen_outlines.insert((&read.file, read.from, read.to)) {
                continue;
            }
            if read.from == 0 && read.to == 0 {
                // Drop an older whole-file outline when newer line reads on the
                // same file with matching staleness already represent it.
                if groups.contains_key(&(read.file.as_str(), stale)) {
                    continue;
                }
                let index = items.len();
                items.push(ResumeRead::Outline {
                    file: &read.file,
                    from: 0,
                    to: 0,
                    stale,
                });
                if stale {
                    stale_whole_outline.insert(read.file.as_str(), index);
                }
                continue;
            }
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
        } else if stale && let Some(index) = stale_whole_outline.remove(read.file.as_str()) {
            // Once a file has changed on disk, a stale whole-file outline and
            // stale line reads on the same file collapse to the range row at the
            // newest interaction's position.
            items[index] = ResumeRead::Ranges {
                file: &read.file,
                stale: true,
                ranges: vec![(read.from, read.to)],
            };
            groups.insert(key, index);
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

fn format_stale_overflow(shown: &[ResumeRead<'_>], omitted: &[ResumeRead<'_>]) -> String {
    let shown_files: HashSet<&str> = shown.iter().map(ResumeRead::file).collect();
    let omitted_files: HashSet<&str> = omitted
        .iter()
        .map(ResumeRead::file)
        .filter(|file| !shown_files.contains(file))
        .collect();
    if !omitted_files.is_empty() {
        let n = omitted_files.len();
        let noun = if n == 1 { "file" } else { "files" };
        format!("… +{n} earlier changed {noun}")
    } else {
        let n = omitted.len();
        let noun = if n == 1 { "read" } else { "reads" };
        format!("… +{n} earlier changed {noun}")
    }
}

/// Concise run headline for `resume` and compaction handoffs. Preserves
/// `Summary::headline()` for failing/lint/diff/search/inventory runs and adds
/// compact pass counts when a clean, unambiguous `exit 0` run carries structured
/// summary totals.
fn run_headline(run: &Run) -> Option<String> {
    if let Some(headline) = run.summary.headline() {
        return Some(headline);
    }
    if run.unfinished || run.may_have_failed() {
        return None;
    }
    match run.summary.kind.as_str() {
        "tests" => passing_tests_headline(&run.summary),
        "plan" => {
            let plan = run.summary.plan.as_ref()?;
            if let Some(header) = plan
                .header
                .as_deref()
                .map(collapse_ws)
                .filter(|s| !s.is_empty())
            {
                return Some(header);
            }
            if plan.unchanged > 0 {
                return Some(format!("no changes ({} unchanged)", plan.unchanged));
            }
            if plan.refreshed > 0 {
                return Some(format!("no changes ({} refreshed)", plan.refreshed));
            }
            None
        }
        "xcodebuild" => {
            let xb = run.summary.xcodebuild.as_ref()?;
            if xb.succeeded && !xb.failed {
                Some(if xb.warnings > 0 {
                    format!("xcodebuild succeeded ({} warning(s))", xb.warnings)
                } else {
                    "xcodebuild succeeded".to_owned()
                })
            } else {
                None
            }
        }
        _ => None,
    }
}

fn passing_tests_headline(summary: &justless_reports::summary::Summary) -> Option<String> {
    if let Some(totals) = &summary.cargo {
        if !totals.binaries.is_empty() {
            let failed: usize = totals.binaries.iter().map(|b| b.failed).sum();
            if failed == 0 {
                let passed: usize = totals.binaries.iter().map(|b| b.passed).sum();
                let ignored: usize = totals.binaries.iter().map(|b| b.ignored).sum();
                let measured: usize = totals.binaries.iter().map(|b| b.measured).sum();
                let filtered: usize = totals.binaries.iter().map(|b| b.filtered).sum();
                return Some(format_cargo_pass_counts(
                    passed, ignored, measured, filtered,
                ));
            }
        } else if let Some(nextest) = totals
            .nextest_summary
            .as_deref()
            .map(collapse_ws)
            .map(|s| s.replace("[ ", "[").replace(" ]", "]"))
            .filter(|s| !s.is_empty())
        {
            return Some(nextest);
        }
    }
    if let Some(js) = &summary.js
        && js.failures.is_empty()
    {
        let lines: Vec<String> = js
            .totals
            .iter()
            .map(|s| collapse_ws(s))
            .filter(|s| !s.is_empty())
            .collect();
        if !lines.is_empty() {
            let primary: Vec<&str> = lines
                .iter()
                .map(String::as_str)
                .filter(|line| {
                    !line.starts_with("Start at ")
                        && !line.starts_with("Duration ")
                        && !line.starts_with("Time:")
                        && *line != "Snapshots: 0 total"
                })
                .collect();
            let chosen = if primary.is_empty() {
                lines.iter().map(String::as_str).collect::<Vec<_>>()
            } else {
                primary
            };
            return Some(chosen.join("; "));
        }
        let passed: usize = js.passed.iter().map(|p| p.count).sum();
        if passed > 0 {
            return Some(format!("{passed} passed"));
        }
    }
    if !summary.outcomes.is_empty() {
        let non_empty: Vec<&str> = summary
            .outcomes
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();
        if non_empty.is_empty() {
            return None;
        }
        let go_ok = non_empty
            .iter()
            .filter(|l| l.starts_with("ok\t") || l.starts_with("ok "))
            .count();
        let go_no_tests = non_empty.iter().filter(|l| l.starts_with("?\t")).count();
        if non_empty.len() > 1 && go_ok + go_no_tests == non_empty.len() {
            let mut out = format!("{go_ok} passed package(s)");
            if go_no_tests > 0 {
                let _ = write!(out, ", {go_no_tests} without tests");
            }
            return Some(out);
        }
        let mut cargo_totals = (0usize, 0usize, 0usize, 0usize);
        let mut all_cargo_ok = true;
        for line in &non_empty {
            if let Some((p, i, m, f)) = parse_passing_cargo_outcome(line) {
                cargo_totals.0 += p;
                cargo_totals.1 += i;
                cargo_totals.2 += m;
                cargo_totals.3 += f;
            } else {
                all_cargo_ok = false;
                break;
            }
        }
        if all_cargo_ok {
            return Some(format_cargo_pass_counts(
                cargo_totals.0,
                cargo_totals.1,
                cargo_totals.2,
                cargo_totals.3,
            ));
        }
        let last = non_empty[non_empty.len() - 1];
        let cleaned = strip_trailing_stream_tag(last);
        let cleaned = cleaned.trim_matches(|c: char| c == '=' || c.is_whitespace());
        let collapsed = collapse_ws(cleaned);
        if !collapsed.is_empty() {
            return Some(collapsed);
        }
    }
    None
}

fn format_cargo_pass_counts(
    passed: usize,
    ignored: usize,
    measured: usize,
    filtered: usize,
) -> String {
    let mut out = format!("{passed} passed");
    if ignored > 0 {
        let _ = write!(out, ", {ignored} ignored");
    }
    if measured > 0 {
        let _ = write!(out, ", {measured} measured");
    }
    if filtered > 0 {
        let _ = write!(out, ", {filtered} filtered");
    }
    out
}

fn parse_passing_cargo_outcome(line: &str) -> Option<(usize, usize, usize, usize)> {
    let rest = line.strip_prefix("test result: ok.")?.trim();
    let count_before = |word: &str| -> usize {
        let mut prev: Option<&str> = None;
        for tok in rest.split_whitespace() {
            if tok.trim_end_matches([';', ',']) == word {
                return prev.and_then(|p| p.parse().ok()).unwrap_or(0);
            }
            prev = Some(tok);
        }
        0
    };
    if count_before("failed") > 0 {
        return None;
    }
    Some((
        count_before("passed"),
        count_before("ignored"),
        count_before("measured"),
        count_before("filtered"),
    ))
}

fn strip_trailing_stream_tag(line: &str) -> &str {
    let trimmed = line.trim_end();
    if let Some(body) = trimmed.strip_suffix(']')
        && let Some((head, tag)) = body.rsplit_once(" [")
        && (tag.starts_with("stdout:") || tag.starts_with("stderr:"))
    {
        return head.trim_end();
    }
    trimmed
}

fn collapse_ws(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for word in text.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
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

fn bounded_source_digest(path: &Path, max_bytes: u64) -> Option<String> {
    use sha2::Digest as _;
    let file = open_regular(path).ok()?;
    if file.metadata().ok()?.len() > max_bytes {
        return None;
    }
    let mut reader = file.take(max_bytes.saturating_add(1));
    let mut hash = sha2::Sha256::new();
    let mut buf = [0u8; 8192];
    let mut total = 0u64;
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                total = total.saturating_add(n as u64);
                if total > max_bytes {
                    return None;
                }
                hash.update(&buf[..n]);
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    Some(format!("{:x}", hash.finalize()))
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
    let max_bytes = workspace.settings().map_or_else(
        |_| justless_core::workspace::Settings::default().max_file_bytes,
        |settings| settings.max_file_bytes,
    );
    let digest = workspace
        .source_path(file)
        .ok()
        .and_then(|p| bounded_source_digest(&p, max_bytes));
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

        // Older stale ranges, an older fresh outline (subsumed by newer fresh
        // ranges on the same file), another file, and three current ranges on
        // `src/agents.rs` (interleaved with `src/history.rs`).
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
                "Read src/agents.rs:1-5, 60-80 [source changed]",
            ],
            "{text}"
        );
    }

    #[test]
    fn resume_coalesces_same_file_outlines_and_deduplicates_repeated_outlines() {
        let (_dir, ws) = temp_workspace();
        fs::create_dir_all(ws.root.join("src")).unwrap();
        let body = "pub fn f() {}\n".repeat(120);
        for name in [
            "fresh_outline_then_read.rs",
            "fresh_read_then_outline.rs",
            "stale_read_then_outline.rs",
            "stale_outline_then_read.rs",
            "ranged_outline.rs",
            "dup_outline.rs",
        ] {
            fs::write(ws.root.join("src").join(name), &body).unwrap();
        }
        let fresh = capture::source_digest(body.as_bytes());
        let stale = "stale-digest".to_owned();

        // 1. Fresh outline followed by newer fresh read: whole-file outline subsumed.
        saw_outline(&ws, "src/fresh_outline_then_read.rs", fresh.clone());
        saw_source(&ws, "src/fresh_outline_then_read.rs", 10, 30, fresh.clone());

        // 2. Fresh read followed by newer fresh outline: both preserved.
        saw_source(&ws, "src/fresh_read_then_outline.rs", 1, 15, fresh.clone());
        saw_outline(&ws, "src/fresh_read_then_outline.rs", fresh.clone());

        // 3. Stale read followed by newer stale whole-file outline (dogfooded
        //    `stacktrace.rs` case): collapses to one `[source changed]` range line
        //    at the newer interaction's position.
        saw_source(&ws, "src/stale_read_then_outline.rs", 10, 20, stale.clone());
        saw_source(&ws, "src/stale_read_then_outline.rs", 52, 60, stale.clone());
        saw_outline(&ws, "src/stale_read_then_outline.rs", stale.clone());

        // 4. Stale whole-file outline followed by newer stale read: outline dropped.
        saw_outline(&ws, "src/stale_outline_then_read.rs", stale.clone());
        saw_source(
            &ws,
            "src/stale_outline_then_read.rs",
            154,
            236,
            stale.clone(),
        );

        // 5. Ranged outline alongside read on same file: both preserved.
        saw_range(&ws, "src/ranged_outline.rs", 1, 80, fresh.clone(), true);
        saw_source(&ws, "src/ranged_outline.rs", 2, 10, fresh.clone());

        // 6. Duplicate identical `Outline` entries in activity.json: newest wins.
        update(&ws.state.join("activity.json"), |a: &mut Activity| {
            a.reads.insert(
                0,
                Read {
                    file: "src/dup_outline.rs".into(),
                    digest: stale.clone(),
                    from: 0,
                    to: 0,
                    outline: true,
                },
            );
            a.reads.insert(
                0,
                Read {
                    file: "src/dup_outline.rs".into(),
                    digest: fresh.clone(),
                    from: 0,
                    to: 0,
                    outline: true,
                },
            );
        })
        .unwrap();

        let text = resume_text(&ws, 4000).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines,
            vec![
                "Outline src/dup_outline.rs",
                "Read src/ranged_outline.rs:2-10",
                "Outline src/ranged_outline.rs:1-80",
                "Outline src/fresh_read_then_outline.rs",
                "Read src/fresh_read_then_outline.rs:1-15",
                "Read src/fresh_outline_then_read.rs:10-30",
                "Read src/stale_outline_then_read.rs:154-236 [source changed]",
                "Read src/stale_read_then_outline.rs:10-20, 52-60 [source changed]",
            ],
            "{text}"
        );
    }

    #[test]
    fn resume_prioritizes_fresh_reads_and_caps_stale_rows_gracefully() {
        let (_dir, ws) = temp_workspace();
        fs::create_dir_all(ws.root.join("src")).unwrap();
        let body = "pub fn item() {}\n".repeat(40);
        let fresh = capture::source_digest(body.as_bytes());
        for i in 1..=3 {
            let path = format!("src/fresh_{i:02}.rs");
            fs::write(ws.root.join(&path), &body).unwrap();
            saw_source(&ws, &path, 1, 20, fresh.clone());
        }
        // Record 10 newer stale files after the older fresh files.
        for i in 1..=10 {
            let path = format!("src/stale_{i:02}.rs");
            fs::write(ws.root.join(&path), &body).unwrap();
            saw_source(&ws, &path, 1, 20, "outdated".into());
        }

        let text = resume_text(&ws, 4000).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines,
            vec![
                "Read src/fresh_03.rs:1-20",
                "Read src/fresh_02.rs:1-20",
                "Read src/fresh_01.rs:1-20",
                "Read src/stale_10.rs:1-20 [source changed]",
                "Read src/stale_09.rs:1-20 [source changed]",
                "Read src/stale_08.rs:1-20 [source changed]",
                "Read src/stale_07.rs:1-20 [source changed]",
                "Read src/stale_06.rs:1-20 [source changed]",
                "Read src/stale_05.rs:1-20 [source changed]",
                "… +4 earlier changed files",
            ],
            "{text}"
        );
        assert!(!text.contains("[context budget reached]"), "{text}");

        // Under a tight compaction budget, all fresh reads survive before stale rows.
        let tight = resume_text(&ws, 260).unwrap();
        assert!(tight.len() <= 260, "len={}: {tight}", tight.len());
        assert!(tight.contains("Read src/fresh_03.rs:1-20"), "{tight}");
        assert!(tight.contains("Read src/fresh_01.rs:1-20"), "{tight}");
        assert!(tight.ends_with("[context budget reached]\n"), "{tight}");

        // Exactly 1 omitted stale file uses singular grammar.
        let (_dir2, ws2) = temp_workspace();
        fs::create_dir_all(ws2.root.join("src")).unwrap();
        for i in 1..=7 {
            let path = format!("src/s{i}.rs");
            fs::write(ws2.root.join(&path), &body).unwrap();
            saw_outline(&ws2, &path, "outdated".into());
        }
        let one_more = resume_text(&ws2, 4000).unwrap();
        assert!(
            one_more.ends_with("… +1 earlier changed file\n"),
            "{one_more}"
        );

        // Omitted stale ranged outlines on an already-shown stale file count as reads.
        let (_dir3, ws3) = temp_workspace();
        fs::create_dir_all(ws3.root.join("src")).unwrap();
        fs::write(ws3.root.join("src/big.rs"), &body).unwrap();
        for i in 0..8 {
            saw_range(
                &ws3,
                "src/big.rs",
                i * 10 + 1,
                i * 10 + 9,
                "outdated".into(),
                true,
            );
        }
        let same_file = resume_text(&ws3, 4000).unwrap();
        assert!(
            same_file.ends_with("… +2 earlier changed reads\n"),
            "{same_file}"
        );
    }

    #[test]
    fn resume_surfaces_concise_passing_run_headlines_with_redaction_and_guards() {
        let (_dir, ws) = temp_workspace();
        ws.prepare_state().unwrap();
        let runs_dir = ws.state.join("runs");
        fs::create_dir_all(&runs_dir).unwrap();
        let now = now_ms();

        let write_run = |id: &str,
                         completed_ms: u64,
                         status: i32,
                         label: &str,
                         note: &str,
                         unfinished: bool,
                         summary: serde_json::Value| {
            let dir = runs_dir.join(id);
            fs::create_dir_all(&dir).unwrap();
            let rec = serde_json::json!({
                "id": id,
                "status": status,
                "raw_bytes": 4096,
                "preview_bytes": 160,
                "footer_bytes": 40,
                "completed_ms": completed_ms,
                "family": label,
                "label": label,
                "note": note,
                "unfinished": unfinished,
                "summary": summary,
                "diagnostics": [],
                "source_digests": {},
            });
            fs::write(dir.join("record.json"), rec.to_string()).unwrap();
            fs::write(dir.join("stdout"), "").unwrap();
            fs::write(dir.join("stderr"), "").unwrap();
        };

        // 1. Passing `cargo test` with structured `cargo.binaries`.
        write_run(
            "run-cargo1",
            now - 100,
            0,
            "cargo test",
            "",
            false,
            serde_json::json!({
                "kind": "tests",
                "items": [],
                "outcomes": ["test result: ok. 79 passed; 0 failed; 1 ignored; 0 measured; 259 filtered out; finished in 15.92s"],
                "cargo": {
                    "binaries": [
                        {"name": "tests/cli.rs", "passed": 40, "failed": 0, "ignored": 1, "measured": 0, "filtered": 100, "first": 1, "last": 42},
                        {"name": "tests/suite.rs", "passed": 39, "failed": 0, "ignored": 0, "measured": 0, "filtered": 159, "first": 43, "last": 83}
                    ],
                    "notes": [],
                    "stderr": true
                }
            }),
        );

        // 2. Passing `cargo nextest`.
        write_run(
            "run-nextest",
            now - 200,
            0,
            "cargo nextest",
            "",
            false,
            serde_json::json!({
                "kind": "tests",
                "items": [],
                "outcomes": [],
                "cargo": {
                    "binaries": [],
                    "notes": [],
                    "stderr": false,
                    "nextest_summary": "Summary [   1.234s] 42 tests run: 42 passed, 0 skipped"
                }
            }),
        );

        // 3. Passing JS/TS test report filtering out pure timing metadata.
        write_run(
            "run-vitest",
            now - 300,
            0,
            "vitest",
            "",
            false,
            serde_json::json!({
                "kind": "tests",
                "items": [],
                "outcomes": [],
                "js": {
                    "runner": "vitest",
                    "failures": [],
                    "passed": [],
                    "totals": [
                        "Test Files  4 passed (4)",
                        "Tests       42 passed (42)",
                        "Start at    12:00:00",
                        "Duration    1.23s"
                    ],
                    "notes": [],
                    "stderr": false
                }
            }),
        );

        // 4. Passing pytest outcome containing a secret that must be redacted.
        let secret = format!("ghp_{}", "a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6q7R8");
        write_run(
            "run-pytest",
            now - 400,
            0,
            "pytest",
            "",
            false,
            serde_json::json!({
                "kind": "tests",
                "items": [],
                "outcomes": [format!("=== 18 passed in 0.42s ({secret}) ===")]
            }),
        );

        // 5. Ambiguous shell-list `exit 0 (last command)` must NOT emit a passing headline.
        write_run(
            "run-piped",
            now - 500,
            0,
            "cargo test; …",
            "recorded from Claude Code Bash output",
            false,
            serde_json::json!({
                "kind": "tests",
                "items": [],
                "outcomes": ["test result: ok. 400 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.31s"]
            }),
        );

        let text = resume_text(&ws, 4000).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines[0],
            "run-cargo1 · cargo test · exit 0 · 79 passed, 1 ignored, 259 filtered"
        );
        assert_eq!(
            lines[1],
            "run-nextest · cargo nextest · exit 0 · Summary [1.234s] 42 tests run: 42 passed, 0 skipped"
        );
        assert_eq!(
            lines[2],
            "run-vitest · vitest · exit 0 · Test Files 4 passed (4); Tests 42 passed (42)"
        );
        assert!(
            lines[3].starts_with("run-pytest · pytest · exit 0 · 18 passed in 0.42s ([redacted:"),
            "{}",
            lines[3]
        );
        assert!(!text.contains(&secret), "{text}");
        assert_eq!(
            lines[4],
            "run-piped · cargo test; … · exit 0 (last command)"
        );

        // Additional structured pass-headline helpers: multi-package Go, multi-binary raw
        // cargo outcomes, clean plan, clean xcodebuild, and non-zero/unfinished guards.
        let mut go_run: Run = serde_json::from_value(serde_json::json!({
            "id": "run-go",
            "status": 0,
            "raw_bytes": 200,
            "preview_bytes": 100,
            "completed_ms": now,
            "family": "go test",
            "label": "go test",
            "summary": {
                "kind": "tests",
                "items": [],
                "outcomes": [
                    "ok\tpkg/a\t0.01s",
                    "ok\tpkg/b\t0.02s",
                    "?\tpkg/c\t[no test files]"
                ]
            },
            "diagnostics": [],
            "source_digests": {}
        }))
        .unwrap();
        assert_eq!(
            run_headline(&go_run).as_deref(),
            Some("2 passed package(s), 1 without tests")
        );
        go_run.summary.outcomes = vec!["go test: 12 passed package(s) [stdout:1-12]".into()];
        assert_eq!(
            run_headline(&go_run).as_deref(),
            Some("go test: 12 passed package(s)")
        );
        go_run.summary.outcomes = vec![
            "test result: ok. 12 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out".into(),
            "test result: ok. 35 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out".into(),
            "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out".into(),
        ];
        assert_eq!(
            run_headline(&go_run).as_deref(),
            Some("47 passed, 1 ignored")
        );
        go_run.status = 1;
        assert_eq!(run_headline(&go_run), None);
        go_run.status = 0;
        go_run.unfinished = true;
        assert_eq!(run_headline(&go_run), None);

        let plan_run: Run = serde_json::from_value(serde_json::json!({
            "id": "run-plan",
            "status": 0,
            "raw_bytes": 200,
            "preview_bytes": 100,
            "completed_ms": now,
            "family": "terraform plan",
            "label": "terraform plan",
            "summary": {
                "kind": "plan",
                "items": [],
                "outcomes": [],
                "plan": { "unchanged": 14 }
            },
            "diagnostics": [],
            "source_digests": {}
        }))
        .unwrap();
        assert_eq!(
            run_headline(&plan_run).as_deref(),
            Some("no changes (14 unchanged)")
        );

        let xb_run: Run = serde_json::from_value(serde_json::json!({
            "id": "run-xb",
            "status": 0,
            "raw_bytes": 200,
            "preview_bytes": 100,
            "completed_ms": now,
            "family": "xcodebuild",
            "label": "xcodebuild",
            "summary": {
                "kind": "xcodebuild",
                "items": [],
                "outcomes": [],
                "xcodebuild": { "succeeded": true, "warnings": 2 }
            },
            "diagnostics": [],
            "source_digests": {}
        }))
        .unwrap();
        assert_eq!(
            run_headline(&xb_run).as_deref(),
            Some("xcodebuild succeeded (2 warning(s))")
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

    #[cfg(unix)]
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
    fn resume_coalesces_duplicate_commands_redacts_labels_and_orders_pack_fresh_first() {
        let (_dir, ws) = temp_workspace();
        ws.prepare_state().unwrap();
        let runs_dir = ws.state.join("runs");
        fs::create_dir_all(&runs_dir).unwrap();
        let now = now_ms();

        let write_run = |id: &str,
                         completed_ms: u64,
                         status: i32,
                         label: &str,
                         family: &str,
                         command_key: &str,
                         summary: serde_json::Value| {
            let dir = runs_dir.join(id);
            fs::create_dir_all(&dir).unwrap();
            let rec = serde_json::json!({
                "id": id,
                "status": status,
                "raw_bytes": 1024,
                "preview_bytes": 120,
                "footer_bytes": 32,
                "completed_ms": completed_ms,
                "family": family,
                "label": label,
                "command_key": command_key,
                "cwd": "",
                "summary": summary,
                "diagnostics": [],
                "source_digests": {},
            });
            fs::write(dir.join("record.json"), rec.to_string()).unwrap();
            fs::write(dir.join("stdout"), "").unwrap();
            fs::write(dir.join("stderr"), "").unwrap();
        };

        // Earlier distinct commands before a 4-run retry streak of `cargo test`.
        let secret = format!("{}{}", "gh", "p_") + "Z9y8X7w6V5u4T3s2R1q0P9o8N7m6L5k4J3i2";
        write_run(
            "run-clippy1",
            now - 600,
            0,
            &format!("cargo clippy token={secret}"),
            "lint",
            "key-clippy",
            serde_json::json!({"kind": "", "items": [], "outcomes": []}),
        );
        write_run(
            "run-audit1",
            now - 500,
            1,
            "pip-audit",
            "other",
            "key-audit",
            serde_json::json!({
                "kind": "audit",
                "items": [],
                "outcomes": ["pip-audit: 3 advisories (1 high, 2 low)"]
            }),
        );
        // 4 repeated runs of the exact same `cargo test` command (3 failures -> 1 pass).
        for (idx, (id, status, ms)) in [
            ("run-t1", 101, now - 400),
            ("run-t2", 101, now - 300),
            ("run-t3", 101, now - 200),
            ("run-t4", 0, now - 100),
        ]
        .into_iter()
        .enumerate()
        {
            let summary = if idx == 3 {
                serde_json::json!({
                    "kind": "tests",
                    "items": [],
                    "outcomes": ["test result: ok. 14 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out"]
                })
            } else {
                serde_json::json!({
                    "kind": "tests",
                    "items": [{"name": "tests::tax", "detail": "mismatch", "digest": "", "first": 4, "last": 8}],
                    "outcomes": []
                })
            };
            write_run(
                id,
                ms,
                status,
                "cargo test",
                "cargo test",
                "key-cargo-test",
                summary,
            );
        }

        // Pack with one moved/stale file (`src/old.rs`) and one fresh file (`src/new.rs`).
        fs::create_dir_all(ws.root.join("src")).unwrap();
        let fresh_body = "pub fn live() {}\n";
        fs::write(ws.root.join("src/new.rs"), fresh_body).unwrap();
        let mut pack = BTreeMap::new();
        pack.insert("src/a_moved.rs".to_owned(), "stale-digest".to_owned());
        pack.insert(
            "src/z_live.rs".to_owned(),
            capture::source_digest(fresh_body.as_bytes()),
        );
        fs::write(ws.root.join("src/z_live.rs"), fresh_body).unwrap();
        saw_pack(&ws, pack);

        let text = resume_text(&ws, 4000).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        // 4 repeated `cargo test` runs collapse to 1 line showing latest handle,
        // latest exit 0, ×4 count, earliest handle, prior failure status, and pass headline.
        assert_eq!(
            lines[0], "run-t4 · cargo test · exit 0 · ×4 (since run-t1, was exit 101) · 14 passed",
            "{text}"
        );
        // Earlier `pip-audit` and `cargo clippy` runs stay visible (not crowded out!).
        assert_eq!(
            lines[1], "run-audit1 · pip-audit · exit 1 · pip-audit: 3 advisories (1 high, 2 low)",
            "{text}"
        );
        assert!(
            lines[2].starts_with("run-clippy1 · cargo clippy token=[redacted:github-token"),
            "command label secret must be redacted:\n{}",
            lines[2]
        );
        assert!(
            !text.contains(&secret),
            "secret leaked into resume:\n{text}"
        );
        // Fresh `Last pack:` file sorts ahead of moved/stale `[source changed]` file.
        let pos_fresh = text.find("Last pack: src/z_live.rs\n").expect(&text);
        let pos_stale = text
            .find("Last pack: src/a_moved.rs [source changed]\n")
            .expect(&text);
        assert!(
            pos_fresh < pos_stale,
            "fresh pack must precede stale:\n{text}"
        );
    }

    #[test]
    fn archive_recalls_handles_invalid_utf8_giant_lines_oversized_tail_and_symlinks() {
        let (_dir, ws) = temp_workspace();
        ws.prepare_state().unwrap();
        let now = now_ms();
        let since = now.saturating_sub(10_000);

        // 1. Invalid UTF-8 bytes and a giant 32 KiB line must not truncate later valid recalls.
        let mut log = Vec::new();
        log.extend_from_slice(
            format!("{{\"ms\":{},\"bytes\":111,\"proxy\":false}}\n", now - 3_000).as_bytes(),
        );
        log.extend_from_slice(b"\xff\xfe\xfd not utf-8\n");
        log.extend_from_slice(&vec![b'z'; 32 * 1024]);
        log.push(b'\n');
        log.extend_from_slice(
            format!("{{\"ms\":{},\"bytes\":222,\"proxy\":true}}\n", now - 1_000).as_bytes(),
        );
        fs::write(ws.state.join(ARCHIVE_RECALLS), &log).unwrap();
        let recalls = archive_recalls(&ws.state, since);
        assert_eq!(recalls.count, 2);
        assert_eq!(recalls.bytes, 333);
        assert_eq!(recalls.proxy_bytes, 222);

        // 2. Oversized file (> ARCHIVE_RECALLS_SCAN = 256 KiB) tail-scans cleanly and finds recent tail recalls.
        let mut huge = Vec::new();
        for _ in 0..8_000 {
            huge.extend_from_slice(
                format!("{{\"ms\":{},\"bytes\":50,\"proxy\":false}}\n", now - 90_000).as_bytes(),
            );
        }
        assert!(huge.len() as u64 > ARCHIVE_RECALLS_SCAN);
        huge.extend_from_slice(
            format!("{{\"ms\":{},\"bytes\":400,\"proxy\":false}}\n", now - 500).as_bytes(),
        );
        huge.extend_from_slice(
            format!("{{\"ms\":{},\"bytes\":600,\"proxy\":true}}\n", now - 100).as_bytes(),
        );
        fs::write(ws.state.join(ARCHIVE_RECALLS), &huge).unwrap();
        let tail = archive_recalls(&ws.state, since);
        assert_eq!(tail.count, 2);
        assert_eq!(tail.bytes, 1_000);
        assert_eq!(tail.proxy_bytes, 600);

        // 3. Symlinked `archive-recalls.jsonl` and oversized/symlinked `recalls.json` are rejected.
        let run_dir = ws.state.join("runs/run-cap");
        fs::create_dir_all(&run_dir).unwrap();
        fs::write(
            run_dir.join("recalls.json"),
            vec![b' '; (RECORD_SCAN + 64) as usize],
        )
        .unwrap();
        assert!(get::<Recalls>(&run_dir.join("recalls.json")).is_err());
        assert_eq!(replayed(&run_dir, true), Replayed::default());

        #[cfg(unix)]
        {
            let outside = TempDir::new().unwrap();
            let outside_log = outside.path().join("recalls.jsonl");
            fs::write(
                &outside_log,
                format!("{{\"ms\":{},\"bytes\":9999,\"proxy\":false}}\n", now - 100),
            )
            .unwrap();
            fs::remove_file(ws.state.join(ARCHIVE_RECALLS)).unwrap();
            std::os::unix::fs::symlink(&outside_log, ws.state.join(ARCHIVE_RECALLS)).unwrap();
            let sym_recalls = archive_recalls(&ws.state, since);
            assert_eq!(sym_recalls.count, 0);
            assert_eq!(sym_recalls.bytes, 0);

            let outside_rec = outside.path().join("recalls.json");
            fs::write(&outside_rec, r#"{"full":1,"bytes":500}"#).unwrap();
            fs::remove_file(run_dir.join("recalls.json")).unwrap();
            std::os::unix::fs::symlink(&outside_rec, run_dir.join("recalls.json")).unwrap();
            assert!(get::<Recalls>(&run_dir.join("recalls.json")).is_err());
            assert_eq!(replayed(&run_dir, true), Replayed::default());
        }
    }

    #[test]
    fn current_cached_bounds_file_size_and_refuses_fifo() {
        let (_dir, ws) = temp_workspace();
        fs::write(ws.root.join(".justless.toml"), "max_file_bytes = 256\n").unwrap();
        fs::write(ws.root.join("small.rs"), "pub fn ok() {}\n").unwrap();
        fs::write(ws.root.join("big.rs"), "a".repeat(512)).unwrap();

        let small_digest = capture::source_digest(b"pub fn ok() {}\n");
        let big_digest = capture::source_digest(&vec![b'a'; 512]);
        let mut cache = HashMap::new();
        assert!(current_cached(&ws, &mut cache, "small.rs", &small_digest));
        assert!(!current_cached(&ws, &mut cache, "big.rs", &big_digest));
        assert_eq!(cache.get("big.rs"), Some(&None));

        #[cfg(unix)]
        {
            use std::process::Command;
            use std::sync::mpsc;
            use std::time::Duration;

            let fifo_path = ws.root.join("pipe.rs");
            assert!(
                Command::new("mkfifo")
                    .arg(&fifo_path)
                    .status()
                    .unwrap()
                    .success()
            );
            let root_clone = ws.root.clone();
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                let ws = Workspace::discover(Some(&root_clone)).unwrap();
                let mut cache = HashMap::new();
                let matched = current_cached(&ws, &mut cache, "pipe.rs", "deadbeef");
                let _ = tx.send((matched, cache.get("pipe.rs").cloned()));
            });
            match rx.recv_timeout(Duration::from_secs(2)) {
                Ok((matched, entry)) => {
                    assert!(!matched);
                    assert_eq!(entry, Some(None));
                }
                Err(_) => panic!("current_cached blocked on a FIFO"),
            }
        }
    }
}
