use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::sync::LazyLock;
use std::time::UNIX_EPOCH;

use anyhow::{Context, Result, bail, ensure};
use clap::{Arg, ArgGroup, ArgMatches, Command};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::capture::{Counted, source_digest};
use crate::history::{age, human_bytes, now_ms};
use justless_core::view_util::strip_ansi_cow as strip_ansi;
use justless_core::workspace::{Settings, Workspace, private_dir};

pub fn commands() -> Vec<Command<'static>> {
    vec![
        Command::new("mask").about("Replace older tool outputs in an outbound model request with recoverable references")
            .arg(justless_core::cli_args::number("keep", "3", "Number of newest tool results to retain"))
            .arg(justless_core::cli_args::number("min-bytes", "1024", "Smallest result eligible for retirement"))
            .arg(justless_core::cli_args::number("trigger-bytes", "0", "Only retire once eligible tool data reaches this size"))
            .arg(
                Arg::new("keep-tool")
                    .long("keep-tool")
                    .value_name("NAME")
                    .multiple_occurrences(true)
                    .help("Never retire results from this tool name (repeatable)"),
            )
            .arg(
                Arg::new("pin")
                    .long("pin")
                    .value_name("CALL_ID")
                    .multiple_occurrences(true)
                    .help("Never retire the tool call with this ID (repeatable)"),
            )
            .arg(Arg::new("stats").long("stats").help("Write byte counts to stderr"))
            .arg(Arg::new("restore").long("restore").help("Expand all archived references in a request"))
            .arg(Arg::new("model").long("model").value_name("ID").help("Model the request is for; overrides its `model` field")),
        Command::new("recall").about("Recover an archived tool result")
            .arg(Arg::new("id").value_name("ID").help("Recall ID from a placeholder, or a tool_use ID the proxy archived"))
            .arg(Arg::new("tool-use").long("tool-use").value_name("TOOL_USE_ID").help("Print a result the proxy archived, by its tool_use ID"))
            .arg(Arg::new("list").long("list").value_name("TEXT").min_values(0).max_values(1).help("List archived tool results whose tool or call matches TEXT"))
            .arg(justless_core::cli_args::number("limit", "20", "Maximum rows for --list or matching lines for --grep"))
            .arg(Arg::new("from").long("from").value_name("N").help("First line to print, inclusive"))
            .arg(Arg::new("to").long("to").value_name("N").help("Last line to print, inclusive"))
            .arg(Arg::new("grep").long("grep").value_name("TEXT").help("Print only numbered lines that contain TEXT"))
            .arg(Arg::new("json").long("json").conflicts_with_all(&["list", "from", "to", "grep"]).help("Emit the original typed JSON value"))
            .group(ArgGroup::new("target").required(true).args(&["id", "tool-use", "list"])),
    ]
}

const PREFIX: &str = "[justless recall ";
/// Hard per-observation archive read cap so an externally planted or corrupted
/// file cannot force an unbounded read.
const MAX_OBSERVATION_BYTES: u64 = 128 * 1024 * 1024;
/// Hard cap for small `.justless/tool-uses/<hash>.json` and prune-state metadata files.
const MAX_TOOL_USE_META_BYTES: u64 = 64 * 1024;

fn valid_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn recover_with_cap(ws: &Workspace, id: &str, max_bytes: u64) -> Result<Value> {
    ensure!(
        valid_id(id),
        "invalid observation ID {id:?}: expected 64 lowercase hex characters"
    );
    let rel = format!(".justless/observations/{id}.json");
    let raw_path = ws.root.join(&rel);
    match fs::symlink_metadata(&raw_path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            bail!(
                "no archived observation for {id}; it may have been pruned or belong to another workspace (try `{} recall --list`)",
                ws.justless()
            );
        }
        Err(error) => {
            return Err(error).with_context(|| format!("inspect archived observation {id}"));
        }
        Ok(_) => {}
    }
    let path = ws.source_path(&rel)?;
    let bytes = match justless_core::text::read_regular_capped_nofollow(&path, max_bytes) {
        Ok(bytes) => bytes,
        Err(error) if justless_core::text::is_over_cap(&error) => {
            bail!(
                "archived observation {id} exceeds maximum size ({})",
                human_bytes(max_bytes)
            );
        }
        Err(error) => return Err(error).with_context(|| format!("read archived observation {id}")),
    };
    ensure!(
        source_digest(&bytes) == id,
        "observation checksum mismatch for {id}"
    );
    serde_json::from_slice(&bytes)
        .with_context(|| format!("corrupt archived observation {id} (invalid UTF-8 or JSON)"))
}

fn recover(ws: &Workspace, id: &str) -> Result<Value> {
    recover_with_cap(ws, id, MAX_OBSERVATION_BYTES)
}

fn verify_archived(ws: &Workspace, id: &str, meta: &fs::Metadata, expected: &[u8]) -> Result<()> {
    ensure!(
        !meta.file_type().is_symlink() && meta.is_file(),
        "expected a workspace file: .justless/observations/{id}.json"
    );
    ensure!(
        meta.len() == expected.len() as u64,
        "observation checksum mismatch"
    );
    let path = ws.source_path(&format!(".justless/observations/{id}.json"))?;
    let existing =
        match justless_core::text::read_regular_capped_nofollow(&path, expected.len() as u64) {
            Ok(bytes) => bytes,
            Err(error) if justless_core::text::is_over_cap(&error) => {
                bail!("observation checksum mismatch");
            }
            Err(error) => return Err(error.into()),
        };
    ensure!(existing == expected, "observation checksum mismatch");
    Ok(())
}

const OBS_PRUNE_STATE: &str = "observations-prune-state.json";
/// Keep at least this many newest observations (and tool-use index entries) so
/// active-session `recall` IDs stay available even under tight byte budgets.
const MIN_KEEP_OBSERVATIONS: usize = 32;
/// Small byte caps (tight budgets or tests) skip the amortized fast path and
/// scan immediately so retention stays deterministic.
const FAST_PRUNE_MIN_BYTES: u64 = 1024 * 1024;
/// Re-audit exact disk usage at least this often even while estimated bytes stay
/// under `max_archive_bytes`.
const OBS_PRUNE_AUDIT_INTERVAL: usize = 64;

#[derive(Default, Serialize, Deserialize)]
struct ObsPruneState {
    obs_upper_bytes: u64,
    tool_use_upper_bytes: u64,
    writes_since_audit: usize,
    /// True when the last audit left `.justless/observations/` above
    /// `max_archive_bytes` only because surviving entries were at or below
    /// `MIN_KEEP_OBSERVATIONS`. Enables a bounded cooldown instead of
    /// re-scanning the directory on every write.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    obs_at_floor: bool,
    /// Same floor cooldown for `.justless/tool-uses/`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    tool_uses_at_floor: bool,
}

struct StoredArchiveFile {
    id: String,
    file_name: String,
    path: PathBuf,
    size: u64,
    modified_ns: u128,
}

#[derive(Deserialize)]
struct ToolUseObservationRef {
    observation: String,
}

fn load_obs_prune_state(ws: &Workspace) -> Option<ObsPruneState> {
    let bytes = justless_core::text::read_regular_capped_nofollow(
        &ws.state.join(OBS_PRUNE_STATE),
        MAX_TOOL_USE_META_BYTES,
    )
    .ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn save_obs_prune_state(ws: &Workspace, state: &ObsPruneState) {
    let Ok(bytes) = serde_json::to_vec(state) else {
        return;
    };
    let path = ws.state.join(OBS_PRUNE_STATE);
    if fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return;
    }
    let Ok(mut temporary) = tempfile::NamedTempFile::new_in(&ws.state) else {
        return;
    };
    if temporary.write_all(&bytes).is_ok() {
        let _ = temporary.persist(&path);
    }
}

fn is_real_state_dir(path: &std::path::Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| {
        if !meta.is_dir() || meta.file_type().is_symlink() {
            return false;
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
            if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return false;
            }
        }
        true
    })
}

fn is_real_regular_file(meta: &fs::Metadata) -> bool {
    if !meta.is_file() || meta.file_type().is_symlink() {
        return false;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return false;
        }
    }
    true
}

fn modified_nanos(meta: &fs::Metadata) -> u128 {
    meta.modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |duration| duration.as_nanos())
}

/// Validates that an observation archive file at `path` is a non-empty real
/// regular file within `MAX_OBSERVATION_BYTES`, matches SHA-256 `id`, and
/// parses as valid UTF-8 JSON. Returns a short static reason when corrupt or
/// partially written so `--list` and pruning can skip it with a warning.
fn verify_observation_file(
    path: &std::path::Path,
    id: &str,
) -> std::result::Result<(), &'static str> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Err("missing"),
        Err(_) => return Err("unreadable"),
    };
    if !is_real_regular_file(&meta) {
        return Err("not a regular file");
    }
    if meta.len() == 0 {
        return Err("empty or partially written");
    }
    let bytes = match justless_core::text::read_regular_capped_nofollow(path, MAX_OBSERVATION_BYTES)
    {
        Ok(bytes) => bytes,
        Err(error) if justless_core::text::is_over_cap(&error) => {
            return Err("exceeds maximum size");
        }
        Err(_) => return Err("unreadable"),
    };
    if source_digest(&bytes) != id {
        return Err("checksum mismatch or partially written");
    }
    if serde_json::from_slice::<serde::de::IgnoredAny>(&bytes).is_err() {
        return Err("corrupt JSON");
    }
    Ok(())
}

/// Prunes the oldest `<64-hex>.json` files under `.justless/observations/` when
/// total bytes exceed `max_bytes`, always keeping every ID in `keep_obs` and at
/// least `MIN_KEEP_OBSERVATIONS` newest entries. Routine hot-path pruning uses
/// metadata only (never reading, hashing, or JSON-parsing healthy files and
/// never writing to stderr). Never follows symlinks, never deletes `.gitignore`
/// or non-observation files, and ignores benign races.
/// Returns `(surviving_bytes, surviving_count, removed_observation_ids)`.
fn prune_observations_dir(
    ws: &Workspace,
    max_bytes: u64,
    keep_obs: &HashSet<&str>,
) -> (u64, usize, HashSet<String>) {
    prune_observations_dir_inner(ws, max_bytes, keep_obs, None)
}

#[cfg(test)]
fn prune_observations_dir_with_warn(
    ws: &Workspace,
    max_bytes: u64,
    keep_obs: &HashSet<&str>,
    warn: &mut impl Write,
) -> (u64, HashSet<String>) {
    let (bytes, _, removed) = prune_observations_dir_inner(ws, max_bytes, keep_obs, Some(warn));
    (bytes, removed)
}

fn prune_observations_dir_inner(
    ws: &Workspace,
    max_bytes: u64,
    keep_obs: &HashSet<&str>,
    mut warn: Option<&mut dyn Write>,
) -> (u64, usize, HashSet<String>) {
    let dir = ws.state.join("observations");
    if !is_real_state_dir(&dir) {
        return (0, 0, HashSet::new());
    }
    let Ok(listing) = fs::read_dir(&dir) else {
        return (0, 0, HashSet::new());
    };
    let mut entries = Vec::new();
    let mut total_bytes = 0u64;
    for entry in listing.flatten() {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        let Some(id) = name.strip_suffix(".json").filter(|id| valid_id(id)) else {
            continue;
        };
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !is_real_regular_file(&meta) {
            continue;
        }
        let size = meta.len();
        if let Some(w) = warn.as_deref_mut() {
            if !keep_obs.contains(id)
                && let Err(reason) = verify_observation_file(&path, id)
            {
                let _ = writeln!(
                    w,
                    "justless: skipping corrupt observation {name} during pruning ({reason})"
                );
                continue;
            }
        } else if !keep_obs.contains(id) && (size == 0 || size > MAX_OBSERVATION_BYTES) {
            continue;
        }
        total_bytes = total_bytes.saturating_add(size);
        entries.push(StoredArchiveFile {
            id: id.to_owned(),
            file_name: name.to_owned(),
            path,
            size,
            modified_ns: modified_nanos(&meta),
        });
    }
    if total_bytes <= max_bytes || entries.len() <= MIN_KEEP_OBSERVATIONS {
        return (total_bytes, entries.len(), HashSet::new());
    }
    entries.sort_unstable_by(|a, b| {
        a.modified_ns
            .cmp(&b.modified_ns)
            .then_with(|| a.file_name.cmp(&b.file_name))
    });
    let mut remaining = entries.len();
    let mut removed = HashSet::new();
    for entry in entries {
        if total_bytes <= max_bytes || remaining <= MIN_KEEP_OBSERVATIONS {
            break;
        }
        if keep_obs.contains(entry.id.as_str()) {
            continue;
        }
        if !fs::symlink_metadata(&entry.path).is_ok_and(|meta| is_real_regular_file(&meta)) {
            continue;
        }
        match fs::remove_file(&entry.path) {
            Ok(()) => {
                total_bytes = total_bytes.saturating_sub(entry.size);
                remaining = remaining.saturating_sub(1);
                removed.insert(entry.id);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                total_bytes = total_bytes.saturating_sub(entry.size);
                remaining = remaining.saturating_sub(1);
                removed.insert(entry.id);
            }
            Err(_) => {}
        }
    }
    (total_bytes, remaining, removed)
}

/// Removes `.justless/tool-uses/<64-hex>.json` entries whose referenced
/// observation was just pruned, then enforces the same `max_bytes` /
/// `MIN_KEEP_OBSERVATIONS` mtime cap on `.justless/tool-uses/`. Routine
/// hot-path pruning skips reading tool-use files whenever `removed_obs` is
/// empty and never writes to stderr. Never deletes `keep_file`, `.gitignore`,
/// non-JSON files, or symlinks.
fn prune_tool_uses_dir(
    ws: &Workspace,
    max_bytes: u64,
    keep_file: Option<&str>,
    removed_obs: &HashSet<String>,
) -> (u64, usize) {
    prune_tool_uses_dir_inner(ws, max_bytes, keep_file, removed_obs, None)
}

#[cfg(test)]
fn prune_tool_uses_dir_with_warn(
    ws: &Workspace,
    max_bytes: u64,
    keep_file: Option<&str>,
    removed_obs: &HashSet<String>,
    warn: &mut impl Write,
) -> u64 {
    prune_tool_uses_dir_inner(ws, max_bytes, keep_file, removed_obs, Some(warn)).0
}

fn prune_tool_uses_dir_inner(
    ws: &Workspace,
    max_bytes: u64,
    keep_file: Option<&str>,
    removed_obs: &HashSet<String>,
    mut warn: Option<&mut dyn Write>,
) -> (u64, usize) {
    let dir = ws.state.join("tool-uses");
    if !is_real_state_dir(&dir) {
        return (0, 0);
    }
    let Ok(listing) = fs::read_dir(&dir) else {
        return (0, 0);
    };
    let mut entries = Vec::new();
    let mut total_bytes = 0u64;
    for entry in listing.flatten() {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        let Some(id) = name.strip_suffix(".json").filter(|id| valid_id(id)) else {
            continue;
        };
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !is_real_regular_file(&meta) {
            continue;
        }
        let size = meta.len();
        let should_read = keep_file != Some(name) && (warn.is_some() || !removed_obs.is_empty());
        if should_read {
            let parsed =
                justless_core::text::read_regular_capped_nofollow(&path, MAX_TOOL_USE_META_BYTES)
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<ToolUseObservationRef>(&bytes).ok())
                    .filter(|tu| valid_id(&tu.observation));
            let Some(tu) = parsed else {
                if let Some(w) = warn.as_deref_mut() {
                    let _ = writeln!(
                        w,
                        "justless: skipping corrupt tool-use index {name} during pruning"
                    );
                }
                continue;
            };
            if !removed_obs.is_empty()
                && removed_obs.contains(&tu.observation)
                && fs::symlink_metadata(&path).is_ok_and(|m| is_real_regular_file(&m))
            {
                match fs::remove_file(&path) {
                    Ok(()) => continue,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(_) => {}
                }
            }
        } else if keep_file != Some(name) && (size == 0 || size > MAX_TOOL_USE_META_BYTES) {
            continue;
        }
        total_bytes = total_bytes.saturating_add(size);
        entries.push(StoredArchiveFile {
            id: id.to_owned(),
            file_name: name.to_owned(),
            path,
            size,
            modified_ns: modified_nanos(&meta),
        });
    }
    if total_bytes <= max_bytes || entries.len() <= MIN_KEEP_OBSERVATIONS {
        return (total_bytes, entries.len());
    }
    entries.sort_unstable_by(|a, b| {
        a.modified_ns
            .cmp(&b.modified_ns)
            .then_with(|| a.file_name.cmp(&b.file_name))
    });
    let mut remaining = entries.len();
    for entry in entries {
        if total_bytes <= max_bytes || remaining <= MIN_KEEP_OBSERVATIONS {
            break;
        }
        if keep_file == Some(entry.file_name.as_str()) {
            continue;
        }
        if !fs::symlink_metadata(&entry.path).is_ok_and(|meta| is_real_regular_file(&meta)) {
            continue;
        }
        match fs::remove_file(&entry.path) {
            Ok(()) => {
                total_bytes = total_bytes.saturating_sub(entry.size);
                remaining = remaining.saturating_sub(1);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                total_bytes = total_bytes.saturating_sub(entry.size);
                remaining = remaining.saturating_sub(1);
            }
            Err(_) => {}
        }
    }
    (total_bytes, remaining)
}

/// Amortized size-bounded retention across `.justless/observations/` and
/// `.justless/tool-uses/`. Stays O(1) on normal calls via
/// `.justless/observations-prune-state.json` and runs a metadata-only scan
/// whenever estimated bytes exceed `max_archive_bytes` (with a bounded floor
/// cooldown when surviving entries are `<= MIN_KEEP_OBSERVATIONS`), every
/// `OBS_PRUNE_AUDIT_INTERVAL` writes, or under small caps
/// (`< FAST_PRUNE_MIN_BYTES`). Fail-silent so a benign pruning race or
/// unreadable settings file never fails `archive()`.
fn maybe_prune_observations_keeping(
    ws: &Workspace,
    keep_obs: &HashSet<&str>,
    keep_tool_use_file: Option<&str>,
    added_obs_bytes: u64,
    added_tool_use_bytes: u64,
) {
    let max_bytes = ws.settings().map_or_else(
        |_| Settings::default().max_archive_bytes,
        |settings| settings.max_archive_bytes,
    );
    if max_bytes >= FAST_PRUNE_MIN_BYTES
        && let Some(mut state) = load_obs_prune_state(ws)
    {
        let audit_limit = if state.obs_at_floor || state.tool_uses_at_floor {
            MIN_KEEP_OBSERVATIONS
        } else {
            OBS_PRUNE_AUDIT_INTERVAL
        };
        if state.writes_since_audit < audit_limit {
            let next_obs = state.obs_upper_bytes.saturating_add(added_obs_bytes);
            let next_tool_uses = state
                .tool_use_upper_bytes
                .saturating_add(added_tool_use_bytes);
            let obs_ok = next_obs <= max_bytes || state.obs_at_floor;
            let tool_uses_ok = next_tool_uses <= max_bytes || state.tool_uses_at_floor;
            if obs_ok && tool_uses_ok {
                state.obs_upper_bytes = next_obs;
                state.tool_use_upper_bytes = next_tool_uses;
                state.writes_since_audit += 1;
                if next_obs <= max_bytes {
                    state.obs_at_floor = false;
                }
                if next_tool_uses <= max_bytes {
                    state.tool_uses_at_floor = false;
                }
                save_obs_prune_state(ws, &state);
                return;
            }
        }
    }
    let (obs_bytes, obs_count, removed_obs) = prune_observations_dir(ws, max_bytes, keep_obs);
    let (tool_use_bytes, tool_use_count) =
        prune_tool_uses_dir(ws, max_bytes, keep_tool_use_file, &removed_obs);
    save_obs_prune_state(
        ws,
        &ObsPruneState {
            obs_upper_bytes: obs_bytes,
            tool_use_upper_bytes: tool_use_bytes,
            writes_since_audit: 0,
            obs_at_floor: obs_bytes > max_bytes && obs_count <= MIN_KEEP_OBSERVATIONS,
            tool_uses_at_floor: tool_use_bytes > max_bytes
                && tool_use_count <= MIN_KEEP_OBSERVATIONS,
        },
    );
}

fn maybe_prune_observations(
    ws: &Workspace,
    keep_obs_id: Option<&str>,
    keep_tool_use_file: Option<&str>,
    added_obs_bytes: u64,
    added_tool_use_bytes: u64,
) {
    let mut keep_obs = HashSet::new();
    if let Some(id) = keep_obs_id {
        keep_obs.insert(id);
    }
    maybe_prune_observations_keeping(
        ws,
        &keep_obs,
        keep_tool_use_file,
        added_obs_bytes,
        added_tool_use_bytes,
    );
}

/// Archives pre-serialized JSON `bytes` under their SHA-256 ID, returning
/// `(id, newly_written_bytes)` without triggering retention pruning.
///
/// Idempotent fast-path: when `<id>.json` already exists on disk, verifies its
/// containment, size and exact bytes without rewriting or re-parsing JSON.
fn archive_serialized_inner(ws: &Workspace, bytes: &[u8]) -> Result<(String, u64)> {
    let id = source_digest(bytes);
    let directory = ws.state.join("observations");
    let path = directory.join(format!("{id}.json"));
    match fs::symlink_metadata(&path) {
        Ok(meta) => {
            verify_archived(ws, &id, &meta, bytes)?;
            return Ok((id, 0));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    ws.prepare_state()?;
    private_dir(&directory)?;
    let mut temporary = tempfile::NamedTempFile::new_in(&directory)?;
    temporary.write_all(bytes)?;
    match temporary.persist_noclobber(&path) {
        Ok(_) => Ok((id, bytes.len() as u64)),
        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
            let meta = fs::symlink_metadata(&path)?;
            verify_archived(ws, &id, &meta, bytes)?;
            Ok((id, 0))
        }
        Err(error) => Err(error.error.into()),
    }
}

/// Archives pre-serialized JSON `bytes` under their SHA-256 ID.
///
/// Idempotent fast-path: when `<id>.json` already exists on disk, verifies its
/// containment, size and exact bytes without rewriting or re-parsing JSON.
fn archive_serialized(ws: &Workspace, bytes: &[u8]) -> Result<String> {
    let (id, added) = archive_serialized_inner(ws, bytes)?;
    if added > 0 {
        maybe_prune_observations(ws, Some(&id), None, added, 0);
    }
    Ok(id)
}

pub fn archive(ws: &Workspace, value: &Value) -> Result<String> {
    let bytes = serde_json::to_vec(value)?;
    archive_serialized(ws, &bytes)
}

/// An archived tool result, indexed by the tool_use ID the request carried it under.
#[derive(Serialize, Deserialize)]
struct ToolUse {
    id: String,
    observation: String,
    tool: String,
    call: String,
    /// The call's compact input JSON, cut near 512 bytes, for `--list` matching.
    #[serde(default)]
    input: String,
    bytes: u64,
    is_error: bool,
    first_seen_ms: u64,
}

/// What `recall` prints of a text result: all of it, a line range, or the
/// numbered lines that contain some text.
struct Selection<'a> {
    from: usize,
    to: usize,
    grep: Option<&'a str>,
    limit: usize,
}

impl<'a> Selection<'a> {
    fn of(args: &'a ArgMatches) -> Result<Self> {
        let line = |name: &str| -> Result<Option<usize>> {
            args.value_of(name)
                .map(|value| {
                    value
                        .parse::<usize>()
                        .ok()
                        .filter(|&n| n > 0)
                        .with_context(|| format!("--{name} expects a line number from 1"))
                })
                .transpose()
        };
        let (from, to) = (
            line("from")?.unwrap_or(1),
            line("to")?.unwrap_or(usize::MAX),
        );
        ensure!(from <= to, "--from must not be after --to");
        Ok(Self {
            from,
            to,
            grep: args.value_of("grep"),
            limit: justless_core::cli_args::read_num(args, "limit", 1)?,
        })
    }

    fn whole(&self) -> bool {
        self.from == 1 && self.to == usize::MAX && self.grep.is_none()
    }

    /// Prints the selected part of `text`: every byte, the exact bytes of a line
    /// range, or numbered matching lines for `--grep`. Returns the bytes printed.
    fn print(&self, text: &[u8]) -> Result<u64> {
        let mut out = Counted::new(io::stdout().lock());
        self.write(&mut out, text)?;
        Ok(out.written)
    }

    fn write(&self, out: &mut impl Write, text: &[u8]) -> Result<()> {
        if self.whole() {
            out.write_all(text)?;
            return Ok(());
        }
        let lines = text
            .split_inclusive(|&byte| byte == b'\n')
            .enumerate()
            .map(|(i, line)| (i + 1, line))
            .skip(self.from - 1)
            .take_while(|(number, _)| *number <= self.to);
        let Some(needle) = self.grep else {
            for (_, line) in lines {
                out.write_all(line)?;
            }
            return Ok(());
        };
        // Every match is counted, so a last line can say what the limit left out.
        let mut shown = 0;
        let mut found = 0;
        for (number, line) in lines {
            let line = String::from_utf8_lossy(line);
            let line = line.trim_end_matches(['\r', '\n']);
            let Some(at) = line.find(needle) else {
                continue;
            };
            found += 1;
            if shown == self.limit {
                continue;
            }
            // Long lines are cut around the match, as `justless search` does.
            let start = line.floor_char_boundary(at.saturating_sub(100));
            let end = line.floor_char_boundary((start + 400).min(line.len()));
            writeln!(out, "{number}: {}", &line[start..end])?;
            shown += 1;
        }
        if found == 0 {
            writeln!(out, "No line matches {needle:?}.")?;
        } else if shown < found {
            writeln!(
                out,
                "[{shown} of {found} matching lines shown; --limit {found} shows all]"
            )?;
        }
        Ok(())
    }
}

/// Writes the typed JSON value of an archived result. Returns the bytes printed.
fn print_json(value: &Value) -> Result<u64> {
    let mut out = Counted::new(io::stdout().lock());
    serde_json::to_writer(&mut out, value)?;
    Ok(out.written)
}

pub fn valid_tool_use_id(id: &str) -> bool {
    (1..=200).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

fn tool_use_path(ws: &Workspace, id: &str) -> std::path::PathBuf {
    // Hashing the ID keeps entries apart on case-insensitive file systems.
    ws.state
        .join("tool-uses")
        .join(format!("{}.json", source_digest(id.as_bytes())))
}

/// Archives one tool result under its tool_use ID. The first copy wins, so a result
/// the client later trims stays recoverable. Returns whether a new entry was made.
/// The call an archived result answered.
pub struct ToolCall<'a> {
    pub id: &'a str,
    pub tool: &'a str,
    /// A one-line summary, such as a path, a command or a pattern.
    pub summary: &'a str,
    pub input: &'a Value,
}

/// A call's compact input JSON, cut at a character boundary near 512 bytes.
fn input_text(input: &Value) -> String {
    if input.is_null() {
        return String::new();
    }
    let text = serde_json::to_string(input).unwrap_or_default();
    text[..text.floor_char_boundary(512)].to_owned()
}

pub fn archive_tool_use(
    ws: &Workspace,
    call: &ToolCall,
    content: &Value,
    is_error: bool,
) -> Result<bool> {
    let id = call.id;
    ensure!(valid_tool_use_id(id), "invalid tool_use ID");
    let path = tool_use_path(ws, id);
    if fs::symlink_metadata(&path).is_ok() {
        return Ok(false);
    }
    ws.prepare_state()?;
    let directory = ws.state.join("tool-uses");
    private_dir(&directory)?;
    let bytes = serde_json::to_vec(content)?;
    let (observation, obs_added) = archive_serialized_inner(ws, &bytes)?;
    let entry = ToolUse {
        id: id.to_owned(),
        observation: observation.clone(),
        tool: call.tool.to_owned(),
        call: call.summary.to_owned(),
        input: input_text(call.input),
        bytes: bytes.len() as u64,
        is_error,
        first_seen_ms: now_ms(),
    };
    let entry_bytes = serde_json::to_vec(&entry)?;
    let mut temporary = tempfile::NamedTempFile::new_in(&directory)?;
    temporary.write_all(&entry_bytes)?;
    match temporary.persist_noclobber(&path) {
        Ok(_) => {
            let keep_tool_use = path.file_name().and_then(|name| name.to_str());
            maybe_prune_observations(
                ws,
                Some(&observation),
                keep_tool_use,
                obs_added,
                entry_bytes.len() as u64,
            );
            Ok(true)
        }
        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
            if obs_added > 0 {
                maybe_prune_observations(ws, Some(&observation), None, obs_added, 0);
            }
            Ok(false)
        }
        Err(error) => Err(error.error.into()),
    }
}

/// Scans `.justless/tool-uses/` and `.justless/observations/` for `--list`,
/// skipping corrupt, partially written, or unreadable files with human-readable
/// warnings instead of aborting.
fn scan_tool_uses(ws: &Workspace) -> Result<(Vec<ToolUse>, Vec<String>)> {
    let mut entries = Vec::new();
    let mut warnings = Vec::new();
    let mut warned_obs = HashSet::new();
    let obs_dir = ws.state.join("observations");
    let tool_uses_dir = ws.state.join("tool-uses");

    match fs::read_dir(&tool_uses_dir) {
        Ok(listing) => {
            for file in listing.flatten() {
                let path = file.path();
                if path.extension().is_none_or(|e| e != "json") {
                    continue;
                }
                let name = file.file_name().to_string_lossy().into_owned();
                let Ok(meta) = fs::symlink_metadata(&path) else {
                    continue;
                };
                if !is_real_regular_file(&meta) {
                    continue;
                }
                let bytes = match justless_core::text::read_regular_capped_nofollow(
                    &path,
                    MAX_TOOL_USE_META_BYTES,
                ) {
                    Ok(bytes) => bytes,
                    Err(error) if justless_core::text::is_over_cap(&error) => {
                        warnings.push(format!(
                            "justless: skipping tool-use index {name} (exceeds maximum size)"
                        ));
                        continue;
                    }
                    Err(_) => {
                        warnings.push(format!(
                            "justless: skipping unreadable tool-use index {name}"
                        ));
                        continue;
                    }
                };
                let entry = match serde_json::from_slice::<ToolUse>(&bytes) {
                    Ok(entry) if valid_tool_use_id(&entry.id) && valid_id(&entry.observation) => {
                        entry
                    }
                    _ => {
                        warnings.push(format!("justless: skipping corrupt tool-use index {name}"));
                        continue;
                    }
                };
                let obs_path = obs_dir.join(format!("{}.json", entry.observation));
                if let Err(reason) = verify_observation_file(&obs_path, &entry.observation) {
                    warned_obs.insert(entry.observation.clone());
                    warnings.push(format!(
                        "justless: skipping tool result {} (observation {}.json is {reason})",
                        entry.id, entry.observation
                    ));
                    continue;
                }
                entries.push(entry);
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }

    // Also audit `.justless/observations/` so standalone corrupt or partially
    // written observation files (from `mask` or interrupted writes) are flagged
    // cleanly during `--list` without aborting.
    if is_real_state_dir(&obs_dir)
        && let Ok(listing) = fs::read_dir(&obs_dir)
    {
        for file in listing.flatten() {
            let file_name = file.file_name();
            let Some(name) = file_name.to_str() else {
                continue;
            };
            let Some(id) = name.strip_suffix(".json").filter(|id| valid_id(id)) else {
                continue;
            };
            if warned_obs.contains(id) {
                continue;
            }
            let path = file.path();
            if !fs::symlink_metadata(&path).is_ok_and(|meta| is_real_regular_file(&meta)) {
                continue;
            }
            if let Err(reason) = verify_observation_file(&path, id) {
                warned_obs.insert(id.to_owned());
                warnings.push(format!(
                    "justless: skipping corrupt observation {name} ({reason})"
                ));
            }
        }
    }

    entries.sort_by(|a, b| b.first_seen_ms.cmp(&a.first_seen_ms).then(a.id.cmp(&b.id)));
    warnings.sort();
    Ok((entries, warnings))
}

#[cfg(test)]
fn tool_uses(ws: &Workspace) -> Result<Vec<ToolUse>> {
    Ok(scan_tool_uses(ws)?.0)
}

/// Prints an archived result by its tool_use ID. Returns the bytes printed.
fn recall_tool_use(ws: &Workspace, id: &str, as_json: bool, selection: &Selection) -> Result<u64> {
    ensure!(valid_tool_use_id(id), "invalid tool_use ID");
    let entry: ToolUse = match justless_core::text::read_regular_capped_nofollow(
        &tool_use_path(ws, id),
        MAX_TOOL_USE_META_BYTES,
    ) {
        Ok(bytes) => serde_json::from_slice(&bytes).context("read tool result index")?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            bail!(
                "no archived tool result for {id}; try `{} recall --list TEXT`",
                ws.justless()
            )
        }
        Err(error) if justless_core::text::is_over_cap(&error) => {
            bail!("tool result index for {id} exceeds maximum size")
        }
        Err(error) => return Err(error.into()),
    };
    ensure!(entry.id == id, "tool result index mismatch for {id}");
    let value = recover(ws, &entry.observation)?;
    if as_json {
        return print_json(&value);
    }
    match &value {
        Value::Null => Ok(0),
        Value::String(text) => selection.print(text.as_bytes()),
        Value::Array(blocks) => {
            let parts: Vec<String> = blocks.iter().map(block_text).collect();
            selection.print(parts.join("\n").as_bytes())
        }
        other => selection.print(&serde_json::to_vec(other)?),
    }
}

/// A content block as text: text blocks verbatim, anything else as a note that
/// points to the exact JSON.
fn block_text(block: &Value) -> String {
    if block["type"] == "text"
        && let Some(text) = block["text"].as_str()
    {
        return text.to_owned();
    }
    let source = &block["source"];
    match (source["media_type"].as_str(), source["data"].as_str()) {
        (Some(media), Some(data)) => format!(
            "[{media} · {} base64 · use --json]",
            human_bytes(data.len() as u64)
        ),
        _ => format!(
            "[{} · use --json]",
            block["type"].as_str().unwrap_or("block")
        ),
    }
}

fn list_tool_uses(ws: &Workspace, text: Option<&str>, limit: usize) -> Result<()> {
    list_tool_uses_to(ws, text, limit, &mut io::stdout().lock(), &mut io::stderr())
}

fn list_tool_uses_to(
    ws: &Workspace,
    text: Option<&str>,
    limit: usize,
    out: &mut impl Write,
    err: &mut impl Write,
) -> Result<()> {
    let (entries, warnings) = scan_tool_uses(ws)?;
    for warning in warnings {
        let _ = writeln!(err, "{warning}");
    }
    if entries.is_empty() {
        let justless = ws.justless();
        writeln!(
            out,
            "No archived tool results yet. `{justless} wrap claude` and `{justless} proxy` archive them."
        )?;
        return Ok(());
    }
    let needle = text.map(str::to_ascii_lowercase);
    let matching: Vec<&ToolUse> = entries
        .iter()
        .filter(|entry| {
            needle.as_deref().is_none_or(|needle| {
                [&entry.tool, &entry.call, &entry.input]
                    .iter()
                    .any(|field| field.to_ascii_lowercase().contains(needle))
            })
        })
        .collect();
    for entry in matching.iter().take(limit) {
        writeln!(
            out,
            "{}  {}  {}  {}  {}{}",
            entry.id,
            if entry.tool.is_empty() {
                "?"
            } else {
                &entry.tool
            },
            entry.call,
            human_bytes(entry.bytes),
            age(entry.first_seen_ms),
            if entry.is_error { "  error" } else { "" }
        )?;
    }
    let summary = match text {
        Some(text) => format!(
            "{} of {} archived tool results match {text:?}",
            matching.len(),
            entries.len()
        ),
        None => format!("{} archived tool results", entries.len()),
    };
    let shown = matching.len().min(limit);
    let newest = if shown < matching.len() {
        format!(", newest {shown} shown")
    } else {
        String::new()
    };
    writeln!(
        out,
        "{summary}{newest}. Print one with `{} recall --tool-use ID`.",
        ws.justless()
    )?;
    Ok(())
}

/// Claude models whose thinking blocks are not tied to earlier turns, so rewriting
/// an old tool result leaves the rest of the conversation valid.
static UNBOUND_THINKING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^claude-(3-.*|(opus|sonnet|haiku)-4(-.*)?|(opus|sonnet|fable|mythos)-5(-\d{8})?|mythos-preview.*)$",
    )
    .expect("valid model pattern")
});
static VERSION_SUFFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"-v\d+:\d+$").expect("valid suffix pattern"));

/// A provider-qualified model name in first-party form, such as
/// `us.anthropic.claude-opus-4-6-v1:0` or `databricks-claude-opus-5-5` as
/// `claude-opus-4-6` or `claude-opus-5-5`.
fn normalize_model(model: &str) -> String {
    let lower = model.to_ascii_lowercase();
    let mut name = lower.rsplit('/').next().unwrap_or_default();
    // Gateways put their own prefix before the first-party name, joined by a
    // dot, a dash or a colon.
    if let Some(start) = name.rfind("claude-") {
        name = &name[start..];
    }
    for region in ["us.", "eu.", "apac.", "global."] {
        if let Some(rest) = name.strip_prefix(region) {
            name = rest;
            break;
        }
    }
    name = name.strip_prefix("anthropic.").unwrap_or(name);
    name = name.split('@').next().unwrap_or_default();
    name = name.strip_suffix("[1m]").unwrap_or(name);
    VERSION_SUFFIX.replace(name, "").replace('.', "-")
}

/// The reason to leave a request unchanged, or `None` to retire results.
///
/// Rewriting an earlier tool result invalidates every later thinking block on models
/// that tie thinking to the conversation, so Messages requests are rewritten only for
/// an allowlist of other Claude models. The rule depends only on the model, so a
/// retired result never changes back within a conversation.
fn held(request: &Value, model: Option<&str>) -> Option<&'static str> {
    let messages = request["messages"].as_array();
    let opencode = messages.is_some_and(|list| {
        list.iter().any(|m| {
            (m.get("info").is_some() && m.get("parts").is_some())
                || (m["role"] == "tool"
                    && m["content"]
                        .as_array()
                        .is_some_and(|blocks| blocks.iter().any(|b| b["type"] == "tool-result")))
        })
    });
    let chat = messages.is_some_and(|list| {
        list.iter()
            .any(|m| m["role"] == "tool" || m.get("tool_calls").is_some())
    });
    let anthropic = messages.is_some() && !opencode && !chat;
    let Some(model) = model.or_else(|| request["model"].as_str()) else {
        return if opencode {
            Some("model-required")
        } else if reasoning_present(request) {
            Some("reasoning-present")
        } else {
            None
        };
    };
    let name = normalize_model(model);
    // Any name that mentions Claude is held unless it is known to be unbound.
    let claude = name.contains("claude");
    if (!anthropic && !claude) || UNBOUND_THINKING.is_match(&name) {
        None
    } else if claude {
        Some("preserved-thinking")
    } else {
        Some("unknown-model")
    }
}

fn is_non_empty_value(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
        _ => true,
    }
}

/// Whether a tool-call/result wrapper envelope carries protected provider
/// reasoning metadata (Anthropic `thinking`/`redacted_thinking`, OpenAI
/// Responses `reasoning`/`encrypted_content`, Gemini `thought`/
/// `thoughtSignature`/`thought_signature`, OpenCode `providerOptions`/
/// `providerMetadata`/`metadata`), matching `integrations/opencode.js`.
/// Deliberately skips arbitrary user payload fields (`response`, `output`,
/// `input`, `content`) so normal tool outputs containing a `"signature"` key
/// are never falsely protected.
fn has_protected_reasoning_envelope(node: &Value, depth: usize) -> bool {
    if depth > 6 {
        return false;
    }
    let Some(map) = node.as_object() else {
        return node.as_array().is_some_and(|items| {
            items
                .iter()
                .any(|item| has_protected_reasoning_envelope(item, depth + 1))
        });
    };
    if matches!(
        map.get("type").and_then(Value::as_str),
        Some("thinking" | "redacted_thinking" | "reasoning")
    ) || map.get("thought") == Some(&Value::Bool(true))
        || [
            "thoughtSignature",
            "thought_signature",
            "encrypted_content",
            "reasoning_details",
            "thinking_blocks",
            "reasoningEncryptedContent",
        ]
        .iter()
        .any(|k| map.get(*k).is_some_and(is_non_empty_value))
        || (depth > 0 && map.get("signature").is_some_and(is_non_empty_value))
    {
        return true;
    }
    for key in [
        "providerOptions",
        "providerMetadata",
        "metadata",
        "anthropic",
        "google",
        "openai",
    ] {
        if let Some(child) = map.get(key)
            && has_protected_reasoning_envelope(child, depth + 1)
        {
            return true;
        }
    }
    false
}

/// Whether a model-less request carries reasoning tied to its history.
fn reasoning_present(request: &Value) -> bool {
    let non_empty_field = |item: &Value, key: &str| item.get(key).is_some_and(is_non_empty_value);
    let block_has_reasoning = |block: &Value| {
        matches!(
            block["type"].as_str(),
            Some("thinking" | "redacted_thinking" | "reasoning")
        ) || block["thought"] == true
            || non_empty_field(block, "thoughtSignature")
            || non_empty_field(block, "thought_signature")
            || non_empty_field(block, "encrypted_content")
            || non_empty_field(block, "reasoningEncryptedContent")
    };
    let messages = request["messages"].as_array().into_iter().flatten();
    let input = request["input"].as_array().into_iter().flatten();
    if messages.chain(input).any(|item| {
        block_has_reasoning(item)
            || non_empty_field(item, "reasoning_details")
            || non_empty_field(item, "thinking_blocks")
            || item["content"]
                .as_array()
                .is_some_and(|blocks| blocks.iter().any(block_has_reasoning))
            || item["parts"]
                .as_array()
                .is_some_and(|parts| parts.iter().any(|p| has_protected_reasoning_envelope(p, 0)))
    }) {
        return true;
    }
    request["contents"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|content| {
            content["parts"].as_array().is_some_and(|parts| {
                parts
                    .iter()
                    .any(|part| has_protected_reasoning_envelope(part, 0))
            })
        })
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum ReadRange {
    Whole,
    OffsetLimit(Option<u64>, Option<u64>),
    LineSpan(Option<u64>, Option<u64>),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum TargetKey {
    Read {
        path: String,
        range: ReadRange,
    },
    Bash {
        command: String,
        cwd: String,
    },
    Grep {
        pattern: String,
        path: String,
        scope: String,
    },
    Glob {
        pattern: String,
        path: String,
        scope: String,
    },
}

impl TargetKey {
    fn cue_label(&self) -> String {
        match self {
            Self::Read { path, range } => match range {
                ReadRange::Whole
                | ReadRange::OffsetLimit(None, None)
                | ReadRange::LineSpan(None, None) => format!("Read {path}"),
                ReadRange::OffsetLimit(Some(o), Some(l)) => {
                    format!("Read {path} (offset {o}, limit {l})")
                }
                ReadRange::OffsetLimit(Some(o), None) => format!("Read {path} (offset {o})"),
                ReadRange::OffsetLimit(None, Some(l)) => format!("Read {path} (limit {l})"),
                ReadRange::LineSpan(Some(s), Some(e)) => format!("Read {path} (L{s}-{e})"),
                ReadRange::LineSpan(Some(s), None) => format!("Read {path} (L{s}+)"),
                ReadRange::LineSpan(None, Some(e)) => format!("Read {path} (L1-{e})"),
            },
            Self::Bash { command, .. } => format!("Bash {command}"),
            Self::Grep { pattern, path, .. } => {
                if path.is_empty() {
                    format!("Grep {pattern}")
                } else {
                    format!("Grep {pattern} in {path}")
                }
            }
            Self::Glob { pattern, path, .. } => {
                if path.is_empty() {
                    format!("Glob {pattern}")
                } else {
                    format!("Glob {pattern} in {path}")
                }
            }
        }
    }
}

fn normalize_target_path(raw: &str) -> Option<String> {
    let mut s = raw.trim();
    if let Some(rest) = s.strip_prefix("file://") {
        s = rest;
    }
    if s.is_empty() {
        return None;
    }
    let mut collapsed = String::with_capacity(s.len());
    let mut prev_slash = false;
    for ch in s.chars() {
        if ch == '/' {
            if !prev_slash {
                collapsed.push('/');
                prev_slash = true;
            }
        } else {
            prev_slash = false;
            collapsed.push(ch);
        }
    }
    let mut view = collapsed.as_str();
    while let Some(rest) = view.strip_prefix("./") {
        if rest.is_empty() {
            break;
        }
        view = rest;
    }
    if view.len() > 1 {
        view = view.trim_end_matches('/');
    }
    (!view.is_empty()).then(|| view.to_owned())
}

fn normalize_command(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(trimmed.len());
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut pending_space = false;
    for ch in trimmed.chars() {
        if escaped {
            if pending_space && !out.is_empty() {
                out.push(' ');
                pending_space = false;
            }
            out.push(ch);
            escaped = false;
            continue;
        }
        if !in_single && ch == '\\' {
            if pending_space && !out.is_empty() {
                out.push(' ');
                pending_space = false;
            }
            out.push(ch);
            escaped = true;
            continue;
        }
        if !in_double && ch == '\'' {
            if pending_space && !out.is_empty() {
                out.push(' ');
                pending_space = false;
            }
            in_single = !in_single;
            out.push(ch);
            continue;
        }
        if !in_single && ch == '"' {
            if pending_space && !out.is_empty() {
                out.push(' ');
                pending_space = false;
            }
            in_double = !in_double;
            out.push(ch);
            continue;
        }
        if !in_single && !in_double && ch.is_ascii_whitespace() {
            pending_space = true;
        } else {
            if pending_space && !out.is_empty() {
                out.push(' ');
                pending_space = false;
            }
            out.push(ch);
        }
    }
    (!out.is_empty()).then_some(out)
}

fn is_supersedable_bash_command(cmd: &str) -> bool {
    let Some(tokens) = shlex::split(cmd) else {
        return false;
    };
    if tokens.is_empty() {
        return false;
    }
    // Check unquoted redirections in raw command (reject file writes/appends, allow 2>&1 & /dev/null).
    {
        let mut in_single = false;
        let mut in_double = false;
        let mut escaped = false;
        let bytes = cmd.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            let b = bytes[i];
            if escaped {
                escaped = false;
                i += 1;
                continue;
            }
            if !in_single && b == b'\\' {
                escaped = true;
                i += 1;
                continue;
            }
            if !in_double && b == b'\'' {
                in_single = !in_single;
                i += 1;
                continue;
            }
            if !in_single && b == b'"' {
                in_double = !in_double;
                i += 1;
                continue;
            }
            if !in_single && !in_double && b == b'>' {
                let rest = &cmd[i + 1..];
                if rest.starts_with('>') {
                    return false;
                }
                let after = rest.trim_start();
                let safe_dup = rest.starts_with("&1") || rest.starts_with("&2");
                let safe_null = after.starts_with("/dev/null");
                if !safe_dup && !safe_null {
                    return false;
                }
            }
            i += 1;
        }
    }

    // Split on shell control operators (&&, ||, ;, |) and validate each segment.
    let mut segments: Vec<Vec<&str>> = vec![Vec::new()];
    for tok in &tokens {
        if matches!(tok.as_str(), "&&" | "||" | ";" | "|") {
            if !segments.last().is_some_and(Vec::is_empty) {
                segments.push(Vec::new());
            }
        } else {
            segments.last_mut().unwrap().push(tok.as_str());
        }
    }
    for seg in segments {
        if seg.is_empty() {
            continue;
        }
        // Skip leading env assignments (`KEY=VAL`) and common transparent wrappers.
        let mut idx = 0;
        while idx < seg.len() {
            let w = seg[idx];
            if w.contains('=') && !w.starts_with('-') && !w.starts_with('=') {
                idx += 1;
                continue;
            }
            if matches!(w, "env" | "command" | "nice" | "nohup" | "time") {
                idx += 1;
                continue;
            }
            if w == "justless" && seg.get(idx + 1) == Some(&"run") {
                idx += 2;
                while idx < seg.len() && seg[idx] != "--" {
                    idx += 1;
                }
                if idx < seg.len() && seg[idx] == "--" {
                    idx += 1;
                }
                continue;
            }
            break;
        }
        let words = &seg[idx..];
        let Some(&first) = words.first() else {
            continue;
        };
        let prog = std::path::Path::new(first)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(first);
        let rest = &words[1..];
        if matches!(
            prog,
            "rm" | "rmdir"
                | "mv"
                | "cp"
                | "chmod"
                | "chown"
                | "touch"
                | "mkdir"
                | "ln"
                | "dd"
                | "kill"
                | "pkill"
                | "killall"
                | "tee"
                | "truncate"
        ) {
            return false;
        }
        let sub = rest.iter().copied().find(|w| !w.starts_with('-'));
        match prog {
            "git" => {
                if matches!(
                    sub,
                    Some(
                        "commit"
                            | "push"
                            | "pull"
                            | "fetch"
                            | "merge"
                            | "rebase"
                            | "reset"
                            | "checkout"
                            | "switch"
                            | "cherry-pick"
                            | "revert"
                            | "stash"
                            | "tag"
                            | "apply"
                            | "am"
                            | "clean"
                            | "add"
                            | "rm"
                            | "mv"
                            | "init"
                            | "clone"
                    )
                ) {
                    return false;
                }
            }
            "kubectl" | "oc" => {
                if matches!(
                    sub,
                    Some(
                        "apply"
                            | "create"
                            | "delete"
                            | "patch"
                            | "replace"
                            | "scale"
                            | "rollout"
                            | "edit"
                            | "drain"
                            | "cordon"
                            | "uncordon"
                            | "taint"
                            | "label"
                            | "annotate"
                            | "exec"
                            | "cp"
                    )
                ) {
                    return false;
                }
            }
            "terraform" | "tofu" => {
                if matches!(
                    sub,
                    Some("apply" | "destroy" | "import" | "taint" | "untaint" | "force-unlock")
                ) {
                    return false;
                }
                if sub == Some("state") {
                    let sub2 = rest.iter().copied().filter(|w| !w.starts_with('-')).nth(1);
                    if !matches!(sub2, Some("list" | "show" | "pull")) {
                        return false;
                    }
                }
            }
            "helm" => {
                if matches!(sub, Some("install" | "upgrade" | "uninstall" | "rollback")) {
                    return false;
                }
            }
            "docker" | "podman" => {
                if matches!(
                    sub,
                    Some(
                        "rm" | "rmi"
                            | "kill"
                            | "stop"
                            | "start"
                            | "restart"
                            | "push"
                            | "exec"
                            | "run"
                    )
                ) {
                    return false;
                }
            }
            "npm" | "pnpm" | "yarn" => {
                if matches!(sub, Some("publish" | "unpublish" | "version" | "init")) {
                    return false;
                }
            }
            "cargo" => {
                if matches!(sub, Some("publish" | "yank" | "owner" | "login")) {
                    return false;
                }
            }
            "gh" | "glab" => {
                let mut pos = rest.iter().copied().filter(|w| !w.starts_with('-'));
                let _noun = pos.next();
                let verb = pos.next();
                if matches!(
                    verb,
                    Some(
                        "create"
                            | "edit"
                            | "delete"
                            | "close"
                            | "reopen"
                            | "merge"
                            | "comment"
                            | "review"
                            | "approve"
                    )
                ) {
                    return false;
                }
            }
            "curl" | "wget" => {
                for (i, &arg) in rest.iter().enumerate() {
                    if matches!(
                        arg,
                        "-d" | "--data"
                            | "--data-raw"
                            | "--data-binary"
                            | "--data-urlencode"
                            | "-F"
                            | "--form"
                            | "-T"
                            | "--upload-file"
                            | "--json"
                    ) || arg.starts_with("--data=")
                        || arg.starts_with("--json=")
                    {
                        return false;
                    }
                    if matches!(arg, "-X" | "--request")
                        && let Some(&method) = rest.get(i + 1)
                        && !method.eq_ignore_ascii_case("GET")
                        && !method.eq_ignore_ascii_case("HEAD")
                    {
                        return false;
                    }
                    if let Some(method) = arg
                        .strip_prefix("-X")
                        .filter(|m| !m.is_empty())
                        .or_else(|| arg.strip_prefix("--request="))
                        && !method.eq_ignore_ascii_case("GET")
                        && !method.eq_ignore_ascii_case("HEAD")
                    {
                        return false;
                    }
                }
            }
            _ => {}
        }
    }
    true
}

fn parse_input_map(input: Option<&Value>) -> Option<Cow<'_, serde_json::Map<String, Value>>> {
    match input? {
        Value::Object(map) => Some(Cow::Borrowed(map)),
        Value::String(s) => match serde_json::from_str::<Value>(s).ok()? {
            Value::Object(map) => Some(Cow::Owned(map)),
            _ => None,
        },
        _ => None,
    }
}

fn first_str_field<'a>(map: &'a serde_json::Map<String, Value>, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|k| map.get(*k).and_then(Value::as_str))
}

fn has_non_null_field(map: &serde_json::Map<String, Value>, keys: &[&str]) -> bool {
    keys.iter()
        .any(|k| map.get(*k).is_some_and(|v| !v.is_null()))
}

fn opt_u64_field(
    map: &serde_json::Map<String, Value>,
    keys: &[&str],
) -> std::result::Result<Option<u64>, ()> {
    for key in keys {
        if let Some(val) = map.get(*key)
            && !val.is_null()
        {
            if let Some(n) = val.as_u64() {
                return Ok(Some(n));
            }
            if let Some(s) = val.as_str()
                && let Ok(n) = s.trim().parse::<u64>()
            {
                return Ok(Some(n));
            }
            return Err(());
        }
    }
    Ok(None)
}

fn scope_fingerprint(map: &serde_json::Map<String, Value>, keys: &[&str]) -> String {
    let mut out = String::new();
    for key in keys {
        if let Some(val) = map.get(*key)
            && !val.is_null()
        {
            if !out.is_empty() {
                out.push('\0');
            }
            out.push_str(key);
            out.push('=');
            if let Ok(encoded) = serde_json::to_string(val) {
                out.push_str(&encoded);
            }
        }
    }
    out
}

fn extract_target_key(tool: &str, input: Option<&Value>) -> Option<TargetKey> {
    let map = parse_input_map(input)?;
    let name = tool.trim().to_ascii_lowercase();
    match name.as_str() {
        "read" | "read_file" | "view_file" => {
            if has_non_null_field(&map, &["pages", "ByteOffset", "byte_offset"]) {
                return None;
            }
            let raw_path = first_str_field(
                &map,
                &[
                    "file_path",
                    "filePath",
                    "path",
                    "Path",
                    "AbsolutePath",
                    "absolute_path",
                    "file",
                ],
            )?;
            let path = normalize_target_path(raw_path)?;
            let range = if has_non_null_field(
                &map,
                &[
                    "StartLine",
                    "start_line",
                    "startLine",
                    "EndLine",
                    "end_line",
                    "endLine",
                ],
            ) {
                let start = opt_u64_field(&map, &["StartLine", "start_line", "startLine"]).ok()?;
                let end = opt_u64_field(&map, &["EndLine", "end_line", "endLine"]).ok()?;
                if start.is_none() && end.is_none() {
                    ReadRange::Whole
                } else {
                    ReadRange::LineSpan(start, end)
                }
            } else {
                let offset = opt_u64_field(&map, &["offset", "Offset"]).ok()?;
                let limit = opt_u64_field(&map, &["limit", "Limit"]).ok()?;
                if offset.is_none() && limit.is_none() {
                    ReadRange::Whole
                } else {
                    ReadRange::OffsetLimit(offset, limit)
                }
            };
            Some(TargetKey::Read { path, range })
        }
        "bash" | "run_command" | "exec_command" | "run_shell_command" | "run_shell" | "shell"
        | "sh" | "terminal" => {
            if map.get("is_background") == Some(&Value::Bool(true)) {
                return None;
            }
            let raw_cmd = first_str_field(&map, &["command", "CommandLine", "cmd", "script"])?;
            let command = normalize_command(raw_cmd)?;
            if !is_supersedable_bash_command(&command) {
                return None;
            }
            let cwd = first_str_field(
                &map,
                &[
                    "cwd",
                    "workdir",
                    "Cwd",
                    "working_directory",
                    "dir_path",
                    "directory",
                ],
            )
            .and_then(normalize_target_path)
            .unwrap_or_default();
            Some(TargetKey::Bash { command, cwd })
        }
        "grep" | "grep_search" | "search_file_content" | "ripgrep" | "rg" => {
            let pattern = first_str_field(&map, &["pattern", "Query", "query", "regex"])?
                .trim()
                .to_owned();
            if pattern.is_empty() {
                return None;
            }
            let path = first_str_field(
                &map,
                &[
                    "path",
                    "SearchPath",
                    "dir_path",
                    "directory",
                    "dir",
                    "cwd",
                    "file",
                ],
            )
            .and_then(normalize_target_path)
            .unwrap_or_default();
            let scope = scope_fingerprint(
                &map,
                &[
                    "-A",
                    "-B",
                    "-C",
                    "-i",
                    "-n",
                    "CaseInsensitive",
                    "FixedStrings",
                    "Includes",
                    "MatchPerLine",
                    "context",
                    "glob",
                    "head_limit",
                    "include",
                    "multiline",
                    "offset",
                    "output_mode",
                    "type",
                ],
            );
            Some(TargetKey::Grep {
                pattern,
                path,
                scope,
            })
        }
        "glob" | "find_by_name" | "list_files" => {
            let pattern = first_str_field(&map, &["pattern", "Pattern", "glob"])?
                .trim()
                .to_owned();
            if pattern.is_empty() {
                return None;
            }
            let path = first_str_field(
                &map,
                &[
                    "path",
                    "SearchDirectory",
                    "dir_path",
                    "directory",
                    "dir",
                    "cwd",
                ],
            )
            .and_then(normalize_target_path)
            .unwrap_or_default();
            let scope = scope_fingerprint(
                &map,
                &["Excludes", "Extensions", "MaxDepth", "Type", "type"],
            );
            Some(TargetKey::Glob {
                pattern,
                path,
                scope,
            })
        }
        _ => None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OutputShape {
    /// Standard string or text-block-array field at `path`.
    TextField,
    /// Gemini `functionResponse.response` object at `path`, archived verbatim and
    /// replaced with `{"output": "<stub>"}` to keep `response` a valid JSON object.
    GeminiObject,
    /// Gemini single-key `{"output": <text>}` at `path` (`.../response/output`):
    /// on `--restore`, replaces `.../response` if the archived value is an object,
    /// or `.../response/output` if it is text.
    GeminiOutputField,
}

struct Output {
    path: String,
    call: String,
    tool: String,
    protected: bool,
    /// Protected from retirement by a `cache_control` prefix boundary (kept
    /// separate from `protected` so `--restore` can still expand already-retired
    /// placeholders if a cache breakpoint later slid past them).
    cache_protected: bool,
    target: Option<TargetKey>,
    shape: OutputShape,
    failed_exit: bool,
}

fn direct_cache_control(value: &Value) -> bool {
    let non_null = |v: Option<&Value>| v.is_some_and(|v| !v.is_null());
    non_null(value.get("cache_control"))
        || non_null(value.get("cacheControl"))
        || ["providerOptions", "providerMetadata", "metadata"]
            .iter()
            .any(|container| {
                let Some(obj) = value.get(*container) else {
                    return false;
                };
                non_null(obj.get("cache_control"))
                    || non_null(obj.get("cacheControl"))
                    || obj.get("anthropic").is_some_and(|a| {
                        non_null(a.get("cacheControl")) || non_null(a.get("cache_control"))
                    })
                    || obj
                        .get("bedrock")
                        .is_some_and(|b| non_null(b.get("cachePoint")))
            })
}

fn value_has_cache_control(value: &Value) -> bool {
    match value {
        Value::Object(map) => {
            direct_cache_control(value) || map.values().any(value_has_cache_control)
        }
        Value::Array(items) => items.iter().any(value_has_cache_control),
        _ => false,
    }
}

fn value_has_media(value: &Value) -> bool {
    match value {
        Value::Object(map) => {
            if ["inlineData", "inline_data", "fileData", "file_data"]
                .iter()
                .any(|k| map.get(*k).is_some_and(|v| !v.is_null()))
            {
                return true;
            }
            if map.get("type").and_then(Value::as_str).is_some_and(|t| {
                matches!(
                    t,
                    "image"
                        | "image_url"
                        | "input_image"
                        | "input_file"
                        | "document"
                        | "audio"
                        | "video"
                )
            }) {
                return true;
            }
            let has_binary_mime = map
                .get("mimeType")
                .or_else(|| map.get("mime_type"))
                .and_then(Value::as_str)
                .is_some_and(|m| {
                    let lower = m.to_ascii_lowercase();
                    !lower.starts_with("text/") && lower != "application/json"
                });
            if has_binary_mime && map.get("data").is_some_and(|v| !v.is_null()) {
                return true;
            }
            map.values().any(value_has_media)
        }
        Value::Array(items) => items.iter().any(value_has_media),
        _ => false,
    }
}

fn escape_pointer_segment(segment: &str) -> Cow<'_, str> {
    if segment.contains('~') || segment.contains('/') {
        Cow::Owned(segment.replace('~', "~0").replace('/', "~1"))
    } else {
        Cow::Borrowed(segment)
    }
}

fn is_truthy_error_value(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
        Value::Number(n) => {
            n.as_i64() != Some(0) && n.as_u64() != Some(0) && n.as_f64() != Some(0.0)
        }
    }
}

fn has_nonzero_exit_code(map: &serde_json::Map<String, Value>) -> bool {
    map.get("exitCode")
        .or_else(|| map.get("exit_code"))
        .and_then(Value::as_i64)
        .is_some_and(|code| code != 0)
}

fn classify_gemini_response(response_path: &str, response: &Value) -> (String, OutputShape, bool) {
    let Some(map) = response.as_object() else {
        return (response_path.to_owned(), OutputShape::GeminiObject, true);
    };

    // 1. Existing recall marker always takes precedence so re-masking stays idempotent
    //    and `--restore` locates the stub even when sibling fields are longer.
    for (k, v) in map {
        if marker(v).is_some() {
            let seg = escape_pointer_segment(k);
            let field_path = format!("{response_path}/{seg}");
            let shape = if map.len() == 1 && k == "output" {
                OutputShape::GeminiOutputField
            } else {
                OutputShape::TextField
            };
            return (field_path, shape, false);
        }
    }

    // 2. Single-field text object -> retire the field in place so `response` stays an object.
    if map.len() == 1
        && let Some((k, v)) = map.iter().next()
        && text_kind(v).is_some()
    {
        let seg = escape_pointer_segment(k);
        let field_path = format!("{response_path}/{seg}");
        let shape = if k == "output" {
            OutputShape::GeminiOutputField
        } else {
            OutputShape::TextField
        };
        return (field_path, shape, false);
    }

    // 3. Multi-field object with one dominant text field (>= 80% of serialized object
    //    bytes, never targeting `error`) -> retire that field and keep metadata intact.
    if map.len() > 1 {
        let mut best: Option<(&str, usize)> = None;
        for (k, v) in map {
            if k == "error" || text_kind(v).is_none() {
                continue;
            }
            let Ok(len) = json_len(v) else {
                continue;
            };
            if best.is_none_or(|(_, best_len)| len > best_len) {
                best = Some((k.as_str(), len));
            }
        }
        if let Some((best_key, best_len)) = best
            && let Ok(total_len) = json_len(response)
            && best_len.saturating_mul(5) >= total_len.saturating_mul(4)
        {
            let seg = escape_pointer_segment(best_key);
            return (
                format!("{response_path}/{seg}"),
                OutputShape::TextField,
                false,
            );
        }
    }

    // 4. Structured / multi-field object -> archive entire `response` verbatim and wrap
    //    in `{"output": "[justless recall ...]"}` to satisfy Gemini's object schema.
    (response_path.to_owned(), OutputShape::GeminiObject, false)
}

fn gemini_outputs(contents: &[Value]) -> Vec<Output> {
    struct PendingCall<'a> {
        id: Option<&'a str>,
        args: Option<&'a Value>,
    }
    // Prompt-cache prefix boundary safety (matching `outputs()`): any tool
    // response at or before the last `cache_control` breakpoint in `contents`
    // stays unmutated so cached prompt prefixes are never invalidated.
    let last_cc_content = contents.iter().rposition(value_has_cache_control);
    let mut calls_by_id: HashMap<&str, (&str, Option<&Value>)> = HashMap::new();
    let mut calls_by_name: HashMap<&str, VecDeque<PendingCall<'_>>> = HashMap::new();
    let mut out = Vec::new();

    for (i, content) in contents.iter().enumerate() {
        let Some(parts) = content["parts"].as_array() else {
            continue;
        };
        let content_before_cc = last_cc_content.is_some_and(|cc_i| i < cc_i);
        let content_at_cc = last_cc_content == Some(i);
        let content_direct_cc = content_at_cc && direct_cache_control(content);
        let last_cc_part = if content_at_cc && !content_direct_cc {
            parts.iter().rposition(value_has_cache_control)
        } else {
            None
        };
        for (j, part) in parts.iter().enumerate() {
            if let Some(fc) = part
                .get("functionCall")
                .or_else(|| part.get("function_call"))
                .filter(|v| v.is_object())
            {
                let fc_name = fc["name"].as_str().unwrap_or("");
                let fc_id = fc["id"].as_str().filter(|id| !id.is_empty());
                let fc_args = fc.get("args");
                if let Some(id) = fc_id {
                    calls_by_id.insert(id, (fc_name, fc_args));
                }
                if !fc_name.is_empty() {
                    calls_by_name
                        .entry(fc_name)
                        .or_default()
                        .push_back(PendingCall {
                            id: fc_id,
                            args: fc_args,
                        });
                }
            }

            let Some((fr_key, fr)) = part
                .get("functionResponse")
                .map(|v| ("functionResponse", v))
                .or_else(|| {
                    part.get("function_response")
                        .map(|v| ("function_response", v))
                })
            else {
                continue;
            };
            if !fr.is_object() {
                continue;
            }

            let fr_id = fr["id"].as_str().filter(|id| !id.is_empty());
            let fr_name = fr["name"].as_str().unwrap_or("");

            // Pair by explicit `id` when both sides carry it; fall back to an unkeyed
            // FIFO match by `name` when `functionCall` omitted `id` (classic Gemini and
            // Gemini CLI) or when `functionResponse` omits `id`.
            let (matched_name, matched_id, matched_args) = if let Some(id) = fr_id {
                if let Some(&(fc_name, fc_args)) = calls_by_id.get(id) {
                    let lookup_name = if !fc_name.is_empty() {
                        fc_name
                    } else {
                        fr_name
                    };
                    if let Some(queue) = calls_by_name.get_mut(lookup_name)
                        && let Some(pos) = queue.iter().position(|call| call.id == Some(id))
                    {
                        queue.remove(pos);
                    }
                    (lookup_name, Some(id), fc_args)
                } else if let Some(queue) = calls_by_name.get_mut(fr_name)
                    && let Some(pos) = queue.iter().position(|call| call.id.is_none())
                {
                    let call = queue.remove(pos).unwrap();
                    (fr_name, Some(id), call.args)
                } else {
                    (fr_name, Some(id), None)
                }
            } else if let Some(queue) = calls_by_name.get_mut(fr_name) {
                let pos = queue
                    .iter()
                    .position(|call| call.id.is_none())
                    .or_else(|| (!queue.is_empty()).then_some(0));
                if let Some(pos) = pos {
                    let call = queue.remove(pos).unwrap();
                    (fr_name, call.id, call.args)
                } else {
                    (fr_name, None, None)
                }
            } else {
                (fr_name, None, None)
            };

            let tool_name = if !fr_name.is_empty() {
                fr_name.to_owned()
            } else {
                matched_name.to_owned()
            };
            let call_id = matched_id
                .map(str::to_owned)
                .unwrap_or_else(|| format!("gemini:{i}:{j}"));
            let target = if !tool_name.is_empty() {
                extract_target_key(&tool_name, matched_args)
            } else {
                None
            };

            let response = &fr["response"];
            let response_path = format!("/contents/{i}/parts/{j}/{fr_key}/response");
            let (path, shape, non_object) = classify_gemini_response(&response_path, response);

            let response_map = response.as_object();
            let fr_is_error = fr["isError"] == true
                || fr["is_error"] == true
                || fr.get("error").is_some_and(is_truthy_error_value);
            let resp_is_error = response_map.is_some_and(|map| {
                map.get("isError").is_some_and(|v| v == true)
                    || map.get("is_error").is_some_and(|v| v == true)
                    || map.get("error").is_some_and(is_truthy_error_value)
            });
            let media = value_has_media(fr);
            let reasoning = has_protected_reasoning_envelope(part, 0)
                || has_protected_reasoning_envelope(fr, 0);
            let cache_protected = content_before_cc
                || content_direct_cc
                || (content_at_cc && last_cc_part.is_none_or(|cc_j| j <= cc_j));
            let failed_exit = response_map.is_some_and(has_nonzero_exit_code);

            out.push(Output {
                path,
                call: call_id,
                tool: tool_name,
                protected: non_object || fr_is_error || resp_is_error || media || reasoning,
                cache_protected,
                target,
                shape,
                failed_exit,
            });
        }
    }

    out
}

fn outputs(request: &Value) -> Result<Vec<Output>> {
    let (key, messages) = if let Some(messages) = request["messages"].as_array() {
        ("messages", messages)
    } else if let Some(items) = request["input"].as_array() {
        ("input", items)
    } else if request["input"].is_string() {
        return Ok(Vec::new());
    } else if let Some(contents) = request["contents"].as_array() {
        return Ok(gemini_outputs(contents));
    } else {
        anyhow::bail!("expected a request with messages, input, or contents");
    };
    // Prompt-cache prefix boundary safety: any tool output at or before the last
    // `cache_control` breakpoint in `messages`/`input` stays unmutated so cached
    // prompt prefixes are never invalidated.
    let last_cc_msg = messages.iter().rposition(value_has_cache_control);
    let mut calls: HashMap<Option<&str>, (&Value, Option<&Value>)> = HashMap::new();
    let mut out = vec![];
    for (i, m) in messages.iter().enumerate() {
        let base = format!("/{key}/{i}");
        let msg_before_cc = last_cc_msg.is_some_and(|cc_i| i < cc_i);
        let msg_at_cc = last_cc_msg == Some(i);
        let msg_direct_cc = msg_at_cc && direct_cache_control(m);
        let mut add = |path: String,
                       call: &Value,
                       tool: &Value,
                       protected: bool,
                       cache_protected: bool,
                       input: Option<&Value>| {
            if let Some(id) = call.as_str() {
                let tool_name = tool.as_str().unwrap_or("").to_owned();
                let target = if !tool_name.is_empty() {
                    extract_target_key(&tool_name, input)
                } else {
                    None
                };
                out.push(Output {
                    path,
                    call: id.to_owned(),
                    tool: tool_name,
                    protected,
                    cache_protected,
                    target,
                    shape: OutputShape::TextField,
                    failed_exit: false,
                });
            }
        };
        if key == "input" {
            match m["type"].as_str() {
                Some("function_call") => {
                    calls.insert(m["call_id"].as_str(), (&m["name"], m.get("arguments")));
                }
                Some("function_call_output") => add(
                    format!("{base}/output"),
                    &m["call_id"],
                    &Value::Null,
                    m["status"] == "incomplete" || has_protected_reasoning_envelope(m, 0),
                    msg_before_cc || msg_at_cc,
                    None,
                ),
                _ => {}
            }
            continue;
        }
        if m["info"]["role"] == "assistant"
            && let Some(parts) = m["parts"].as_array()
        {
            let last_cc_part = if msg_at_cc && !msg_direct_cc {
                parts.iter().rposition(value_has_cache_control)
            } else {
                None
            };
            for (j, p) in parts
                .iter()
                .enumerate()
                .filter(|(_, p)| p["type"] == "tool")
            {
                let state = &p["state"];
                if matches!(state["status"].as_str(), Some("completed" | "error")) {
                    let attached = !matches!(state.get("attachments"), None | Some(Value::Null))
                        && !state["attachments"].as_array().is_some_and(Vec::is_empty);
                    let reasoning = has_protected_reasoning_envelope(p, 0)
                        || has_protected_reasoning_envelope(state, 0);
                    let cache_protected = msg_before_cc
                        || msg_direct_cc
                        || last_cc_part.is_some_and(|cc_j| j <= cc_j);
                    add(
                        format!("{base}/parts/{j}/state/output"),
                        &p["callID"],
                        &p["tool"],
                        attached || state["status"] == "error" || reasoning,
                        cache_protected,
                        state.get("input").or_else(|| p.get("input")),
                    );
                }
            }
        }
        if m["role"] == "assistant" {
            for call in m["tool_calls"].as_array().into_iter().flatten() {
                calls.insert(
                    call["id"].as_str(),
                    (&call["function"]["name"], call["function"].get("arguments")),
                );
            }
            for block in m["content"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|b| matches!(b["type"].as_str(), Some("tool_use" | "tool-call")))
            {
                calls.insert(block["id"].as_str(), (&block["name"], block.get("input")));
            }
        } else if m["role"] == "tool" {
            if m["tool_call_id"].is_null()
                && let Some(blocks) = m["content"].as_array()
                && blocks.iter().any(|b| b["type"] == "tool-result")
            {
                let last_cc_block = if msg_at_cc && !msg_direct_cc {
                    blocks.iter().rposition(value_has_cache_control)
                } else {
                    None
                };
                for (j, b) in blocks
                    .iter()
                    .enumerate()
                    .filter(|(_, b)| b["type"] == "tool-result")
                {
                    let result = &b["result"];
                    let (path, protected) = match result["type"].as_str() {
                        Some("text" | "json") if result["value"].is_string() => {
                            (Some(format!("{base}/content/{j}/result/value")), false)
                        }
                        Some("content") => match result["value"].as_array() {
                            Some(items)
                                if items.len() == 1
                                    && items[0]["type"] == "text"
                                    && items[0]["text"].is_string()
                                    && items[0].as_object().is_some_and(|o| o.len() == 2) =>
                            {
                                (
                                    Some(format!("{base}/content/{j}/result/value/0/text")),
                                    false,
                                )
                            }
                            _ => (Some(format!("{base}/content/{j}/result/value")), true),
                        },
                        Some("error") => (Some(format!("{base}/content/{j}/result/value")), true),
                        _ => (Some(format!("{base}/content/{j}/result")), true),
                    };
                    let reasoning = has_protected_reasoning_envelope(b, 0);
                    let cache_protected = msg_before_cc
                        || msg_direct_cc
                        || last_cc_block.is_some_and(|cc_j| j <= cc_j);
                    if let Some(path) = path {
                        add(
                            path,
                            &b["id"],
                            &b["name"],
                            protected || reasoning,
                            cache_protected,
                            None,
                        );
                    }
                }
            } else {
                add(
                    format!("{base}/content"),
                    &m["tool_call_id"],
                    &m["name"],
                    has_protected_reasoning_envelope(m, 0),
                    msg_before_cc || msg_at_cc,
                    None,
                );
            }
        } else if m["role"] == "user"
            && let Some(blocks) = m["content"].as_array()
        {
            let last_cc_block = if msg_at_cc && !msg_direct_cc {
                blocks.iter().rposition(value_has_cache_control)
            } else {
                None
            };
            for (j, b) in blocks
                .iter()
                .enumerate()
                .filter(|(_, b)| b["type"] == "tool_result")
            {
                let cache_protected =
                    msg_before_cc || msg_direct_cc || last_cc_block.is_some_and(|cc_j| j <= cc_j);
                add(
                    format!("{base}/content/{j}/content"),
                    &b["tool_use_id"],
                    &Value::Null,
                    b["is_error"] == true || has_protected_reasoning_envelope(b, 0),
                    cache_protected,
                    None,
                );
            }
        }
    }
    for o in &mut out {
        if let Some(&(name, input)) = calls.get(&Some(o.call.as_str())) {
            if o.tool.is_empty()
                && let Some(name) = name.as_str()
            {
                o.tool = name.to_owned();
            }
            if o.target.is_none() && !o.tool.is_empty() {
                o.target = extract_target_key(&o.tool, input);
            }
        }
    }
    Ok(out)
}

fn text_kind(value: &Value) -> Option<&'static str> {
    if value.is_string() {
        return Some("");
    }
    let parts = value.as_array()?;
    let kind = match parts.first()?["type"].as_str()? {
        "text" => "text",
        "input_text" => "input_text",
        "output_text" => "output_text",
        _ => return None,
    };
    parts
        .iter()
        .all(|p| {
            p["type"] == kind
                && p["text"].is_string()
                && p.as_object().is_some_and(|o| o.len() == 2)
        })
        .then_some(kind)
}

/// Maximum characters for a standalone diagnostic cue in a retired stub.
const MAX_CUE_CHARS: usize = 80;
/// Maximum characters when combining a run/file prefix with a diagnostic cue.
const MAX_COMBINED_CUE_CHARS: usize = 100;
/// Bound line scanning so huge outputs stay fast while still catching tail summaries.
const MAX_HEAD_SCAN_LINES: usize = 1000;
const MAX_TAIL_SCAN_LINES: usize = 200;
/// Maximum bytes examined from a single line before redacting (matches redact's HOLD).
const MAX_CUE_LINE_BYTES: usize = 8 * 1024;
/// Enriched stubs are emitted only when strictly smaller than this share of the
/// original serialized JSON value.
const MAX_ENRICHED_PERCENT: usize = 35;

static RUN_FOOTER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\[justless (run-[A-Za-z0-9]+)(?:\](.*)| · ([^\]]+)\])")
        .expect("valid run footer pattern")
});
static EXIT_CODE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bexit -?[0-9]+\b").expect("valid exit pattern"));
static REVISION_HEADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^revision [0-9a-f]{12,64} · [0-9]+ lines(?: · window L[0-9]+-[0-9]+)?$")
        .expect("valid revision header pattern")
});
static FILE_REVISION_HEADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[^\s]+ \(revision [0-9a-f]{8,64}[^)]*\)$")
        .expect("valid file revision header pattern")
});
static ARCHIVED_READ_HEADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\[justless recall [0-9a-f]{64}\] exact original Read result · ([0-9]+ lines)$")
        .expect("valid archived read header pattern")
});
static ARCHIVED_SEARCH_HEADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\[justless recall [0-9a-f]{64}\] exact original result$")
        .expect("valid archived search header pattern")
});

fn text_content(value: &Value) -> Option<Cow<'_, str>> {
    text_kind(value)?;
    if let Some(s) = value.as_str() {
        return Some(Cow::Borrowed(s));
    }
    let parts = value.as_array()?;
    if parts.len() == 1 {
        return parts[0]["text"].as_str().map(Cow::Borrowed);
    }
    let joined: String = parts.iter().filter_map(|p| p["text"].as_str()).collect();
    Some(Cow::Owned(joined))
}

/// Streams a text result's UTF-8 content directly into SHA-256 without joining
/// multi-part arrays or hex-encoding a temporary string.
fn content_hash(value: &Value) -> Option<[u8; 32]> {
    text_kind(value)?;
    let mut hasher = Sha256::new();
    if let Some(s) = value.as_str() {
        hasher.update(s.as_bytes());
    } else {
        let parts = value.as_array()?;
        for part in parts {
            hasher.update(part["text"].as_str()?.as_bytes());
        }
    }
    Some(hasher.finalize().into())
}

/// Streams a JSON object's serialized bytes directly into SHA-256 without allocating.
fn object_content_hash(value: &Value) -> Option<[u8; 32]> {
    if !value.is_object() {
        return None;
    }
    struct HashWriter(Sha256);
    impl Write for HashWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.update(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut writer = HashWriter(Sha256::new());
    serde_json::to_writer(&mut writer, value).ok()?;
    Some(writer.0.finalize().into())
}

/// Checks whether a `text_kind`-validated value contains `needle` without
/// serializing the JSON value.
fn text_contains_char(value: &Value, needle: char) -> bool {
    if let Some(s) = value.as_str() {
        return s.contains(needle);
    }
    value.as_array().is_some_and(|parts| {
        parts
            .iter()
            .any(|p| p["text"].as_str().is_some_and(|s| s.contains(needle)))
    })
}

/// Recursively checks whether any string or object key in `value` contains `needle`.
fn value_contains_char(value: &Value, needle: char) -> bool {
    match value {
        Value::String(s) => s.contains(needle),
        Value::Array(items) => items.iter().any(|item| value_contains_char(item, needle)),
        Value::Object(map) => map
            .iter()
            .any(|(k, v)| k.contains(needle) || value_contains_char(v, needle)),
        _ => false,
    }
}

/// Counts serialized JSON bytes of `value` without allocating an intermediate buffer.
fn json_len(value: &Value) -> Result<usize> {
    struct Counter(usize);
    impl Write for Counter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0 += buf.len();
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter(0);
    serde_json::to_writer(&mut counter, value)?;
    Ok(counter.0)
}

/// Exact serialized JSON length of a bare `[justless recall <64-hex>]` stub for `kind`.
fn bare_stub_cost(kind: &str) -> usize {
    let stub_text_len = PREFIX.len() + 64 + 1;
    let cost = if kind.is_empty() {
        2 + stub_text_len
    } else {
        // `[{"type":"<kind>","text":"<stub>"}]`
        23 + kind.len() + stub_text_len
    };
    debug_assert_eq!(
        cost,
        json_len(&wrap_stub(kind, format!("{PREFIX}{}]", "0".repeat(64)))).unwrap()
    );
    cost
}

/// Exact serialized JSON length of a bare Gemini object wrapper
/// `{"output":"[justless recall <64-hex>]"}`.
fn gemini_object_bare_stub_cost() -> usize {
    let stub_text_len = PREFIX.len() + 64 + 1;
    // `{"output":"<stub>"}`
    let cost = 13 + stub_text_len;
    debug_assert_eq!(
        cost,
        json_len(&json!({"output": format!("{PREFIX}{}]", "0".repeat(64))})).unwrap()
    );
    cost
}

fn clean_single_line(line: &str) -> String {
    let bounded = &line[..line.floor_char_boundary(MAX_CUE_LINE_BYTES.min(line.len()))];
    let plain = justless_core::view_util::strip_ansi_cow(bounded);
    let sanitized: String = plain
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    sanitized.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn redact_line(redactor: Option<&justless_core::redact::Redactor>, line: &str) -> String {
    let clean = clean_single_line(line);
    if clean.is_empty() || (clean.contains("-----BEGIN") && clean.contains("PRIVATE KEY")) {
        return String::new();
    }
    match redactor {
        Some(redactor) => redactor.text(&clean).into_owned(),
        None => clean,
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    match text.char_indices().nth(max_chars) {
        Some((cut, _)) => {
            let mut out = text[..cut].trim_end().to_owned();
            // Never emit a half-truncated `[redacted:...` marker.
            if let Some(pos) = out.rfind("[redacted:")
                && !out[pos..].contains(']')
            {
                out.truncate(pos);
                out = out.trim_end().to_owned();
            }
            if out.is_empty() {
                String::new()
            } else {
                out.push('…');
                out
            }
        }
        None => text.to_owned(),
    }
}

fn is_error_line(trimmed: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "error:",
        "error[",
        "error TS",
        "Error:",
        "ERROR:",
        "ERROR ",
        "fatal:",
        "Fatal:",
        "FATAL:",
        "FAIL:",
        "FAIL ",
        "FAILED:",
        "FAILED ",
        "--- FAIL:",
        "test result: FAILED",
        "panic:",
        "AssertionError:",
        "TypeError:",
        "ValueError:",
        "KeyError:",
        "RuntimeError:",
        "ReferenceError:",
        "SyntaxError:",
        "RangeError:",
        "AttributeError:",
        "ImportError:",
        "ModuleNotFoundError:",
        "ZeroDivisionError:",
        "IndexError:",
        "FileNotFoundError:",
        "PermissionError:",
        "OSError:",
        "NameError:",
        "TimeoutError:",
        "ConnectionError:",
        "Exception:",
    ];
    if PREFIXES.iter().any(|prefix| trimmed.starts_with(prefix)) {
        return true;
    }
    if trimmed.starts_with("thread '") && trimmed.contains("panicked at") {
        return true;
    }
    if trimmed.starts_with("test ") && trimmed.ends_with(" ... FAILED") {
        return true;
    }
    if trimmed.starts_with("Summary ") && trimmed.contains(" failed") {
        return true;
    }
    if trimmed.starts_with("===") && trimmed.contains(" failed") && trimmed.ends_with("===") {
        return true;
    }
    if (trimmed.starts_with("Tests:") || trimmed.starts_with("Test Files"))
        && trimmed.contains("failed")
    {
        return true;
    }
    if let Some((before, _)) = trimmed.split_once(": error")
        && !before.is_empty()
        && !before.contains(' ')
        && (trimmed.contains(": error:")
            || trimmed.contains(": error[")
            || trimmed.contains(": error TS"))
    {
        return true;
    }
    false
}

fn is_pass_summary(trimmed: &str) -> bool {
    trimmed.starts_with("test result: ok.")
        || (trimmed.starts_with("Summary ") && trimmed.contains(" passed"))
        || (trimmed.starts_with("===") && trimmed.contains(" passed") && trimmed.ends_with("==="))
        || ((trimmed.starts_with("Tests:") || trimmed.starts_with("Test Files"))
            && trimmed.contains("passed"))
}

/// Finds the highest-signal diagnostic or test-summary line in `text`, bounded
/// to head + tail windows so multi-megabyte logs stay fast.
fn extract_diagnostic<'a>(
    text: &'a str,
    redactor: Option<&justless_core::redact::Redactor>,
) -> Option<String> {
    let mut pass_candidate: Option<&str> = None;
    let mut check_line = |line: &'a str| -> Option<String> {
        let trimmed = strip_ansi(line);
        let trimmed = trimmed.trim();
        if trimmed.is_empty() {
            return None;
        }
        if is_error_line(trimmed) {
            let redacted = redact_line(redactor, line);
            if !redacted.is_empty() {
                return Some(redacted);
            }
        } else if pass_candidate.is_none() && is_pass_summary(trimmed) {
            pass_candidate = Some(line);
        }
        None
    };
    let mut total_lines = 0usize;
    for line in text.lines() {
        total_lines += 1;
        if total_lines <= MAX_HEAD_SCAN_LINES
            && let Some(hit) = check_line(line)
        {
            return Some(hit);
        }
    }
    if total_lines > MAX_HEAD_SCAN_LINES {
        let tail_start = total_lines
            .saturating_sub(MAX_TAIL_SCAN_LINES)
            .max(MAX_HEAD_SCAN_LINES);
        for line in text.lines().skip(tail_start) {
            if let Some(hit) = check_line(line) {
                return Some(hit);
            }
        }
    }
    pass_candidate
        .map(|line| redact_line(redactor, line))
        .filter(|s| !s.is_empty())
}

fn extract_run_footer(
    text: &str,
    redactor: Option<&justless_core::redact::Redactor>,
) -> Option<String> {
    let mut non_empty_seen = 0usize;
    let mut matched: Option<(String, Option<String>)> = None;
    for line in text.lines().rev() {
        let plain = strip_ansi(line);
        let trimmed = plain.trim();
        if trimmed.is_empty() {
            continue;
        }
        non_empty_seen += 1;
        if let Some(caps) = RUN_FOOTER.captures(trimmed) {
            let run_id = caps[1].to_owned();
            let detail = caps
                .get(2)
                .or_else(|| caps.get(3))
                .map(|m| m.as_str())
                .unwrap_or("");
            let exit = EXIT_CODE.find(detail).map(|m| m.as_str().to_owned());
            matched = Some((run_id, exit));
            break;
        }
        if non_empty_seen >= 10 {
            break;
        }
    }
    let (run_id, exit) = matched?;
    let prefix = match exit {
        Some(exit) => format!("{run_id} · {exit}"),
        None => run_id,
    };
    if let Some(diag) = extract_diagnostic(text, redactor) {
        let budget = MAX_COMBINED_CUE_CHARS.saturating_sub(prefix.chars().count() + 3);
        if budget >= 20 {
            let short = truncate_chars(&diag, budget);
            if !short.is_empty() {
                return Some(format!("{prefix} · {short}"));
            }
        }
    }
    Some(prefix)
}

fn extract_outline_header(
    text: &str,
    redactor: Option<&justless_core::redact::Redactor>,
) -> Option<String> {
    let mut lines = text.lines().filter(|l| !l.trim().is_empty());
    let first_raw = lines.next()?;
    let second_raw = lines.next();
    let first_plain = strip_ansi(first_raw);
    let first = first_plain.trim();
    if REVISION_HEADER.is_match(first) || FILE_REVISION_HEADER.is_match(first) {
        let clean = redact_line(redactor, first);
        let bounded = truncate_chars(&clean, MAX_CUE_CHARS);
        return (!bounded.is_empty()).then_some(bounded);
    }
    if let Some(file) = first
        .strip_prefix("=== ")
        .and_then(|s| s.strip_suffix(" ==="))
        .filter(|s| !s.is_empty())
        && let Some(second_raw) = second_raw
    {
        let second_plain = strip_ansi(second_raw);
        let second = second_plain.trim();
        if REVISION_HEADER.is_match(second) {
            let combined = format!("{file} ({second})");
            let clean = redact_line(redactor, &combined);
            let bounded = truncate_chars(&clean, MAX_COMBINED_CUE_CHARS);
            return (!bounded.is_empty()).then_some(bounded);
        }
    }
    if let Some(caps) = ARCHIVED_READ_HEADER.captures(first) {
        return Some(format!("Read outline · {}", &caps[1]));
    }
    if ARCHIVED_SEARCH_HEADER.is_match(first)
        && let Some(second_raw) = second_raw
    {
        let second_plain = strip_ansi(second_raw);
        let second = second_plain.trim();
        if second.starts_with("Grep: ") || second.starts_with("Glob in ") {
            let clean = redact_line(redactor, second);
            let bounded = truncate_chars(&clean, MAX_CUE_CHARS);
            return (!bounded.is_empty()).then_some(bounded);
        }
    }
    if first.starts_with("Justless outline of ") {
        let clean = redact_line(redactor, first);
        let bounded = truncate_chars(&clean, MAX_CUE_CHARS);
        return (!bounded.is_empty()).then_some(bounded);
    }
    None
}

/// Extracts a deterministic, redacted, single-line semantic cue purely from a
/// retired result's text, or `None` for generic plain text.
fn semantic_cue(text: &str, redactor: Option<&justless_core::redact::Redactor>) -> Option<String> {
    if let Some(cue) = extract_run_footer(text, redactor) {
        return Some(cue);
    }
    if let Some(cue) = extract_outline_header(text, redactor) {
        return Some(cue);
    }
    let diag = extract_diagnostic(text, redactor)?;
    let bounded = truncate_chars(&diag, MAX_CUE_CHARS);
    (!bounded.is_empty()).then_some(bounded)
}

fn wrap_stub(kind: &str, text: String) -> Value {
    if kind.is_empty() {
        Value::String(text)
    } else {
        json!([{"type": kind, "text": text}])
    }
}

static NONZERO_EXIT_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:command exited with (?:code|status)|exit (?:code|status):?)\s+(-?[1-9][0-9]*)\b",
    )
    .expect("valid nonzero exit pattern")
});

fn looks_like_error_result(text: &str, target: Option<&TargetKey>) -> bool {
    if let Some(first) = text.lines().find_map(|line| match strip_ansi(line) {
        Cow::Borrowed(s) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then_some(Cow::Borrowed(trimmed))
        }
        Cow::Owned(s) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| Cow::Owned(trimmed.to_owned()))
        }
    }) && (first.starts_with("<tool_use_error>")
        || first.starts_with("Encountered error in tool execution:")
        || first.starts_with("Error: ENOENT")
        || first.starts_with("Error: EACCES")
        || first.starts_with("Error: EISDIR")
        || first.starts_with("File does not exist")
        || first.starts_with("No such file or directory")
        || (text.len() < 512 && (first.starts_with("Error:") || first.starts_with("error:"))))
    {
        return true;
    }
    if !matches!(target, Some(TargetKey::Bash { .. })) {
        return false;
    }
    let mut seen = 0usize;
    for line in text.lines().rev() {
        let plain = strip_ansi(line);
        let trimmed = plain.trim();
        if trimmed.is_empty() {
            continue;
        }
        seen += 1;
        if let Some(caps) = RUN_FOOTER.captures(trimmed) {
            let detail = caps
                .get(2)
                .or_else(|| caps.get(3))
                .map(|m| m.as_str())
                .unwrap_or("");
            if let Some(m) = EXIT_CODE.find(detail)
                && m.as_str() != "exit 0"
            {
                return true;
            }
            if seen <= 10 {
                return false;
            }
        }
        if NONZERO_EXIT_LINE.is_match(trimmed) {
            return true;
        }
        if trimmed.starts_with("test result: FAILED")
            || trimmed.starts_with("error: could not compile")
            || trimmed.starts_with("error: test failed")
            || trimmed.starts_with("FAIL\t")
            || (trimmed.starts_with("===")
                && trimmed.contains(" failed")
                && trimmed.ends_with("==="))
            || ((trimmed.starts_with("Tests:") || trimmed.starts_with("Test Files"))
                && trimmed.contains("failed"))
        {
            return true;
        }
        if seen >= 20 {
            break;
        }
    }
    false
}

fn build_stub(
    original: &Value,
    kind: &str,
    id: &str,
    original_bytes: usize,
    redactor: Option<&justless_core::redact::Redactor>,
    superseded_target: Option<&TargetKey>,
) -> Result<Value> {
    let bare = wrap_stub(kind, format!("{PREFIX}{id}]"));
    let Some(text) = text_content(original) else {
        return Ok(bare);
    };
    let cue = if let Some(target) = superseded_target {
        let detail = match target {
            TargetKey::Read { .. } | TargetKey::Grep { .. } | TargetKey::Glob { .. } => {
                extract_outline_header(&text, redactor)
            }
            TargetKey::Bash { .. } => semantic_cue(&text, redactor),
        }
        .or_else(|| {
            let raw = target.cue_label();
            let clean = redact_line(redactor, &raw);
            let bounded = truncate_chars(&clean, MAX_CUE_CHARS);
            (!bounded.is_empty()).then_some(bounded)
        });
        let combined = match detail {
            Some(detail) => {
                let budget = MAX_COMBINED_CUE_CHARS.saturating_sub("superseded ".len());
                let short = truncate_chars(&detail, budget);
                if short.is_empty() {
                    "superseded".to_owned()
                } else {
                    format!("superseded {short}")
                }
            }
            None => "superseded".to_owned(),
        };
        Some(combined)
    } else {
        semantic_cue(&text, redactor)
    };
    let Some(cue) = cue else {
        return Ok(bare);
    };
    let enriched = wrap_stub(kind, format!("{PREFIX}{id} · {cue}]"));
    let enriched_bytes = json_len(&enriched)?;
    if enriched_bytes < original_bytes
        && enriched_bytes.saturating_mul(100) < original_bytes.saturating_mul(MAX_ENRICHED_PERCENT)
    {
        debug_assert_eq!(marker(&enriched), Some(id));
        return Ok(enriched);
    }
    if superseded_target.is_some() && cue != "superseded" {
        let compact = wrap_stub(kind, format!("{PREFIX}{id} · superseded]"));
        let compact_bytes = json_len(&compact)?;
        if compact_bytes < original_bytes
            && compact_bytes.saturating_mul(100)
                < original_bytes.saturating_mul(MAX_ENRICHED_PERCENT)
        {
            debug_assert_eq!(marker(&compact), Some(id));
            return Ok(compact);
        }
    }
    Ok(bare)
}

fn build_gemini_object_stub(
    id: &str,
    original_bytes: usize,
    redactor: Option<&justless_core::redact::Redactor>,
    superseded_target: Option<&TargetKey>,
) -> Result<Value> {
    let bare = json!({"output": format!("{PREFIX}{id}]")});
    let Some(target) = superseded_target else {
        return Ok(bare);
    };
    let raw = target.cue_label();
    let clean = redact_line(redactor, &raw);
    let detail = truncate_chars(&clean, MAX_CUE_CHARS);
    let cue = if detail.is_empty() {
        "superseded".to_owned()
    } else {
        let budget = MAX_COMBINED_CUE_CHARS.saturating_sub("superseded ".len());
        let short = truncate_chars(&detail, budget);
        if short.is_empty() {
            "superseded".to_owned()
        } else {
            format!("superseded {short}")
        }
    };
    let enriched = json!({"output": format!("{PREFIX}{id} · {cue}]")});
    let enriched_bytes = json_len(&enriched)?;
    if enriched_bytes < original_bytes
        && enriched_bytes.saturating_mul(100) < original_bytes.saturating_mul(MAX_ENRICHED_PERCENT)
    {
        debug_assert_eq!(marker(&enriched["output"]), Some(id));
        return Ok(enriched);
    }
    if cue != "superseded" {
        let compact = json!({"output": format!("{PREFIX}{id} · superseded]")});
        let compact_bytes = json_len(&compact)?;
        if compact_bytes < original_bytes
            && compact_bytes.saturating_mul(100)
                < original_bytes.saturating_mul(MAX_ENRICHED_PERCENT)
        {
            debug_assert_eq!(marker(&compact["output"]), Some(id));
            return Ok(compact);
        }
    }
    Ok(bare)
}

fn marker(value: &Value) -> Option<&str> {
    let text = if let Some(s) = value.as_str() {
        s
    } else {
        let parts = value.as_array()?;
        if parts.len() != 1 || text_kind(value).is_none() {
            return None;
        }
        parts[0]["text"].as_str()?
    };
    if text.contains('\n') || text.contains('\r') {
        return None;
    }
    let inner = text.strip_prefix(PREFIX)?.strip_suffix(']')?;
    if valid_id(inner) {
        return Some(inner);
    }
    let (id, cue) = inner.split_once(" · ")?;
    (!cue.is_empty() && valid_id(id)).then_some(id)
}

fn write_recalled_value(
    value: &Value,
    as_json: bool,
    selection: &Selection,
    out: &mut impl Write,
) -> Result<()> {
    // Plain recall prints text: a string, or the parts of an all-text array
    // joined without a separator. `--json` prints the typed value.
    if !as_json && text_kind(value).is_some() {
        if let Some(text) = value.as_str() {
            return selection.write(out, text.as_bytes());
        }
        if let Some(parts) = value.as_array() {
            if parts.len() == 1
                && let Some(text) = parts[0]["text"].as_str()
            {
                return selection.write(out, text.as_bytes());
            }
            let text: String = parts
                .iter()
                .map(|part| part["text"].as_str().unwrap_or_default())
                .collect();
            return selection.write(out, text.as_bytes());
        }
    }
    ensure!(
        selection.whole(),
        "--from, --to and --grep need a text result; use --json for this one"
    );
    serde_json::to_writer(out, value)?;
    Ok(())
}

/// Prints one archived result, by recall ID or tool_use ID. Returns the bytes
/// printed.
fn recall(ws: &Workspace, args: &ArgMatches, selection: &Selection) -> Result<(u64, bool)> {
    let as_json = args.is_present("json");
    if let Some(id) = args.value_of("tool-use") {
        return Ok((recall_tool_use(ws, id, as_json, selection)?, true));
    }
    let id = args.value_of("id").unwrap();
    // A tool_use ID reaches the proxy's archive, so `justless recall ID`
    // works for a recall placeholder and for a cleared tool result alike.
    if !valid_id(id) {
        ensure!(
            valid_tool_use_id(id),
            "invalid ID {id:?}: expected a 64-character recall ID or a tool_use ID; try `{} recall --list`",
            ws.justless()
        );
        return Ok((recall_tool_use(ws, id, as_json, selection)?, true));
    }
    let value = recover(ws, id)?;
    let mut out = Counted::new(io::stdout().lock());
    write_recalled_value(&value, as_json, selection, &mut out)?;
    Ok((out.written, false))
}

struct MaskOptions<'a> {
    keep: usize,
    minimum: usize,
    trigger: usize,
    restore: bool,
    pins: Vec<&'a str>,
    keep_tools: Vec<&'a str>,
}

enum Change<'a> {
    Restore {
        target_path: &'a str,
        value: Value,
    },
    Retire {
        path: &'a str,
        kind: &'static str,
        bytes: usize,
        superseded: Option<&'a TargetKey>,
        gemini_object: bool,
    },
}

fn mask_request(
    ws: &Workspace,
    request: &mut Value,
    surrogates: Option<&Surrogates>,
    opts: &MaskOptions<'_>,
) -> Result<(usize, i128)> {
    let candidates = outputs(request)?;
    let cutoff = candidates.len().saturating_sub(opts.keep);
    let allowed = |c: &Output| {
        !c.protected
            && !c.cache_protected
            && !opts.pins.iter().any(|&s| s == c.call)
            && !opts.keep_tools.iter().any(|&s| s == c.tool)
    };
    let mut digests: Vec<Option<(bool, [u8; 32])>> = Vec::new();
    let mut last_occurrence: HashMap<(bool, [u8; 32]), usize> = HashMap::new();
    let mut superseded: Vec<bool> = Vec::new();
    if !opts.restore {
        digests.reserve(candidates.len());
        let mut valid_superseder = vec![false; candidates.len()];
        let mut seen_targets: HashSet<&TargetKey> = HashSet::new();
        let mut seen_read_paths: HashSet<&str> = HashSet::new();
        for (index, c) in candidates.iter().enumerate() {
            let value = request
                .pointer(&c.path)
                .filter(|value| marker(value).is_none());
            let digest = match c.shape {
                OutputShape::GeminiObject => value.and_then(object_content_hash).map(|d| (true, d)),
                OutputShape::TextField | OutputShape::GeminiOutputField => {
                    value.and_then(content_hash).map(|d| (false, d))
                }
            };
            if let Some(d) = digest {
                last_occurrence.insert(d, index);
            }
            digests.push(digest);
            if let Some(target) = &c.target {
                let could_supersede_earlier = seen_targets.contains(target)
                    || matches!(
                        target,
                        TargetKey::Read {
                            path,
                            range: ReadRange::Whole,
                        } if seen_read_paths.contains(path.as_str())
                    );
                if could_supersede_earlier && !c.protected && !c.failed_exit {
                    let is_ok_superseder = match c.shape {
                        OutputShape::GeminiObject => value.is_some_and(Value::is_object),
                        OutputShape::TextField | OutputShape::GeminiOutputField => value
                            .and_then(text_content)
                            .is_some_and(|text| !looks_like_error_result(&text, Some(target))),
                    };
                    if is_ok_superseder {
                        valid_superseder[index] = true;
                    }
                }
                seen_targets.insert(target);
                if let TargetKey::Read { path, .. } = target {
                    seen_read_paths.insert(path.as_str());
                }
            }
        }
        // Scan backward to find the earliest later non-error call superseding each target.
        // Requiring `earliest - index <= opts.keep` retires every in-window superseded result
        // while keeping stubs for already-past-cutoff turns byte-identical across future turns.
        superseded = vec![false; candidates.len()];
        let mut next_exact: HashMap<&TargetKey, usize> = HashMap::new();
        let mut next_whole_read: HashMap<&str, usize> = HashMap::new();
        for index in (0..candidates.len()).rev() {
            if let Some(target) = &candidates[index].target {
                let exact_j = next_exact.get(target).copied();
                let whole_j = match target {
                    TargetKey::Read { path, .. } => next_whole_read.get(path.as_str()).copied(),
                    _ => None,
                };
                let earliest_j = match (exact_j, whole_j) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                };
                if earliest_j.is_some_and(|j| j - index <= opts.keep) {
                    superseded[index] = true;
                }
                if valid_superseder[index] {
                    next_exact.insert(target, index);
                    if let TargetKey::Read {
                        path,
                        range: ReadRange::Whole,
                    } = target
                    {
                        next_whole_read.insert(path.as_str(), index);
                    }
                }
            }
        }
    }
    let mut changes: Vec<Change<'_>> = Vec::new();
    let mut eligible_bytes: usize = 0;
    let mut saved_bytes: i128 = 0;
    for (index, c) in candidates.iter().enumerate() {
        let Some(value) = request.pointer(&c.path) else {
            continue;
        };
        if opts.restore {
            if !c.protected
                && let Some(id) = marker(value)
            {
                let recovered = recover(ws, id)?;
                let target_path = if c.shape == OutputShape::GeminiOutputField
                    && value.is_string()
                    && recovered.is_object()
                {
                    c.path.strip_suffix("/output").unwrap_or(&c.path)
                } else {
                    c.path.as_str()
                };
                changes.push(Change::Restore {
                    target_path,
                    value: recovered,
                });
            }
            continue;
        }
        if !allowed(c) || marker(value).is_some() {
            continue;
        }
        // Earlier identical copies and superseded same-target results are retired
        // even inside the `keep` window because the latest occurrence stays verbatim.
        let is_duplicate = digests[index]
            .as_ref()
            .and_then(|d| last_occurrence.get(d))
            .is_some_and(|&last| index < last);
        let is_superseded = superseded[index];
        if index >= cutoff && !is_duplicate && !is_superseded {
            continue;
        }
        let (kind, min_stub_cost, gemini_object) = match c.shape {
            OutputShape::GeminiObject => {
                if !value.is_object() {
                    continue;
                }
                if let Some(surrogates) = surrogates
                    && value_contains_char(value, surrogates.marker)
                {
                    continue;
                }
                ("", gemini_object_bare_stub_cost(), true)
            }
            OutputShape::TextField | OutputShape::GeminiOutputField => {
                let Some(kind) = text_kind(value) else {
                    continue;
                };
                // The archive holds valid JSON, so a result with a lone surrogate stays.
                if let Some(surrogates) = surrogates
                    && text_contains_char(value, surrogates.marker)
                {
                    continue;
                }
                (kind, bare_stub_cost(kind), false)
            }
        };
        let bytes = json_len(value)?;
        if bytes < opts.minimum || min_stub_cost >= bytes {
            continue;
        }
        eligible_bytes += bytes;
        changes.push(Change::Retire {
            path: &c.path,
            kind,
            bytes,
            superseded: is_superseded.then_some(c.target.as_ref()).flatten(),
            gemini_object,
        });
    }
    if !opts.restore && eligible_bytes < opts.trigger {
        changes.clear();
    }
    let count = changes.len();
    let mut redactor: Option<Option<&justless_core::redact::Redactor>> = None;
    let mut archived_bytes = 0u64;
    let mut keep_obs_owned: Vec<String> = Vec::new();
    for change in changes {
        let (path, before_bytes, next) = match change {
            Change::Restore { target_path, value } => {
                let original = request
                    .pointer(target_path)
                    .context("missing result field")?;
                (target_path, json_len(original)?, value)
            }
            Change::Retire {
                path,
                kind,
                bytes,
                superseded,
                gemini_object,
            } => {
                let original = request.pointer(path).context("missing result field")?;
                // Serialize once and archive BEFORE replacing so recall reproduces the exact original.
                let serialized = serde_json::to_vec(original)?;
                debug_assert_eq!(serialized.len(), bytes);
                let (id, added) = archive_serialized_inner(ws, &serialized)?;
                archived_bytes = archived_bytes.saturating_add(added);
                keep_obs_owned.push(id.clone());
                let redactor =
                    *redactor.get_or_insert_with(|| justless_core::redact::for_workspace(ws));
                let stub = if gemini_object {
                    build_gemini_object_stub(&id, bytes, redactor, superseded)?
                } else {
                    build_stub(original, kind, &id, bytes, redactor, superseded)?
                };
                (path, bytes, stub)
            }
        };
        let original = request.pointer_mut(path).context("missing result field")?;
        saved_bytes += before_bytes as i128 - json_len(&next)? as i128;
        *original = next;
    }
    if archived_bytes > 0 {
        let keep_obs: HashSet<&str> = keep_obs_owned.iter().map(String::as_str).collect();
        maybe_prune_observations_keeping(ws, &keep_obs, None, archived_bytes, 0);
    }
    Ok((count, saved_bytes))
}

/// Retire old, duplicate or superseded tool outputs in an OpenCode v1 or v2
/// message payload in place, returning how many tool outputs changed.
pub fn mask_opencode(ws: &Workspace, request: &mut Value, model: Option<&str>) -> Result<usize> {
    if held(request, model).is_some() {
        return Ok(0);
    }
    let opts = MaskOptions {
        keep: 3,
        minimum: 1024,
        trigger: 0,
        restore: false,
        pins: Vec::new(),
        keep_tools: Vec::new(),
    };
    let (count, _) = mask_request(ws, request, None, &opts)?;
    Ok(count)
}

pub fn run(ws: &Workspace, name: &str, args: &ArgMatches) -> Result<()> {
    if name == "recall" {
        let selection = Selection::of(args)?;
        if args.is_present("list") {
            ensure!(
                selection.whole(),
                "--from, --to and --grep select lines of one result, not --list rows"
            );
            return list_tool_uses(ws, args.value_of("list"), selection.limit);
        }
        // What a recall prints comes back into context, so `stats` and the status
        // line report it beside the savings it reverses.
        let (printed, proxy) = recall(ws, args, &selection)?;
        crate::history::recalled_archive(ws, printed, proxy);
        return Ok(());
    }
    let mut input = Vec::new();
    io::stdin().lock().read_to_end(&mut input)?;
    let (mut request, surrogates) = decode_request(&input)?;
    let restore = args.is_present("restore");
    if !restore && let Some(reason) = held(&request, args.value_of("model")) {
        if args.is_present("stats") {
            eprintln!("{}", json!({"changed":0,"bytes_saved":0,"held":reason}));
        }
        // A held request is returned exactly as read.
        return Ok(io::stdout().lock().write_all(&input)?);
    }
    let opts = MaskOptions {
        keep: justless_core::cli_args::read_num(args, "keep", 0)?,
        minimum: justless_core::cli_args::read_num(args, "min-bytes", 0)?,
        trigger: justless_core::cli_args::read_num(args, "trigger-bytes", 0)?,
        restore,
        pins: args.values_of("pin").into_iter().flatten().collect(),
        keep_tools: args.values_of("keep-tool").into_iter().flatten().collect(),
    };
    let (count, saved_bytes) = mask_request(ws, &mut request, surrogates.as_ref(), &opts)?;
    if args.is_present("stats") {
        eprintln!(
            "{}",
            json!({"changed":count,"bytes_saved":saved_bytes,"held":null})
        );
    }
    let output = encode_request(&request, surrogates.as_ref())?;
    io::stdout().lock().write_all(&output)?;
    Ok(())
}

/// Unpaired UTF-16 surrogate escapes, such as `\ud83d` from a JavaScript or
/// Python string cut inside a character, replaced while the request is parsed.
struct Surrogates {
    /// A private-use character absent from the request. Each escape becomes
    /// this character followed by the escape's four hex digits.
    marker: char,
    count: usize,
}

/// Parses a request. serde_json rejects unpaired surrogate escapes, so each is
/// replaced with a marker that `encode_request` turns back into the escape.
fn decode_request(input: &[u8]) -> Result<(Value, Option<Surrogates>)> {
    let hex = |at: usize| {
        input
            .get(at..at + 4)
            .and_then(|digits| std::str::from_utf8(digits).ok())
            .and_then(|digits| u16::from_str_radix(digits, 16).ok())
    };
    let escape = |at: usize| {
        (input.get(at..at + 2) == Some(b"\\u"))
            .then(|| hex(at + 2))
            .flatten()
    };
    let mut lone = Vec::new();
    let mut i = 0;
    // A backslash appears only inside strings and always starts an escape.
    while i < input.len() {
        if input[i] != b'\\' {
            i += 1;
            continue;
        }
        match escape(i) {
            Some(0xD800..=0xDBFF) if matches!(escape(i + 6), Some(0xDC00..=0xDFFF)) => i += 12,
            Some(0xD800..=0xDFFF) => {
                lone.push(i);
                i += 6;
            }
            Some(_) => i += 6,
            None => i += 2,
        }
    }
    if lone.is_empty() {
        return Ok((
            serde_json::from_slice(input).context("decode request")?,
            None,
        ));
    }
    let lower = input.to_ascii_lowercase();
    let marker = ('\u{E000}'..='\u{F8FF}')
        .rev()
        .find(|c| {
            let escaped = format!("\\u{:04x}", *c as u32);
            !contains(input, c.encode_utf8(&mut [0; 4]).as_bytes())
                && !contains(&lower, escaped.as_bytes())
        })
        .context("decode request: no private-use character is free to mark surrogates")?;
    let mut text = Vec::with_capacity(input.len() + lone.len() * 6);
    let mut start = 0;
    for &at in &lone {
        text.extend_from_slice(&input[start..at]);
        text.extend_from_slice(format!("\\u{:04x}", marker as u32).as_bytes());
        text.extend_from_slice(&input[at + 2..at + 6]);
        start = at + 6;
    }
    text.extend_from_slice(&input[start..]);
    let request = serde_json::from_slice(&text).context("decode request")?;
    let count = lone.len();
    Ok((request, Some(Surrogates { marker, count })))
}

/// Serializes a request, restoring each surrogate escape `decode_request` marked.
fn encode_request(request: &Value, surrogates: Option<&Surrogates>) -> Result<Vec<u8>> {
    let output = serde_json::to_vec(request)?;
    let Some(surrogates) = surrogates else {
        return Ok(output);
    };
    let mut buffer = [0; 4];
    let marker = surrogates.marker.encode_utf8(&mut buffer).as_bytes();
    let mut restored = Vec::with_capacity(output.len());
    let mut count = 0;
    let mut i = 0;
    while i < output.len() {
        let digits = output[i..]
            .strip_prefix(marker)
            .and_then(|rest| rest.get(..4))
            .filter(|digits| digits.iter().all(u8::is_ascii_hexdigit));
        if let Some(digits) = digits {
            restored.extend_from_slice(b"\\u");
            restored.extend_from_slice(digits);
            count += 1;
            i += marker.len() + 4;
        } else {
            restored.push(output[i]);
            i += 1;
        }
    }
    ensure!(
        count == surrogates.count,
        "restored results contain U+{:04X}, which marks surrogate escapes in this request",
        surrogates.marker as u32
    );
    Ok(restored)
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_provider_model_names() {
        for (raw, expected) in [
            (
                "openrouter/anthropic/claude-sonnet-4.5",
                "claude-sonnet-4-5",
            ),
            ("us.anthropic.claude-opus-5-5", "claude-opus-5-5"),
            ("anthropic.claude-opus-4-6-v1:0", "claude-opus-4-6"),
            ("global.anthropic.claude-haiku-5-5", "claude-haiku-5-5"),
            ("claude-opus-4-5@20251101", "claude-opus-4-5"),
            ("Claude-Opus-4-6[1m]", "claude-opus-4-6"),
            ("databricks-claude-opus-5-5", "claude-opus-5-5"),
            (
                "databricks/databricks-claude-sonnet-4-5",
                "claude-sonnet-4-5",
            ),
            ("anthropic:claude-opus-5-5", "claude-opus-5-5"),
            ("vertex_ai/claude-opus-4-5@20251101", "claude-opus-4-5"),
            ("gpt-5.5", "gpt-5-5"),
        ] {
            assert_eq!(normalize_model(raw), expected, "{raw}");
        }
        for unbound in [
            "claude-3-5-sonnet-20241022",
            "claude-opus-4-8",
            "claude-haiku-4-5",
            "claude-sonnet-4",
            "claude-opus-5",
            "claude-sonnet-5-20260115",
            "claude-fable-5",
            "claude-mythos-5",
            "claude-mythos-preview",
        ] {
            assert!(UNBOUND_THINKING.is_match(unbound), "{unbound}");
        }
        for bound in [
            "claude-opus-5-5",
            "claude-sonnet-5-5",
            "claude-haiku-5-5",
            "claude-fable-5-1",
            "claude-mythos-5-2",
            "claude-opus-6",
        ] {
            assert!(!UNBOUND_THINKING.is_match(bound), "{bound}");
        }
    }

    #[test]
    fn tool_use_ids_are_plain_tokens() {
        assert!(valid_tool_use_id("toolu_01HxV9mTq3K8c2YdL5aZ7wPe"));
        assert!(valid_tool_use_id("call-1_A"));
        for bad in ["", "../x", "a/b", "a b", &"x".repeat(201)] {
            assert!(!valid_tool_use_id(bad), "{bad}");
        }
    }

    #[test]
    fn grep_counts_the_matching_lines_its_limit_leaves_out() {
        let text = (1..=30)
            .map(|i| format!("order-42 progress {i}\n"))
            .collect::<String>()
            + "order-42 FAILED\n";
        let grep = |limit: usize| {
            let selection = Selection {
                from: 1,
                to: usize::MAX,
                grep: Some("order-42"),
                limit,
            };
            let mut out = Vec::new();
            selection.write(&mut out, text.as_bytes()).unwrap();
            String::from_utf8(out).unwrap()
        };
        assert_eq!(
            grep(2),
            "1: order-42 progress 1\n2: order-42 progress 2\n\
             [2 of 31 matching lines shown; --limit 31 shows all]\n"
        );
        let all = grep(31);
        assert_eq!(all.lines().count(), 31, "{all}");
        assert!(all.ends_with("31: order-42 FAILED\n"), "{all}");
    }

    fn test_workspace() -> (tempfile::TempDir, Workspace) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let ws = Workspace {
            state: root.join(".justless"),
            cwd: root.clone(),
            origin: root.clone(),
            root,
        };
        (dir, ws)
    }

    fn default_opts(keep: usize) -> MaskOptions<'static> {
        MaskOptions {
            keep,
            minimum: 1024,
            trigger: 0,
            restore: false,
            pins: Vec::new(),
            keep_tools: Vec::new(),
        }
    }

    fn tool_messages(results: &[(&str, &str, Value, bool)]) -> Value {
        let mut messages = vec![json!({"role":"user","content":"investigate"})];
        for (call_id, tool, content, is_error) in results {
            messages.push(json!({"role":"assistant","content":[
                {"type":"tool_use","id":call_id,"name":tool,"input":{}}
            ]}));
            let mut result = json!({"type":"tool_result","tool_use_id":call_id,"content":content});
            if *is_error {
                result["is_error"] = json!(true);
            }
            messages.push(json!({"role":"user","content":[result]}));
        }
        json!({"model":"claude-sonnet-4-6","messages":messages})
    }

    #[test]
    fn retires_earlier_duplicate_results_even_inside_keep_window_with_exact_recall() {
        let (_dir, ws) = test_workspace();
        let dup = "repeated build output line\n".repeat(100);
        let unique = "unique diagnostic output\n".repeat(100);
        let original = tool_messages(&[
            ("c0", "bash", json!(dup), false),
            ("c1", "read", json!(unique), false),
            ("c2", "bash", json!([{"type":"text","text":dup}]), false),
            ("c3", "bash", json!(dup), false),
        ]);
        // keep=5 covers all 4 results, yet earlier identical copies c0 and c2
        // are retired immediately because c3 holds the exact text verbatim.
        let mut masked = original.clone();
        let (changed, saved) = mask_request(&ws, &mut masked, None, &default_opts(5)).unwrap();
        assert_eq!(changed, 2);
        assert!(saved > 4000, "saved={saved}");

        let s0 = &masked["messages"][2]["content"][0]["content"];
        let s1 = &masked["messages"][4]["content"][0]["content"];
        let s2 = &masked["messages"][6]["content"][0]["content"];
        let s3 = &masked["messages"][8]["content"][0]["content"];
        let id0 = marker(s0).expect("c0 retired");
        let id2 = marker(s2).expect("c2 retired");
        assert_eq!(s1, &json!(unique));
        assert_eq!(s3, &json!(dup));
        assert_eq!(recover(&ws, id0).unwrap(), json!(dup));
        assert_eq!(
            recover(&ws, id2).unwrap(),
            json!([{"type":"text","text":dup}])
        );

        // Idempotent when re-masked, and lossless under --restore.
        let mut remasked = masked.clone();
        let (again, _) = mask_request(&ws, &mut remasked, None, &default_opts(5)).unwrap();
        assert_eq!(again, 0);
        assert_eq!(remasked, masked);

        let mut restored = masked.clone();
        let mut restore_opts = default_opts(5);
        restore_opts.restore = true;
        mask_request(&ws, &mut restored, None, &restore_opts).unwrap();
        assert_eq!(restored, original);
    }

    #[test]
    fn duplicate_early_retirement_respects_protected_pin_keep_tool_and_trigger() {
        let (_dir, ws) = test_workspace();
        let dup = "same output line\n".repeat(120);
        let req = tool_messages(&[
            ("err_call", "bash", json!(dup), true),
            ("pinned_call", "bash", json!(dup), false),
            ("kept_tool_call", "read", json!(dup), false),
            ("latest_call", "bash", json!(dup), false),
        ]);
        let mut masked = req.clone();
        let opts = MaskOptions {
            keep: 10,
            minimum: 1024,
            trigger: 0,
            restore: false,
            pins: vec!["pinned_call"],
            keep_tools: vec!["read"],
        };
        let (changed, _) = mask_request(&ws, &mut masked, None, &opts).unwrap();
        assert_eq!(changed, 0);
        assert_eq!(masked, req);

        // Trigger threshold still gates duplicate retirement.
        let mut high_trigger = req.clone();
        let opts = MaskOptions {
            keep: 10,
            minimum: 1024,
            trigger: 100_000,
            restore: false,
            pins: Vec::new(),
            keep_tools: Vec::new(),
        };
        let (changed, _) = mask_request(&ws, &mut high_trigger, None, &opts).unwrap();
        assert_eq!(changed, 0);
        assert_eq!(high_trigger, req);
    }

    #[test]
    fn retired_stubs_stay_prefix_cache_identical_as_conversation_grows() {
        let (_dir, ws) = test_workspace();
        let run_fail = format!(
            "{}error[E0425]: cannot find value `tax` in this scope\n\
             [justless run-Ab12 · 1.8 KB of 9.4 KB shown · exit 101]\n",
            "   Compiling demo v0.1.0\n".repeat(80)
        );
        let outline = format!(
            "revision 77501e2869cd09afbec6895c · 977 lines\n{}",
            "#1 L1-10 function foo  fn foo()\n".repeat(60)
        );
        let other = "normal output line\n".repeat(100);

        // Turn 1: run_fail appears twice inside keep=3 -> index 0 retires early.
        let mut turn1 = tool_messages(&[
            ("c0", "bash", json!(run_fail), false),
            ("c1", "read", json!(outline), false),
            ("c2", "bash", json!(run_fail), false),
        ]);
        mask_request(&ws, &mut turn1, None, &default_opts(3)).unwrap();
        let stub0_t1 = turn1["messages"][2]["content"][0]["content"].clone();
        assert!(marker(&stub0_t1).is_some());

        // Turn 2: append c3 (other). Now c0 is also past cutoff; its stub MUST stay identical.
        let mut turn2 = tool_messages(&[
            ("c0", "bash", json!(run_fail), false),
            ("c1", "read", json!(outline), false),
            ("c2", "bash", json!(run_fail), false),
            ("c3", "bash", json!(other), false),
        ]);
        mask_request(&ws, &mut turn2, None, &default_opts(3)).unwrap();
        assert_eq!(turn2["messages"][2]["content"][0]["content"], stub0_t1);
        // Entire prefix from Turn 1 is unchanged in Turn 2!
        assert_eq!(
            turn2["messages"].as_array().unwrap()[..7],
            turn1["messages"].as_array().unwrap()[..7]
        );

        // Turn 3: append c4 -> c1 (outline) now retires too; c0 stays identical.
        let mut turn3 = tool_messages(&[
            ("c0", "bash", json!(run_fail), false),
            ("c1", "read", json!(outline), false),
            ("c2", "bash", json!(run_fail), false),
            ("c3", "bash", json!(other), false),
            ("c4", "bash", json!(other), false),
        ]);
        mask_request(&ws, &mut turn3, None, &default_opts(3)).unwrap();
        let stub1_t3 = turn3["messages"][4]["content"][0]["content"].clone();
        assert_eq!(turn3["messages"][2]["content"][0]["content"], stub0_t1);
        assert!(marker(&stub1_t3).is_some());

        // Turn 4: append c5 -> c0 and c1 both remain byte-for-byte identical.
        let mut turn4 = tool_messages(&[
            ("c0", "bash", json!(run_fail), false),
            ("c1", "read", json!(outline), false),
            ("c2", "bash", json!(run_fail), false),
            ("c3", "bash", json!(other), false),
            ("c4", "bash", json!(other), false),
            ("c5", "bash", json!("extra\n".repeat(300)), false),
        ]);
        mask_request(&ws, &mut turn4, None, &default_opts(3)).unwrap();
        assert_eq!(turn4["messages"][2]["content"][0]["content"], stub0_t1);
        assert_eq!(turn4["messages"][4]["content"][0]["content"], stub1_t3);
        // c2 had the same run_fail content as c0, so when c2 retires it gets the exact same stub.
        assert_eq!(turn4["messages"][6]["content"][0]["content"], stub0_t1);
    }

    #[test]
    fn semantic_cues_preserve_key_context_and_respect_bounds_and_redaction() {
        let (_dir, ws) = test_workspace();
        let run_output = format!(
            "{}\x1b[1;31merror[E0308]\x1b[0m: mismatched types in checkout\n\
             [justless run-Zx99 · 2.0 KB of 14.0 KB shown · exit 101]\n",
            "   Compiling app v0.1.0\n".repeat(80)
        );
        let outline_output = format!(
            "revision 77501e2869cd09afbec6895c · 977 lines\n{}",
            "#1 L1-10 function helper  fn helper()\n".repeat(60)
        );
        let file_header_output = format!(
            "src/pricing.rs (revision 77501e2869cd09af, 420 lines)\n{}",
            "pub fn rate() -> u64 { 1 }\n".repeat(80)
        );
        let failure_output = format!(
            "{}test checkout::applies_discount ... FAILED\n\
             test result: FAILED. 12 passed; 1 failed; 0 ignored\n",
            "running 13 tests\n".repeat(100)
        );
        let plain_output = "plain log line without structure\n".repeat(100);
        // Secret spanning past the 80-char truncation point must be redacted BEFORE truncation.
        // Built at runtime so `real_build_and_source_output_have_nothing_to_redact` sees no literal secrets.
        let secret = format!(
            "{}_{}{}",
            "ghp", "7kQ9mN2pR5tV8wX1yZ4", "bC6dF0hJ3lM9nP2qS4rT6"
        );
        let secret_error = format!(
            "{}error: failed to authenticate with upstream registry using token {secret} during push\n",
            "info: uploading package\n".repeat(100)
        );
        let short_secret_error = format!(
            "{}error: rejected token {secret}\n",
            "info: calling api\n".repeat(100)
        );
        let pem_head = format!("-----{} RSA {}-----", "BEGIN", "PRIVATE KEY");
        let pem_tail = format!("-----{} RSA {}-----", "END", "PRIVATE KEY");
        let pem_error = format!(
            "{}error: {pem_head}MIIEpAIBAAKCAQEA0123456789abcdef0123456789abcdef{pem_tail}\n",
            "info: loading tls\n".repeat(100)
        );

        let req = tool_messages(&[
            ("r_run", "bash", json!(run_output), false),
            ("r_out", "read", json!(outline_output), false),
            ("r_hdr", "read", json!(file_header_output), false),
            ("r_fail", "bash", json!(failure_output), false),
            ("r_plain", "bash", json!(plain_output), false),
            ("r_sec", "bash", json!(secret_error), false),
            ("r_sec_short", "bash", json!(short_secret_error), false),
            ("r_pem", "bash", json!(pem_error), false),
        ]);
        let mut masked = req.clone();
        mask_request(&ws, &mut masked, None, &default_opts(0)).unwrap();

        let stub_at = |idx: usize| {
            masked["messages"][2 + idx * 2]["content"][0]["content"]
                .as_str()
                .unwrap()
                .to_owned()
        };

        let s_run = stub_at(0);
        assert!(s_run.starts_with(PREFIX) && s_run.ends_with(']'), "{s_run}");
        assert!(s_run.contains("run-Zx99 · exit 101"), "{s_run}");
        assert!(s_run.contains("error[E0308]: mismatched types"), "{s_run}");
        assert!(!s_run.contains('\x1b'), "{s_run}");
        assert!(marker(&json!(s_run)).is_some());

        let s_out = stub_at(1);
        assert!(
            s_out.contains(" · revision 77501e2869cd09afbec6895c · 977 lines]"),
            "{s_out}"
        );
        assert!(marker(&json!(s_out)).is_some());

        let s_hdr = stub_at(2);
        assert!(
            s_hdr.contains(" · src/pricing.rs (revision 77501e2869cd09af, 420 lines)]"),
            "{s_hdr}"
        );
        assert!(marker(&json!(s_hdr)).is_some());

        let s_fail = stub_at(3);
        assert!(
            s_fail.contains(" · test checkout::applies_discount ... FAILED]"),
            "{s_fail}"
        );
        assert!(marker(&json!(s_fail)).is_some());

        // Plain output gets the classic bare stub with no extra cue bytes.
        let s_plain = stub_at(4);
        assert_eq!(s_plain.len(), PREFIX.len() + 64 + 1, "{s_plain}");
        assert!(valid_id(
            s_plain
                .strip_prefix(PREFIX)
                .unwrap()
                .strip_suffix(']')
                .unwrap()
        ));

        // Secret-bearing errors never leak the raw secret into the retired stub,
        // even when the secret straddles the 80-char truncation boundary.
        let s_sec = stub_at(5);
        assert!(!s_sec.contains("ghp_"), "leaked secret: {s_sec}");
        assert!(!s_sec.contains("7kQ9mN"), "leaked secret body: {s_sec}");
        assert!(!s_sec.contains("[redacted:github-token…"), "{s_sec}");
        assert!(s_sec.contains("error: failed to authenticate"), "{s_sec}");
        assert!(marker(&json!(s_sec)).is_some());

        let s_sec_short = stub_at(6);
        assert!(
            !s_sec_short.contains("ghp_"),
            "leaked secret: {s_sec_short}"
        );
        assert!(
            s_sec_short.contains("[redacted:github-token"),
            "expected redaction marker: {s_sec_short}"
        );
        assert!(marker(&json!(s_sec_short)).is_some());

        // PEM private key lines are dropped rather than surfaced in cues.
        let s_pem = stub_at(7);
        assert!(!s_pem.contains("PRIVATE KEY"), "{s_pem}");
        assert!(!s_pem.contains("MIIEpA"), "{s_pem}");
        assert_eq!(s_pem.len(), PREFIX.len() + 64 + 1, "{s_pem}");

        // Every enriched stub stays strictly under 35% of the original bytes and restores exactly.
        let mut restored = masked.clone();
        let mut restore_opts = default_opts(0);
        restore_opts.restore = true;
        mask_request(&ws, &mut restored, None, &restore_opts).unwrap();
        assert_eq!(restored, req);

        // Size guard: on a small result where the enriched stub would exceed 35% of
        // original bytes, fall back cleanly to the bare stub.
        let small_err = format!(
            "error: short failure message with details that make a cue too wide for 35 percent\n{}",
            "x".repeat(220)
        );
        let id = archive(&ws, &json!(small_err)).unwrap();
        let orig_bytes = serde_json::to_vec(&json!(small_err)).unwrap().len();
        let stub = build_stub(
            &json!(small_err),
            "",
            &id,
            orig_bytes,
            justless_core::redact::for_workspace(&ws),
            None,
        )
        .unwrap();
        assert_eq!(stub, json!(format!("{PREFIX}{id}]")));
    }

    #[test]
    fn semantic_cues_cover_multifile_outlines_grouped_search_and_tail_summaries() {
        let (_dir, ws) = test_workspace();
        let multi_outline = format!(
            "=== Cargo.toml ===\nrevision 0123456789abcdef01234567 · 42 lines\n{}",
            "#1 L1-5 table package\n".repeat(80)
        );
        let id_hex = "b".repeat(64);
        let outside_read = format!(
            "{PREFIX}{id_hex}] exact original Read result · 298 lines\n{}",
            "#1 L1-20 function main  fn main()\n".repeat(80)
        );
        let grouped_grep = format!(
            "{PREFIX}{id_hex}] exact original result\nGrep: 150 matches in 31 files\n{}",
            "src/big.rs ×150\n".repeat(120)
        );
        // Error appearing only at the tail of a 1500-line log is still caught.
        let long_log = format!(
            "{}=== 2 failed, 148 passed in 3.10s ===\n",
            "ok step completed cleanly\n".repeat(1500)
        );
        let req = tool_messages(&[
            ("m1", "read", json!(multi_outline), false),
            ("m2", "read", json!(outside_read), false),
            ("m3", "grep", json!(grouped_grep), false),
            ("m4", "bash", json!(long_log), false),
        ]);
        let mut masked = req.clone();
        mask_request(&ws, &mut masked, None, &default_opts(0)).unwrap();
        let stub_at = |idx: usize| {
            masked["messages"][2 + idx * 2]["content"][0]["content"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        assert!(
            stub_at(0).contains(" · Cargo.toml (revision 0123456789abcdef01234567 · 42 lines)]"),
            "{}",
            stub_at(0)
        );
        assert!(
            stub_at(1).contains(" · Read outline · 298 lines]"),
            "{}",
            stub_at(1)
        );
        assert!(
            stub_at(2).contains(" · Grep: 150 matches in 31 files]"),
            "{}",
            stub_at(2)
        );
        assert!(
            stub_at(3).contains(" · === 2 failed, 148 passed in 3.10s ===]"),
            "{}",
            stub_at(3)
        );
        // Round-trip restores exact originals, including hook-archived headers!
        let mut restored = masked.clone();
        let mut restore_opts = default_opts(0);
        restore_opts.restore = true;
        mask_request(&ws, &mut restored, None, &restore_opts).unwrap();
        assert_eq!(restored, req);
    }

    #[test]
    fn marker_distinguishes_stubs_from_archived_read_and_search_headers() {
        let id = "a".repeat(64);
        assert_eq!(marker(&json!(format!("{PREFIX}{id}]"))), Some(id.as_str()));
        assert_eq!(
            marker(&json!(format!(
                "{PREFIX}{id} · run-ab12 · exit 1 · error[E01]]"
            ))),
            Some(id.as_str())
        );
        // Hook-archived Read and Grep outputs start with `[justless recall ID] exact ...`
        // and must NOT be confused with retired stubs.
        assert_eq!(
            marker(&json!(format!(
                "{PREFIX}{id}] exact original Read result · 298 lines\n#1 L1-5 fn a()"
            ))),
            None
        );
        assert_eq!(
            marker(&json!(format!(
                "{PREFIX}{id}] exact original result\nGrep: 12 matches in 3 files"
            ))),
            None
        );
        assert_eq!(marker(&json!(format!("{PREFIX}{id} · ]"))), None);
        assert_eq!(
            marker(&json!(format!("{PREFIX}{id} · line1\nline2]"))),
            None
        );
    }

    fn tool_messages_with_inputs(results: &[(&str, &str, Value, Value, bool)]) -> Value {
        let mut messages = vec![json!({"role":"user","content":"investigate"})];
        for (call_id, tool, input, content, is_error) in results {
            messages.push(json!({"role":"assistant","content":[
                {"type":"tool_use","id":call_id,"name":tool,"input":input}
            ]}));
            let mut result = json!({"type":"tool_result","tool_use_id":call_id,"content":content});
            if *is_error {
                result["is_error"] = json!(true);
            }
            messages.push(json!({"role":"user","content":[result]}));
        }
        json!({"model":"claude-sonnet-4-6","messages":messages})
    }

    #[test]
    fn retires_superseded_same_file_read_after_edit_inside_keep_window_and_restores_exact() {
        let (_dir, ws) = test_workspace();
        let pre_edit =
            "pub fn handle_agent_hook() -> usize {\n    let count = 1;\n    count\n}\n".repeat(600);
        let post_edit =
            "pub fn handle_agent_hook() -> usize {\n    let count = 2;\n    count\n}\n".repeat(600);
        assert_ne!(pre_edit, post_edit);
        assert!(pre_edit.len() > 35_000);

        let original = tool_messages_with_inputs(&[
            (
                "r1",
                "Read",
                json!({"file_path": "src/agents.rs"}),
                json!(pre_edit),
                false,
            ),
            (
                "e1",
                "Edit",
                json!({"file_path": "src/agents.rs"}),
                json!("edited src/agents.rs"),
                false,
            ),
            (
                "r2",
                "Read",
                json!({"file_path": "./src//agents.rs"}),
                json!(post_edit),
                false,
            ),
        ]);

        // All 3 results sit inside keep=3, yet r1 is superseded by r2.
        let mut masked = original.clone();
        let (changed, saved) = mask_request(&ws, &mut masked, None, &default_opts(3)).unwrap();
        assert_eq!(changed, 1);
        assert!(saved > 35_000, "saved={saved}");

        let s0 = masked["messages"][2]["content"][0]["content"]
            .as_str()
            .unwrap();
        let s1 = &masked["messages"][4]["content"][0]["content"];
        let s2 = &masked["messages"][6]["content"][0]["content"];

        assert!(
            s0.starts_with(PREFIX) && s0.contains(" · superseded Read src/agents.rs]"),
            "unexpected superseded stub: {s0}"
        );
        let id0 = marker(&masked["messages"][2]["content"][0]["content"]).expect("r1 stub marker");
        assert_eq!(s1, &json!("edited src/agents.rs"));
        assert_eq!(s2, &json!(post_edit), "latest read must stay verbatim");
        assert_eq!(recover(&ws, id0).unwrap(), json!(pre_edit));

        // Idempotent when re-masked, and lossless under --restore.
        let mut remasked = masked.clone();
        let (again, _) = mask_request(&ws, &mut remasked, None, &default_opts(3)).unwrap();
        assert_eq!(again, 0);
        assert_eq!(remasked, masked);

        let mut restored = masked.clone();
        let mut restore_opts = default_opts(3);
        restore_opts.restore = true;
        mask_request(&ws, &mut restored, None, &restore_opts).unwrap();
        assert_eq!(restored, original);
    }

    #[test]
    fn ranged_read_supersession_respects_offsets_and_whole_file_coverage() {
        let (_dir, ws) = test_workspace();
        let chunk_a = "line in chunk A\n".repeat(120);
        let chunk_b = "line in chunk B\n".repeat(120);
        let chunk_a_v2 = "updated line in chunk A\n".repeat(120);
        let whole_v1 = "whole file v1\n".repeat(140);
        let whole_v2 = "whole file v2\n".repeat(140);

        // 1. Different line ranges are NEVER superseded by each other.
        let diff_ranges = tool_messages_with_inputs(&[
            (
                "r1",
                "Read",
                json!({"file_path": "src/lib.rs", "offset": 1, "limit": 50}),
                json!(chunk_a),
                false,
            ),
            (
                "r2",
                "Read",
                json!({"file_path": "src/lib.rs", "offset": 51, "limit": 50}),
                json!(chunk_b),
                false,
            ),
        ]);
        let mut masked = diff_ranges.clone();
        let (changed, _) = mask_request(&ws, &mut masked, None, &default_opts(5)).unwrap();
        assert_eq!(changed, 0);
        assert_eq!(masked, diff_ranges);

        // 2. Partial read NEVER supersedes an earlier whole-file read.
        let whole_then_partial = tool_messages_with_inputs(&[
            (
                "r1",
                "Read",
                json!({"file_path": "src/lib.rs"}),
                json!(whole_v1),
                false,
            ),
            (
                "r2",
                "Read",
                json!({"file_path": "src/lib.rs", "offset": 10, "limit": 50}),
                json!(chunk_a),
                false,
            ),
        ]);
        let mut masked = whole_then_partial.clone();
        let (changed, _) = mask_request(&ws, &mut masked, None, &default_opts(5)).unwrap();
        assert_eq!(changed, 0);

        // 3. Same (path, offset, limit) supersedes the earlier read.
        let same_range = tool_messages_with_inputs(&[
            (
                "r1",
                "Read",
                json!({"file_path": "src/lib.rs", "offset": 10, "limit": 50}),
                json!(chunk_a),
                false,
            ),
            (
                "r2",
                "Read",
                json!({"file_path": "src/lib.rs", "offset": 10, "limit": 50}),
                json!(chunk_a_v2),
                false,
            ),
        ]);
        let mut masked = same_range.clone();
        let (changed, _) = mask_request(&ws, &mut masked, None, &default_opts(5)).unwrap();
        assert_eq!(changed, 1);
        let s0 = masked["messages"][2]["content"][0]["content"]
            .as_str()
            .unwrap();
        assert!(s0.contains(" · superseded Read src/lib.rs"), "{s0}");
        assert_eq!(
            masked["messages"][4]["content"][0]["content"],
            json!(chunk_a_v2)
        );

        // 4. Later whole-file read supersedes earlier partial reads of the same path.
        let partial_then_whole = tool_messages_with_inputs(&[
            (
                "r1",
                "read_file",
                json!({"Path": "src/lib.rs", "StartLine": 10, "EndLine": 60}),
                json!(chunk_a),
                false,
            ),
            (
                "r2",
                "read_file",
                json!({"Path": "src/lib.rs"}),
                json!(whole_v2),
                false,
            ),
        ]);
        let mut masked = partial_then_whole.clone();
        let (changed, _) = mask_request(&ws, &mut masked, None, &default_opts(5)).unwrap();
        assert_eq!(changed, 1);
        let s0 = masked["messages"][2]["content"][0]["content"]
            .as_str()
            .unwrap();
        assert!(
            s0.contains(" · superseded Read src/lib.rs (L10-60)]"),
            "{s0}"
        );
        assert_eq!(
            masked["messages"][4]["content"][0]["content"],
            json!(whole_v2)
        );
    }

    #[test]
    fn superseded_bash_grep_glob_error_guards_and_secret_redaction() {
        let (_dir, ws) = test_workspace();
        let fail_a = format!(
            "{}error[E0308]: mismatched types\n\
             test result: FAILED. 10 passed; 1 failed\n\
             [justless run-Aa11 · 1.2 KB of 8.0 KB shown · exit 101]\n",
            "   Compiling app v0.1.0\n".repeat(80)
        );
        let fail_b = format!(
            "{}error[E0425]: cannot find value `x`\n\
             test result: FAILED. 10 passed; 1 failed\n\
             [justless run-Bb22 · 1.2 KB of 8.0 KB shown · exit 101]\n",
            "   Compiling app v0.1.0\n".repeat(80)
        );
        let pass_run = format!(
            "{}test result: ok. 11 passed; 0 failed\n\
             [justless run-Cc33 · 1.1 KB of 7.0 KB shown · exit 0]\n",
            "   Compiling app v0.1.0\n".repeat(80)
        );

        // 1. Two different failing runs: later error must NOT supersede earlier error.
        let two_errors = tool_messages_with_inputs(&[
            (
                "b1",
                "Bash",
                json!({"command": "cargo test"}),
                json!(fail_a),
                false,
            ),
            (
                "b2",
                "Bash",
                json!({"command": "cargo test"}),
                json!(fail_b),
                false,
            ),
        ]);
        let mut masked = two_errors.clone();
        let (changed, _) = mask_request(&ws, &mut masked, None, &default_opts(5)).unwrap();
        assert_eq!(changed, 0);

        // 2. Failing run followed by passing run of same command: earlier failing run retires!
        let fail_then_pass = tool_messages_with_inputs(&[
            (
                "b1",
                "Bash",
                json!({"command": "cargo   test"}),
                json!(fail_a),
                false,
            ),
            (
                "b2",
                "Bash",
                json!({"command": "cargo test"}),
                json!(pass_run),
                false,
            ),
        ]);
        let mut masked = fail_then_pass.clone();
        let (changed, _) = mask_request(&ws, &mut masked, None, &default_opts(5)).unwrap();
        assert_eq!(changed, 1);
        let s0 = masked["messages"][2]["content"][0]["content"]
            .as_str()
            .unwrap();
        assert!(
            s0.contains(" · superseded run-Aa11 · exit 101 · error[E0308]"),
            "{s0}"
        );
        assert_eq!(
            masked["messages"][4]["content"][0]["content"],
            json!(pass_run)
        );

        // 3. `is_error: true` result stays protected even when followed by a passing run.
        let protected_err = tool_messages_with_inputs(&[
            (
                "b1",
                "Bash",
                json!({"command": "cargo test"}),
                json!(fail_a),
                true,
            ),
            (
                "b2",
                "Bash",
                json!({"command": "cargo test"}),
                json!(pass_run),
                false,
            ),
        ]);
        let mut masked = protected_err.clone();
        let (changed, _) = mask_request(&ws, &mut masked, None, &default_opts(5)).unwrap();
        assert_eq!(changed, 0);

        // 4. Mutating bash commands are never superseded.
        let mutating = tool_messages_with_inputs(&[
            (
                "m1",
                "Bash",
                json!({"command": "curl -X POST https://api.example.com/jobs -d '{}'"}),
                json!("job-1 created\n".repeat(120)),
                false,
            ),
            (
                "m2",
                "Bash",
                json!({"command": "curl -X POST https://api.example.com/jobs -d '{}'"}),
                json!("job-2 created\n".repeat(120)),
                false,
            ),
        ]);
        let mut masked = mutating.clone();
        let (changed, _) = mask_request(&ws, &mut masked, None, &default_opts(5)).unwrap();
        assert_eq!(changed, 0);

        // 5. Grep & Glob retire same target, but keep differing scopes separate.
        let grep_a = "src/a.rs:10:needle match v1\n".repeat(80);
        let grep_b = "src/a.rs:10:needle match v2\n".repeat(80);
        let grep_ts = "src/a.ts:10:needle match ts\n".repeat(80);
        let grep_req = tool_messages_with_inputs(&[
            (
                "g1",
                "Grep",
                json!({"pattern": "needle", "path": "src", "glob": "*.rs"}),
                json!(grep_a),
                false,
            ),
            (
                "g2",
                "Grep",
                json!({"pattern": "needle", "path": "src", "glob": "*.ts"}),
                json!(grep_ts),
                false,
            ),
            (
                "g3",
                "Grep",
                json!({"pattern": "needle", "path": "src", "glob": "*.rs"}),
                json!(grep_b),
                false,
            ),
        ]);
        let mut masked = grep_req.clone();
        let (changed, _) = mask_request(&ws, &mut masked, None, &default_opts(5)).unwrap();
        assert_eq!(changed, 1);
        let s0 = masked["messages"][2]["content"][0]["content"]
            .as_str()
            .unwrap();
        assert!(s0.contains(" · superseded Grep needle in src]"), "{s0}");
        assert_eq!(
            masked["messages"][4]["content"][0]["content"],
            json!(grep_ts)
        );
        assert_eq!(
            masked["messages"][6]["content"][0]["content"],
            json!(grep_b)
        );

        let glob_req = tool_messages_with_inputs(&[
            (
                "gl1",
                "Glob",
                json!({"pattern": "**/*.rs", "path": "src"}),
                json!("src/old.rs\n".repeat(150)),
                false,
            ),
            (
                "gl2",
                "Glob",
                json!({"pattern": "**/*.rs", "path": "src"}),
                json!("src/new.rs\n".repeat(150)),
                false,
            ),
        ]);
        let mut masked = glob_req.clone();
        let (changed, _) = mask_request(&ws, &mut masked, None, &default_opts(5)).unwrap();
        assert_eq!(changed, 1);
        let s0 = masked["messages"][2]["content"][0]["content"]
            .as_str()
            .unwrap();
        assert!(s0.contains(" · superseded Glob **/*.rs in src]"), "{s0}");

        // 6. Secrets in a read-only bash command are redacted in the superseded cue.
        let secret = format!(
            "{}_{}{}",
            "ghp", "7kQ9mN2pR5tV8wX1yZ4", "bC6dF0hJ3lM9nP2qS4rT6"
        );
        let secret_cmd = format!("curl -H 'Authorization: Bearer {secret}' https://example.com");
        let secret_req = tool_messages_with_inputs(&[
            (
                "sc1",
                "Bash",
                json!({"command": secret_cmd}),
                json!("response body v1\n".repeat(120)),
                false,
            ),
            (
                "sc2",
                "Bash",
                json!({"command": secret_cmd}),
                json!("response body v2\n".repeat(120)),
                false,
            ),
        ]);
        let mut masked = secret_req.clone();
        let (changed, _) = mask_request(&ws, &mut masked, None, &default_opts(5)).unwrap();
        assert_eq!(changed, 1);
        let s0 = masked["messages"][2]["content"][0]["content"]
            .as_str()
            .unwrap();
        assert!(!s0.contains("ghp_"), "leaked secret: {s0}");
        assert!(!s0.contains("7kQ9mN"), "leaked secret body: {s0}");
        assert!(s0.contains(" · superseded "), "{s0}");

        // 7. Preserved-thinking hold-back is unaffected.
        assert_eq!(
            held(&fail_then_pass, Some("claude-opus-5-5")),
            Some("preserved-thinking")
        );
    }

    #[test]
    fn superseded_retirement_works_across_api_shapes_and_stays_prefix_cache_stable() {
        let (_dir, ws) = test_workspace();
        let v1 = "version one source line\n".repeat(120);
        let v2 = "version two source line\n".repeat(120);
        let other = "other output line\n".repeat(120);

        // OpenAI Chat Completions (`arguments` as JSON string)
        let mut chat_req = json!({
            "model": "gpt-5.5",
            "messages": [
                {"role": "assistant", "tool_calls": [
                    {"id": "call_1", "function": {"name": "read_file", "arguments": "{\"file_path\":\"src/app.rs\"}"}}
                ]},
                {"role": "tool", "tool_call_id": "call_1", "name": "read_file", "content": v1},
                {"role": "assistant", "tool_calls": [
                    {"id": "call_2", "function": {"name": "read_file", "arguments": "{\"file_path\":\"src/app.rs\"}"}}
                ]},
                {"role": "tool", "tool_call_id": "call_2", "name": "read_file", "content": v2}
            ]
        });
        let chat_orig = chat_req.clone();
        let (changed, _) = mask_request(&ws, &mut chat_req, None, &default_opts(5)).unwrap();
        assert_eq!(changed, 1);
        assert!(
            chat_req["messages"][1]["content"]
                .as_str()
                .unwrap()
                .contains(" · superseded Read src/app.rs]")
        );
        assert_eq!(chat_req["messages"][3]["content"], json!(v2));
        let mut restore_opts = default_opts(5);
        restore_opts.restore = true;
        mask_request(&ws, &mut chat_req, None, &restore_opts).unwrap();
        assert_eq!(chat_req, chat_orig);

        // OpenAI Responses API (`input` with `function_call` + `function_call_output`)
        let mut resp_req = json!({
            "input": [
                {"type": "function_call", "call_id": "fc_1", "name": "read_file", "arguments": "{\"path\":\"src/app.rs\"}"},
                {"type": "function_call_output", "call_id": "fc_1", "output": v1},
                {"type": "function_call", "call_id": "fc_2", "name": "read_file", "arguments": "{\"path\":\"src/app.rs\"}"},
                {"type": "function_call_output", "call_id": "fc_2", "output": v2}
            ]
        });
        let (changed, _) = mask_request(&ws, &mut resp_req, None, &default_opts(5)).unwrap();
        assert_eq!(changed, 1);
        assert!(
            resp_req["input"][1]["output"]
                .as_str()
                .unwrap()
                .contains(" · superseded Read src/app.rs]")
        );

        // OpenCode format (`parts` with `state.input`)
        let mut oc_req = json!({
            "messages": [{
                "info": {"role": "assistant"},
                "parts": [
                    {"type": "tool", "callID": "oc_1", "tool": "read", "state": {"status": "completed", "input": {"filePath": "src/app.rs"}, "output": v1}},
                    {"type": "tool", "callID": "oc_2", "tool": "read", "state": {"status": "completed", "input": {"filePath": "src/app.rs"}, "output": v2}}
                ]
            }]
        });
        let (changed, _) = mask_request(&ws, &mut oc_req, None, &default_opts(5)).unwrap();
        assert_eq!(changed, 1);
        assert!(
            oc_req["messages"][0]["parts"][0]["state"]["output"]
                .as_str()
                .unwrap()
                .contains(" · superseded Read src/app.rs]")
        );

        // Prefix-cache stability across growing turns:
        // (a) Superseded in-window stub stays identical once it later falls past cutoff.
        let mut t1 = tool_messages_with_inputs(&[
            (
                "c0",
                "Read",
                json!({"file_path": "src/a.rs"}),
                json!(v1),
                false,
            ),
            (
                "c1",
                "Edit",
                json!({"file_path": "src/a.rs"}),
                json!("ok"),
                false,
            ),
            (
                "c2",
                "Read",
                json!({"file_path": "src/a.rs"}),
                json!(v2),
                false,
            ),
        ]);
        mask_request(&ws, &mut t1, None, &default_opts(3)).unwrap();
        let stub0_t1 = t1["messages"][2]["content"][0]["content"].clone();
        assert!(
            stub0_t1
                .as_str()
                .unwrap()
                .contains(" · superseded Read src/a.rs]")
        );

        let mut t2 = tool_messages_with_inputs(&[
            (
                "c0",
                "Read",
                json!({"file_path": "src/a.rs"}),
                json!(v1),
                false,
            ),
            (
                "c1",
                "Edit",
                json!({"file_path": "src/a.rs"}),
                json!("ok"),
                false,
            ),
            (
                "c2",
                "Read",
                json!({"file_path": "src/a.rs"}),
                json!(v2),
                false,
            ),
            (
                "c3",
                "Bash",
                json!({"command": "cargo test"}),
                json!(other),
                false,
            ),
        ]);
        mask_request(&ws, &mut t2, None, &default_opts(3)).unwrap();
        assert_eq!(t2["messages"][2]["content"][0]["content"], stub0_t1);

        // (b) A read that already fell past cutoff before any re-read keeps its original stub.
        let mut before_reread = tool_messages_with_inputs(&[
            (
                "d0",
                "Read",
                json!({"file_path": "src/b.rs"}),
                json!(v1),
                false,
            ),
            (
                "d1",
                "Bash",
                json!({"command": "echo 1"}),
                json!(other),
                false,
            ),
            (
                "d2",
                "Bash",
                json!({"command": "echo 2"}),
                json!(other),
                false,
            ),
            (
                "d3",
                "Bash",
                json!({"command": "echo 3"}),
                json!(other),
                false,
            ),
        ]);
        mask_request(&ws, &mut before_reread, None, &default_opts(2)).unwrap();
        let stub_d0 = before_reread["messages"][2]["content"][0]["content"].clone();

        let mut after_reread = tool_messages_with_inputs(&[
            (
                "d0",
                "Read",
                json!({"file_path": "src/b.rs"}),
                json!(v1),
                false,
            ),
            (
                "d1",
                "Bash",
                json!({"command": "echo 1"}),
                json!(other),
                false,
            ),
            (
                "d2",
                "Bash",
                json!({"command": "echo 2"}),
                json!(other),
                false,
            ),
            (
                "d3",
                "Bash",
                json!({"command": "echo 3"}),
                json!(other),
                false,
            ),
            (
                "d4",
                "Read",
                json!({"file_path": "src/b.rs"}),
                json!(v2),
                false,
            ),
        ]);
        mask_request(&ws, &mut after_reread, None, &default_opts(2)).unwrap();
        assert_eq!(
            after_reread["messages"][2]["content"][0]["content"],
            stub_d0
        );
    }

    #[test]
    fn archive_fast_path_skips_rewrite_on_duplicate_and_fails_closed_on_corruption() {
        let (_dir, ws) = test_workspace();
        let payload = json!([
            {"type": "text", "text": "part one\n".repeat(120)},
            {"type": "text", "text": "part two\n".repeat(120)},
        ]);

        let id = archive(&ws, &payload).unwrap();
        assert_eq!(recover(&ws, &id).unwrap(), payload);

        let blob_path = ws.state.join("observations").join(format!("{id}.json"));
        let backdated = std::time::SystemTime::now() - std::time::Duration::from_secs(120);
        fs::File::options()
            .write(true)
            .open(&blob_path)
            .unwrap()
            .set_modified(backdated)
            .unwrap();
        let before = fs::symlink_metadata(&blob_path).unwrap();
        let before_mtime = before.modified().unwrap();

        // Archiving the identical payload again must skip rewriting the blob.
        let id_again = archive(&ws, &payload).unwrap();
        assert_eq!(id_again, id);
        let after = fs::symlink_metadata(&blob_path).unwrap();
        assert_eq!(after.modified().unwrap(), before_mtime);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(after.ino(), before.ino());
        }
        assert_eq!(recover(&ws, &id).unwrap(), payload);

        // Archiving a tool_use with the same payload also reuses the blob without rewriting.
        let call = ToolCall {
            id: "toolu_fast_1",
            tool: "Read",
            summary: "src/lib.rs",
            input: &json!({"file_path": "src/lib.rs"}),
        };
        assert!(archive_tool_use(&ws, &call, &payload, false).unwrap());
        let after_tu = fs::symlink_metadata(&blob_path).unwrap();
        assert_eq!(after_tu.modified().unwrap(), before_mtime);

        // Same-length tampering must fail closed.
        let mut raw = fs::read(&blob_path).unwrap();
        let idx = raw.iter().position(|&b| b == b'p').unwrap();
        raw[idx] = b'P';
        fs::write(&blob_path, &raw).unwrap();
        let err = archive(&ws, &payload).unwrap_err();
        assert!(err.to_string().contains("checksum mismatch"), "{err:#}");

        // Truncated/wrong-length corruption must also fail closed immediately.
        fs::write(&blob_path, b"\"short\"").unwrap();
        let err = archive(&ws, &payload).unwrap_err();
        assert!(err.to_string().contains("checksum mismatch"), "{err:#}");
    }

    #[test]
    fn mask_multipart_duplicates_and_superseded_results_stay_byte_exact_under_recall() {
        let (_dir, ws) = test_workspace();
        let part_a = "alpha line of build output\n".repeat(50);
        let part_b = "beta line of build output\n".repeat(50);
        let combined = format!("{part_a}{part_b}");
        let read_v1 = "fn old_version() -> i32 { 1 }\n".repeat(60);
        let read_v2 = "fn new_version() -> i32 { 2 }\n".repeat(60);
        let err_read = "Error: ENOENT: no such file or directory, open 'src/lib.rs'";

        let original = tool_messages_with_inputs(&[
            // Multi-part array whose concatenated text equals c3's plain string.
            (
                "c0",
                "Bash",
                json!({"command": "echo build"}),
                json!([
                    {"type": "text", "text": part_a},
                    {"type": "text", "text": part_b},
                ]),
                false,
            ),
            // Read of src/lib.rs superseded by c2 (and NOT broken by trailing error c4).
            (
                "c1",
                "Read",
                json!({"file_path": "src/lib.rs", "offset": 1, "limit": 20}),
                json!(read_v1),
                false,
            ),
            (
                "c2",
                "Read",
                json!({"file_path": "src/lib.rs"}),
                json!(read_v2),
                false,
            ),
            (
                "c3",
                "Bash",
                json!({"command": "echo build"}),
                json!(combined),
                false,
            ),
            // Non-supersedable error read on src/lib.rs must NOT supersede c2.
            (
                "c4",
                "Read",
                json!({"file_path": "src/lib.rs"}),
                json!(err_read),
                false,
            ),
        ]);

        // keep=6 puts every turn inside the keep window; only c0 (duplicate of c3)
        // and c1 (superseded by whole-file read c2) should retire.
        let mut masked = original.clone();
        let (changed, saved) = mask_request(&ws, &mut masked, None, &default_opts(6)).unwrap();
        assert_eq!(changed, 2);
        assert!(saved > 2_000, "saved={saved}");

        let s0 = &masked["messages"][2]["content"][0]["content"];
        let s1 = &masked["messages"][4]["content"][0]["content"];
        let s2 = &masked["messages"][6]["content"][0]["content"];
        let s3 = &masked["messages"][8]["content"][0]["content"];
        let s4 = &masked["messages"][10]["content"][0]["content"];

        let id0 = marker(s0).expect("multipart duplicate c0 retired");
        let id1 = marker(s1).expect("superseded ranged read c1 retired");
        assert_eq!(s2, &json!(read_v2), "c2 must stay verbatim after error c4");
        assert_eq!(s3, &json!(combined), "latest duplicate c3 stays verbatim");
        assert_eq!(s4, &json!(err_read));

        // Exact typed recall for both multi-part array and plain string.
        assert_eq!(
            recover(&ws, id0).unwrap(),
            original["messages"][2]["content"][0]["content"]
        );
        assert_eq!(recover(&ws, id1).unwrap(), json!(read_v1));

        // Re-masking is a no-op and --restore reproduces the exact original request.
        let mut remasked = masked.clone();
        assert_eq!(
            mask_request(&ws, &mut remasked, None, &default_opts(6))
                .unwrap()
                .0,
            0
        );
        assert_eq!(remasked, masked);

        let mut restored = masked.clone();
        let mut restore_opts = default_opts(6);
        restore_opts.restore = true;
        mask_request(&ws, &mut restored, None, &restore_opts).unwrap();
        assert_eq!(restored, original);
    }

    #[test]
    fn opencode_v2_non_string_and_error_variants_count_toward_keep_window_and_stay_protected() {
        let (_dir, ws) = test_workspace();
        let old_text = "old tool output line for keep window check\n".repeat(40);
        let recent_text = "recent tool output line for keep window check\n".repeat(40);
        let mut req = json!({
            "messages": [
                {
                    "role": "assistant",
                    "content": [
                        { "type": "tool-call", "id": "c1", "name": "read", "input": { "path": "a.rs" } },
                        { "type": "tool-call", "id": "c2", "name": "read", "input": { "path": "b.rs" } },
                        { "type": "tool-call", "id": "c3", "name": "custom", "input": {} },
                        { "type": "tool-call", "id": "c4", "name": "custom", "input": {} },
                    ]
                },
                {
                    "role": "tool",
                    "content": [
                        { "type": "tool-result", "id": "c1", "name": "read", "result": { "type": "text", "value": old_text } },
                        { "type": "tool-result", "id": "c2", "name": "read", "result": { "type": "text", "value": recent_text } },
                        { "type": "tool-result", "id": "c3", "name": "custom", "result": { "type": "json", "value": { "ok": true, "blob": "x".repeat(2000) } } },
                        { "type": "tool-result", "id": "c4", "name": "custom", "result": { "type": "error-text", "value": "e".repeat(2000) } },
                    ]
                }
            ]
        });

        let changed = mask_opencode(&ws, &mut req, Some("openai/gpt-5.5")).unwrap();
        assert_eq!(changed, 1);
        let retired = req["messages"][1]["content"][0]["result"]["value"]
            .as_str()
            .unwrap();
        assert!(retired.starts_with("[justless recall "), "{retired}");
        assert_eq!(
            req["messages"][1]["content"][1]["result"]["value"],
            recent_text
        );
        assert_eq!(
            req["messages"][1]["content"][2]["result"]["value"]["ok"],
            true
        );
        assert_eq!(
            req["messages"][1]["content"][3]["result"]["type"],
            "error-text"
        );
    }

    fn set_file_mtime(path: &std::path::Path, when: std::time::SystemTime) {
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(when)
            .unwrap();
    }

    fn observation_files(ws: &Workspace) -> Vec<(String, u64)> {
        let mut out = Vec::new();
        let Ok(listing) = fs::read_dir(ws.state.join("observations")) else {
            return out;
        };
        for entry in listing.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(id) = name.strip_suffix(".json").filter(|id| valid_id(id))
                && let Ok(meta) = fs::symlink_metadata(entry.path())
                && is_real_regular_file(&meta)
            {
                out.push((id.to_owned(), meta.len()));
            }
        }
        out.sort();
        out
    }

    fn tool_use_files(ws: &Workspace) -> Vec<(String, u64)> {
        let mut out = Vec::new();
        let Ok(listing) = fs::read_dir(ws.state.join("tool-uses")) else {
            return out;
        };
        for entry in listing.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.strip_suffix(".json").is_some_and(valid_id)
                && let Ok(meta) = fs::symlink_metadata(entry.path())
                && is_real_regular_file(&meta)
            {
                out.push((name, meta.len()));
            }
        }
        out.sort();
        out
    }

    #[test]
    fn observation_retention_prunes_oldest_within_budget_and_preserves_recent_and_non_json() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let ws = Workspace {
            state: root.join(".justless"),
            cwd: root.clone(),
            origin: root.clone(),
            root: root.clone(),
        };
        // Each JSON string payload below serializes to ~100 bytes; 36 fit inside
        // 3,700 bytes (> MIN_KEEP_OBSERVATIONS = 32), while 40 exceed it.
        fs::write(root.join(".justless.toml"), "max_archive_bytes = 3700\n").unwrap();

        let base_time = std::time::SystemTime::now() - std::time::Duration::from_secs(600);
        let mut records: Vec<(String, Value)> = Vec::new();
        for i in 0..40usize {
            let payload = json!(format!("obs-{i:03}-{}", "x".repeat(88)));
            let id = archive(&ws, &payload).unwrap();
            let blob = ws.state.join("observations").join(format!("{id}.json"));
            set_file_mtime(
                &blob,
                base_time + std::time::Duration::from_secs(i as u64 * 5),
            );
            records.push((id, payload));
        }

        // Plant non-observation files and a symlink inside `.justless/observations/`
        // to ensure pruning never deletes non-JSON/.gitignore files or follows symlinks.
        let obs_dir = ws.state.join("observations");
        fs::write(obs_dir.join(".gitignore"), "*\n").unwrap();
        fs::write(obs_dir.join("notes.txt"), "keep me").unwrap();
        fs::write(obs_dir.join("custom.json"), "{\"keep\":true}").unwrap();
        let outside = root.join("outside_target.txt");
        fs::write(&outside, "untouched").unwrap();
        let fake_sym_name = format!("{}.json", "a".repeat(64));
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, obs_dir.join(&fake_sym_name)).unwrap();

        // Archive one more entry (newest) to trigger retention with deterministic mtimes.
        let newest_payload = json!(format!("obs-newest-{}", "y".repeat(85)));
        let newest_id = archive(&ws, &newest_payload).unwrap();
        records.push((newest_id.clone(), newest_payload));

        let survivors = observation_files(&ws);
        let total_bytes: u64 = survivors.iter().map(|(_, len)| *len).sum();
        assert!(
            total_bytes <= 3700,
            "surviving bytes ({total_bytes}) must fit within max_archive_bytes (3700)"
        );
        assert!(
            survivors.len() >= MIN_KEEP_OBSERVATIONS,
            "at least {MIN_KEEP_OBSERVATIONS} observations must survive, got {}",
            survivors.len()
        );
        let survivor_ids: HashSet<&str> = survivors.iter().map(|(id, _)| id.as_str()).collect();
        // Oldest entries were pruned, newly archived ID and recent entries survived.
        assert!(!survivor_ids.contains(records[0].0.as_str()));
        assert!(!survivor_ids.contains(records[1].0.as_str()));
        assert!(survivor_ids.contains(newest_id.as_str()));
        for (id, expected) in records.iter().rev().take(MIN_KEEP_OBSERVATIONS) {
            assert!(survivor_ids.contains(id.as_str()), "missing recent {id}");
            assert_eq!(&recover(&ws, id).unwrap(), expected);
        }
        // Every surviving observation recovers byte-exact.
        let by_id: HashMap<&str, &Value> = records
            .iter()
            .map(|(id, value)| (id.as_str(), value))
            .collect();
        for (id, _) in &survivors {
            assert_eq!(&recover(&ws, id).unwrap(), by_id[id.as_str()]);
        }
        // Non-observation files and symlinks remain untouched.
        assert_eq!(
            fs::read_to_string(obs_dir.join(".gitignore")).unwrap(),
            "*\n"
        );
        assert_eq!(
            fs::read_to_string(obs_dir.join("notes.txt")).unwrap(),
            "keep me"
        );
        assert_eq!(
            fs::read_to_string(obs_dir.join("custom.json")).unwrap(),
            "{\"keep\":true}"
        );
        assert_eq!(fs::read_to_string(&outside).unwrap(), "untouched");
        #[cfg(unix)]
        assert!(
            fs::symlink_metadata(obs_dir.join(&fake_sym_name))
                .unwrap()
                .file_type()
                .is_symlink()
        );

        // Even when `max_archive_bytes` is smaller than 32 entries, retention keeps
        // the most recent `MIN_KEEP_OBSERVATIONS` (32) entries plus the newest ID.
        fs::write(root.join(".justless.toml"), "max_archive_bytes = 500\n").unwrap();
        let extra_payload = json!(format!("obs-extra-{}", "z".repeat(86)));
        let extra_id = archive(&ws, &extra_payload).unwrap();
        let after_tight = observation_files(&ws);
        assert_eq!(after_tight.len(), MIN_KEEP_OBSERVATIONS);
        assert_eq!(recover(&ws, &extra_id).unwrap(), extra_payload);
    }

    #[test]
    fn tool_use_retention_cleans_dangling_entries_and_bounds_tool_uses_size() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let ws = Workspace {
            state: root.join(".justless"),
            cwd: root.clone(),
            origin: root.clone(),
            root: root.clone(),
        };
        fs::write(root.join(".justless.toml"), "max_archive_bytes = 500\n").unwrap();

        let base_time = std::time::SystemTime::now() - std::time::Duration::from_secs(600);
        let mut archived: Vec<(String, String, Value)> = Vec::new();
        for i in 0..38usize {
            let tu_id = format!("toolu_ret_{i:03}");
            let payload = json!(format!("tool-output-{i:03}-{}", "q".repeat(120)));
            let call = ToolCall {
                id: &tu_id,
                tool: "Read",
                summary: "src/lib.rs",
                input: &json!({"file_path": "src/lib.rs", "index": i}),
            };
            assert!(archive_tool_use(&ws, &call, &payload, false).unwrap());
            let obs_id = source_digest(&serde_json::to_vec(&payload).unwrap());
            let when = base_time + std::time::Duration::from_secs(i as u64 * 5);
            set_file_mtime(
                &ws.state.join("observations").join(format!("{obs_id}.json")),
                when,
            );
            set_file_mtime(&tool_use_path(&ws, &tu_id), when);
            archived.push((tu_id, obs_id, payload));
        }

        // One final archive with current mtime triggers deterministic pruning.
        let latest_tu = "toolu_ret_latest";
        let latest_payload = json!(format!("tool-output-latest-{}", "w".repeat(120)));
        let latest_call = ToolCall {
            id: latest_tu,
            tool: "Read",
            summary: "src/main.rs",
            input: &json!({"file_path": "src/main.rs"}),
        };
        assert!(archive_tool_use(&ws, &latest_call, &latest_payload, false).unwrap());

        assert_eq!(observation_files(&ws).len(), MIN_KEEP_OBSERVATIONS);
        assert_eq!(tool_use_files(&ws).len(), MIN_KEEP_OBSERVATIONS);
        // No surviving `tool-use` points at a pruned observation.
        let listed = tool_uses(&ws).unwrap();
        assert_eq!(listed.len(), MIN_KEEP_OBSERVATIONS);
        assert!(listed.iter().any(|entry| entry.id == latest_tu));
        for entry in &listed {
            recover(&ws, &entry.observation).unwrap();
        }

        // Deduplicated tool-uses (all referencing the same small observation) still
        // get pruned cleanly when `.justless/tool-uses/` alone exceeds `max_archive_bytes`.
        let dir2 = tempfile::tempdir().unwrap();
        let root2 = dir2.path().canonicalize().unwrap();
        let ws2 = Workspace {
            state: root2.join(".justless"),
            cwd: root2.clone(),
            origin: root2.clone(),
            root: root2.clone(),
        };
        fs::write(root2.join(".justless.toml"), "max_archive_bytes = 512\n").unwrap();
        let shared = json!("ok");
        for i in 0..38usize {
            let tu_id = format!("toolu_dup_{i:03}");
            let call = ToolCall {
                id: &tu_id,
                tool: "Bash",
                summary: "echo ok",
                input: &json!({"command": format!("echo ok {i}")}),
            };
            assert!(archive_tool_use(&ws2, &call, &shared, false).unwrap());
            set_file_mtime(
                &tool_use_path(&ws2, &tu_id),
                base_time + std::time::Duration::from_secs(i as u64 * 5),
            );
        }
        let newest_dup = "toolu_dup_newest";
        let call = ToolCall {
            id: newest_dup,
            tool: "Bash",
            summary: "echo ok",
            input: &json!({"command": "echo newest"}),
        };
        assert!(archive_tool_use(&ws2, &call, &shared, false).unwrap());
        assert_eq!(observation_files(&ws2).len(), 1);
        assert_eq!(tool_use_files(&ws2).len(), MIN_KEEP_OBSERVATIONS);
        assert!(tool_uses(&ws2).unwrap().iter().any(|e| e.id == newest_dup));
    }

    #[test]
    fn observation_pruning_throttles_in_o1_under_large_budget_and_survives_bad_settings() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let ws = Workspace {
            state: root.join(".justless"),
            cwd: root.clone(),
            origin: root.clone(),
            root: root.clone(),
        };

        // First write initializes `.justless/observations-prune-state.json`.
        let v1 = json!("first payload");
        let id1 = archive(&ws, &v1).unwrap();
        let st1 = load_obs_prune_state(&ws).expect("prune state saved");
        assert_eq!(st1.writes_since_audit, 0);
        assert_eq!(
            st1.obs_upper_bytes,
            serde_json::to_vec(&v1).unwrap().len() as u64
        );

        // Next writes use the O(1) amortized counter without re-auditing.
        let v2 = json!("second payload");
        let id2 = archive(&ws, &v2).unwrap();
        let st2 = load_obs_prune_state(&ws).unwrap();
        assert_eq!(st2.writes_since_audit, 1);
        assert_eq!(
            st2.obs_upper_bytes,
            st1.obs_upper_bytes + serde_json::to_vec(&v2).unwrap().len() as u64
        );

        // Reaching `OBS_PRUNE_AUDIT_INTERVAL` forces a fresh exact audit and resets to 0.
        save_obs_prune_state(
            &ws,
            &ObsPruneState {
                obs_upper_bytes: st2.obs_upper_bytes,
                tool_use_upper_bytes: 0,
                writes_since_audit: OBS_PRUNE_AUDIT_INTERVAL,
                ..Default::default()
            },
        );
        let v3 = json!("third payload");
        let id3 = archive(&ws, &v3).unwrap();
        let st3 = load_obs_prune_state(&ws).unwrap();
        assert_eq!(st3.writes_since_audit, 0);
        assert_eq!(
            st3.obs_upper_bytes,
            st2.obs_upper_bytes + serde_json::to_vec(&v3).unwrap().len() as u64
        );

        // Broken `.justless.toml` never fails `archive()`; falls back cleanly.
        fs::write(
            root.join(".justless.toml"),
            "max_archive_bytes = \"oops\"\n",
        )
        .unwrap();
        let v4 = json!("survives invalid settings");
        let id4 = archive(&ws, &v4).unwrap();
        assert_eq!(recover(&ws, &id1).unwrap(), v1);
        assert_eq!(recover(&ws, &id2).unwrap(), v2);
        assert_eq!(recover(&ws, &id3).unwrap(), v3);
        assert_eq!(recover(&ws, &id4).unwrap(), v4);
    }

    fn whole_selection() -> Selection<'static> {
        Selection {
            from: 1,
            to: usize::MAX,
            grep: None,
            limit: 20,
        }
    }

    #[test]
    fn gemini_multi_turn_mask_and_restore_preserves_object_schema_and_exact_round_trip() {
        let (_dir, ws) = test_workspace();
        let out_a = "alpha log line from shell\n".repeat(90);
        let out_b = "beta result payload line\n".repeat(90);
        let out_c = "gamma output with exit code\n".repeat(90);
        let out_d = "delta file contents line\n".repeat(90);
        let out_e = "epsilon key with slash and tilde\n".repeat(90);
        let out_f = "zeta snake_case function_response\n".repeat(90);
        let recent = "latest output kept verbatim\n".repeat(90);
        // Longer than a bare `[justless recall <64-hex>]` stub so `--restore` and
        // re-masking must locate the marker rather than picking the longest string.
        let long_path = format!("/workspace/{}/target_module.rs", "nested_dir/".repeat(12));
        assert!(long_path.len() > 110);

        let original = json!({
            "systemInstruction": {"parts": [{"text": "be concise"}]},
            "contents": [
                {"role": "user", "parts": [{"text": "inspect repository"}]},
                {"role": "model", "parts": [
                    {"functionCall": {"id": "gc_1", "name": "run_shell_command", "args": {"command": "ls -la"}}},
                    {"functionCall": {"id": "gc_2", "name": "read_file", "args": {"path": "src/lib.rs"}}}
                ]},
                {"role": "user", "parts": [
                    {"functionResponse": {"id": "gc_1", "name": "run_shell_command", "response": {"output": out_a}}},
                    {"functionResponse": {"id": "gc_2", "name": "read_file", "response": {"result": out_b}}}
                ]},
                {"role": "model", "parts": [
                    {"functionCall": {"id": "gc_3", "name": "run_shell_command", "args": {"command": "cargo check"}}},
                    {"functionCall": {"id": "gc_4", "name": "read_file", "args": {"path": long_path}}}
                ]},
                {"role": "function", "parts": [
                    {"functionResponse": {"id": "gc_3", "name": "run_shell_command", "response": {"output": out_c, "exitCode": 0}}},
                    {"functionResponse": {"id": "gc_4", "name": "read_file", "response": {"content": out_d, "path": long_path}}}
                ]},
                {"role": "model", "parts": [
                    {"functionCall": {"id": "gc_5", "name": "custom_tool", "args": {}}},
                    {"function_call": {"id": "gc_6", "name": "snake_tool", "args": {}}},
                    {"functionCall": {"id": "gc_7", "name": "read_file", "args": {"path": "src/main.rs"}}}
                ]},
                {"role": "user", "parts": [
                    {"functionResponse": {"id": "gc_5", "name": "custom_tool", "response": {"file/output~1": out_e}}},
                    {"function_response": {"id": "gc_6", "name": "snake_tool", "response": {"output": out_f}}},
                    {"functionResponse": {"id": "gc_7", "name": "read_file", "response": {"output": recent}}}
                ]}
            ]
        });

        let mut masked = original.clone();
        let (changed, saved) = mask_request(&ws, &mut masked, None, &default_opts(1)).unwrap();
        assert_eq!(changed, 6);
        assert!(saved > 12_000, "saved={saved}");

        // Every functionResponse.response MUST remain a valid JSON object.
        let r1 = &masked["contents"][2]["parts"][0]["functionResponse"]["response"];
        let r2 = &masked["contents"][2]["parts"][1]["functionResponse"]["response"];
        let r3 = &masked["contents"][4]["parts"][0]["functionResponse"]["response"];
        let r4 = &masked["contents"][4]["parts"][1]["functionResponse"]["response"];
        let r5 = &masked["contents"][6]["parts"][0]["functionResponse"]["response"];
        let r6 = &masked["contents"][6]["parts"][1]["function_response"]["response"];
        let r7 = &masked["contents"][6]["parts"][2]["functionResponse"]["response"];
        for resp in [r1, r2, r3, r4, r5, r6, r7] {
            assert!(
                resp.is_object(),
                "Gemini response must stay an object: {resp}"
            );
        }

        let id1 = marker(&r1["output"]).expect("r1.output retired");
        let id2 = marker(&r2["result"]).expect("r2.result retired");
        let id3 = marker(&r3["output"]).expect("r3.output retired");
        let id4 = marker(&r4["content"]).expect("r4.content retired");
        let id5 = marker(&r5["file/output~1"]).expect("r5 escaped key retired");
        let id6 = marker(&r6["output"]).expect("r6 snake_case retired");
        assert_eq!(r3["exitCode"], json!(0), "sibling metadata preserved");
        assert_eq!(r4["path"], json!(long_path), "long sibling path preserved");
        assert_eq!(r7["output"], json!(recent), "newest result inside --keep");

        // Exact archive verification.
        assert_eq!(recover(&ws, id1).unwrap(), json!(out_a));
        assert_eq!(recover(&ws, id2).unwrap(), json!(out_b));
        assert_eq!(recover(&ws, id3).unwrap(), json!(out_c));
        assert_eq!(recover(&ws, id4).unwrap(), json!(out_d));
        assert_eq!(recover(&ws, id5).unwrap(), json!(out_e));
        assert_eq!(recover(&ws, id6).unwrap(), json!(out_f));

        // Idempotent when re-masked (even with long_path longer than the stub).
        let mut remasked = masked.clone();
        let (again, saved_again) =
            mask_request(&ws, &mut remasked, None, &default_opts(1)).unwrap();
        assert_eq!((again, saved_again), (0, 0));
        assert_eq!(remasked, masked);

        // Byte-exact restoration under `--restore`.
        let mut restored = masked.clone();
        let mut restore_opts = default_opts(1);
        restore_opts.restore = true;
        let (restored_count, restored_delta) =
            mask_request(&ws, &mut restored, None, &restore_opts).unwrap();
        assert_eq!(restored_count, 6);
        assert_eq!(restored_delta, -saved);
        assert_eq!(restored, original);
        assert_eq!(
            serde_json::to_vec(&restored).unwrap(),
            serde_json::to_vec(&original).unwrap()
        );
    }

    #[test]
    fn gemini_structured_object_response_masks_to_valid_object_and_restores_exact() {
        let (_dir, ws) = test_workspace();
        let rows: Vec<Value> = (0..60)
            .map(|i| json!({"id": i, "sku": format!("ITEM-{i:04}"), "qty": i * 2}))
            .collect();
        let structured = json!({"rows": rows, "meta": {"total": 500, "page": 1}});
        let nested_output = json!({"output": {"records": rows, "truncated": false}});
        let small_out_big_items = json!({"output": "ok", "items": rows});
        let split_streams = json!({
            "stdout": "stdout line\n".repeat(120),
            "stderr": "stderr line\n".repeat(120),
        });
        let dup_structured = json!({"matches": rows, "engine": "ripgrep"});

        let original = json!({
            "contents": [
                {"role": "model", "parts": [
                    {"functionCall": {"id": "s1", "name": "query_orders", "args": {}}},
                    {"functionCall": {"id": "s2", "name": "nested_tool", "args": {}}},
                    {"functionCall": {"id": "s3", "name": "list_items", "args": {}}},
                    {"functionCall": {"id": "s4", "name": "run_job", "args": {}}},
                    {"functionCall": {"id": "s5", "name": "search_repo", "args": {}}},
                    {"functionCall": {"id": "s6", "name": "search_repo", "args": {}}}
                ]},
                {"role": "user", "parts": [
                    {"functionResponse": {"id": "s1", "name": "query_orders", "response": structured}},
                    {"functionResponse": {"id": "s2", "name": "nested_tool", "response": nested_output}},
                    {"functionResponse": {"id": "s3", "name": "list_items", "response": small_out_big_items}},
                    {"functionResponse": {"id": "s4", "name": "run_job", "response": split_streams}},
                    {"functionResponse": {"id": "s5", "name": "search_repo", "response": dup_structured}},
                    {"functionResponse": {"id": "s6", "name": "search_repo", "response": dup_structured}}
                ]}
            ]
        });

        // keep=2 protects s5 and s6 by position, yet s5 is an earlier duplicate of s6
        // so s1..s5 all retire while s6 stays verbatim.
        let mut masked = original.clone();
        let (changed, saved) = mask_request(&ws, &mut masked, None, &default_opts(2)).unwrap();
        assert_eq!(changed, 5);
        assert!(saved > 10_000, "saved={saved}");

        let expected_originals = [
            &structured,
            &nested_output,
            &small_out_big_items,
            &split_streams,
            &dup_structured,
        ];
        for (idx, expected) in expected_originals.iter().enumerate() {
            let resp = &masked["contents"][1]["parts"][idx]["functionResponse"]["response"];
            let map = resp.as_object().expect("masked response must be an object");
            assert_eq!(
                map.len(),
                1,
                "wrapper should have single output key: {resp}"
            );
            let id = marker(map.get("output").expect("output key")).expect("recall marker");
            assert_eq!(&recover(&ws, id).unwrap(), *expected);
        }
        assert_eq!(
            masked["contents"][1]["parts"][5]["functionResponse"]["response"], dup_structured,
            "latest duplicate s6 must stay verbatim"
        );

        // Idempotent on re-mask.
        let mut remasked = masked.clone();
        assert_eq!(
            mask_request(&ws, &mut remasked, None, &default_opts(2))
                .unwrap()
                .0,
            0
        );
        assert_eq!(remasked, masked);

        // Exact byte-for-byte restoration for every structured shape (including `{"output": {...}}`).
        let mut restored = masked.clone();
        let mut restore_opts = default_opts(2);
        restore_opts.restore = true;
        let (restored_count, restored_delta) =
            mask_request(&ws, &mut restored, None, &restore_opts).unwrap();
        assert_eq!(restored_count, 5);
        assert_eq!(restored_delta, -saved);
        assert_eq!(restored, original);
        assert_eq!(
            serde_json::to_vec(&restored).unwrap(),
            serde_json::to_vec(&original).unwrap()
        );

        // Lone surrogate inside a nested structured object prevents retirement so encoding stays valid.
        let raw_with_surrogate = format!(
            r#"{{"contents":[{{"role":"user","parts":[{{"functionResponse":{{"name":"dump","response":{{"items":["{}cut \uD83D"]}}}}}}]}}]}}"#,
            "z".repeat(1500)
        );
        let (mut parsed_surr, surrogates) = decode_request(raw_with_surrogate.as_bytes()).unwrap();
        let (changed_surr, _) =
            mask_request(&ws, &mut parsed_surr, surrogates.as_ref(), &default_opts(0)).unwrap();
        assert_eq!(changed_surr, 0);
        let reencoded = encode_request(&parsed_surr, surrogates.as_ref()).unwrap();
        assert_eq!(String::from_utf8(reencoded).unwrap(), raw_with_surrogate);
    }

    #[test]
    fn gemini_unkeyed_fifo_pairing_supersedes_read_file_and_run_shell_command_and_duplicates() {
        let (_dir, ws) = test_workspace();
        let a_v1 = "pub fn alpha() -> usize { 1 }\n".repeat(90);
        let a_v2 = "pub fn alpha() -> usize { 2 }\n".repeat(90);
        let b_v1 = "pub fn beta() -> usize { 10 }\n".repeat(90);
        let fail_run = format!(
            "{}error[E0308]: mismatched types\n\
             [justless run-Gm01 · 1.2 KB of 8.0 KB shown · exit 101]\n",
            "   Compiling app v0.1.0\n".repeat(80)
        );
        let fail_run_2 = format!(
            "{}error[E0425]: cannot find value `y`\n\
             [justless run-Gm02 · 1.2 KB of 8.0 KB shown · exit 101]\n",
            "   Compiling app v0.1.0\n".repeat(80)
        );
        let pass_run = format!(
            "{}test result: ok. 12 passed; 0 failed\n\
             [justless run-Gm03 · 1.1 KB of 7.0 KB shown · exit 0]\n",
            "   Compiling app v0.1.0\n".repeat(80)
        );
        let dup_log = "repeated gemini command output line\n".repeat(80);

        // 1. Classic Gemini (no `id` on either side): parallel `read_file` calls pair FIFO by
        //    `name`; later `read_file` on same path via `absolute_path` supersedes only `a.rs`
        //    even inside `--keep 6`, and earlier duplicate retires too.
        let original = json!({
            "contents": [
                {"role": "model", "parts": [
                    {"functionCall": {"name": "read_file", "args": {"path": "src/a.rs"}}},
                    {"functionCall": {"name": "read_file", "args": {"path": "src/b.rs"}}}
                ]},
                {"role": "user", "parts": [
                    {"functionResponse": {"name": "read_file", "response": {"content": a_v1}}},
                    {"functionResponse": {"name": "read_file", "response": {"content": b_v1}}}
                ]},
                {"role": "model", "parts": [
                    {"functionCall": {"name": "run_shell_command", "args": {"command": "echo status"}}}
                ]},
                {"role": "user", "parts": [
                    {"functionResponse": {"name": "run_shell_command", "response": {"output": dup_log}}}
                ]},
                {"role": "model", "parts": [
                    {"functionCall": {"name": "read_file", "args": {"absolute_path": "./src//a.rs"}}},
                    {"functionCall": {"name": "run_shell_command", "args": {"command": "echo status"}}}
                ]},
                {"role": "user", "parts": [
                    {"functionResponse": {"name": "read_file", "response": {"content": a_v2}}},
                    {"functionResponse": {"name": "run_shell_command", "response": {"output": dup_log}}}
                ]}
            ]
        });

        let mut masked = original.clone();
        let (changed, saved) = mask_request(&ws, &mut masked, None, &default_opts(6)).unwrap();
        assert_eq!(changed, 2);
        assert!(saved > 4_000, "saved={saved}");

        let stub_a = masked["contents"][1]["parts"][0]["functionResponse"]["response"]["content"]
            .as_str()
            .unwrap();
        assert!(
            stub_a.starts_with(PREFIX) && stub_a.contains(" · superseded Read src/a.rs]"),
            "unexpected superseded stub: {stub_a}"
        );
        assert_eq!(
            masked["contents"][1]["parts"][1]["functionResponse"]["response"]["content"],
            json!(b_v1),
            "different file b.rs must stay verbatim"
        );
        let stub_dup = &masked["contents"][3]["parts"][0]["functionResponse"]["response"]["output"];
        assert!(marker(stub_dup).is_some(), "earlier duplicate must retire");
        assert_eq!(
            masked["contents"][5]["parts"][0]["functionResponse"]["response"]["content"],
            json!(a_v2),
            "latest read of a.rs stays verbatim"
        );
        assert_eq!(
            masked["contents"][5]["parts"][1]["functionResponse"]["response"]["output"],
            json!(dup_log),
            "latest duplicate stays verbatim"
        );

        let mut restored = masked.clone();
        let mut restore_opts = default_opts(6);
        restore_opts.restore = true;
        mask_request(&ws, &mut restored, None, &restore_opts).unwrap();
        assert_eq!(restored, original);

        // 2. Real Gemini CLI shape (`functionCall` has no `id`, `functionResponse` has `id`):
        //    failing `run_shell_command` followed by passing one supersedes the failing run,
        //    while two failing runs (`exitCode: 1` then `exitCode: 2`) do not supersede.
        let mut two_fails = json!({
            "contents": [
                {"role": "model", "parts": [
                    {"functionCall": {"name": "run_shell_command", "args": {"command": "cargo test", "dir_path": "crates/app"}}}
                ]},
                {"role": "user", "parts": [
                    {"functionResponse": {"id": "run_shell_command-1001", "name": "run_shell_command", "response": {"output": fail_run, "exitCode": 1}}}
                ]},
                {"role": "model", "parts": [
                    {"functionCall": {"name": "run_shell_command", "args": {"command": "cargo test", "dir_path": "./crates/app/"}}}
                ]},
                {"role": "user", "parts": [
                    {"functionResponse": {"id": "run_shell_command-1002", "name": "run_shell_command", "response": {"output": fail_run_2, "exitCode": 2}}}
                ]}
            ]
        });
        assert_eq!(
            mask_request(&ws, &mut two_fails, None, &default_opts(5))
                .unwrap()
                .0,
            0,
            "a later nonzero-exit run must not supersede an earlier failing run"
        );

        let mut fail_then_pass = two_fails.clone();
        fail_then_pass["contents"].as_array_mut().unwrap().extend([
            json!({"role": "model", "parts": [
                {"functionCall": {"name": "run_shell_command", "args": {"command": "cargo   test", "dir_path": "crates/app"}}}
            ]}),
            json!({"role": "user", "parts": [
                {"functionResponse": {"id": "run_shell_command-1003", "name": "run_shell_command", "response": {"output": pass_run, "exitCode": 0}}}
            ]}),
        ]);
        let fail_then_pass_orig = fail_then_pass.clone();
        let (changed, _) = mask_request(&ws, &mut fail_then_pass, None, &default_opts(5)).unwrap();
        assert_eq!(changed, 2);
        let s0 =
            fail_then_pass["contents"][1]["parts"][0]["functionResponse"]["response"]["output"]
                .as_str()
                .unwrap();
        assert!(
            s0.contains(" · superseded run-Gm01 · exit 101 · error[E0308]"),
            "{s0}"
        );
        assert_eq!(
            fail_then_pass["contents"][1]["parts"][0]["functionResponse"]["response"]["exitCode"],
            json!(1)
        );
        assert_eq!(
            fail_then_pass["contents"][5]["parts"][0]["functionResponse"]["response"]["output"],
            json!(pass_run)
        );
        let mut restored_run = fail_then_pass.clone();
        mask_request(&ws, &mut restored_run, None, &restore_opts).unwrap();
        assert_eq!(restored_run, fail_then_pass_orig);

        // 3. Explicit IDs pair accurately even when functionResponses arrive out of order.
        let mut out_of_order = json!({
            "contents": [
                {"role": "model", "parts": [
                    {"functionCall": {"id": "id_a", "name": "read_file", "args": {"path": "src/a.rs"}}},
                    {"functionCall": {"id": "id_b", "name": "read_file", "args": {"path": "src/b.rs"}}}
                ]},
                {"role": "user", "parts": [
                    {"functionResponse": {"id": "id_b", "name": "read_file", "response": {"output": b_v1}}},
                    {"functionResponse": {"id": "id_a", "name": "read_file", "response": {"output": a_v1}}}
                ]},
                {"role": "model", "parts": [
                    {"functionCall": {"id": "id_a2", "name": "read_file", "args": {"path": "src/a.rs"}}}
                ]},
                {"role": "user", "parts": [
                    {"functionResponse": {"id": "id_a2", "name": "read_file", "response": {"output": a_v2}}}
                ]}
            ]
        });
        let (changed, _) = mask_request(&ws, &mut out_of_order, None, &default_opts(5)).unwrap();
        assert_eq!(changed, 1);
        assert_eq!(
            out_of_order["contents"][1]["parts"][0]["functionResponse"]["response"]["output"],
            json!(b_v1),
            "id_b (b.rs) must not be superseded"
        );
        let retired_a =
            out_of_order["contents"][1]["parts"][1]["functionResponse"]["response"]["output"]
                .as_str()
                .unwrap();
        assert!(
            retired_a.contains(" · superseded Read src/a.rs]"),
            "{retired_a}"
        );
    }

    #[test]
    fn gemini_errors_pins_keep_tool_trigger_bytes_multimodal_and_reasoning_safety() {
        let (_dir, ws) = test_workspace();
        let big = "payload line for gemini guard checks\n".repeat(80);
        let err_msg = "fatal: permission denied reading file\n".repeat(60);

        let req = json!({
            "contents": [
                {"role": "model", "parts": [
                    {"functionCall": {"id": "cc_id", "name": "cached_read", "args": {}}},
                    {"functionCall": {"id": "e1", "name": "read_file", "args": {"path": "secret.key"}}},
                    {"functionCall": {"id": "e2", "name": "api_call", "args": {}}},
                    {"functionCall": {"id": "e3", "name": "run_shell_command", "args": {"command": "false"}}},
                    {"functionCall": {"id": "e4", "name": "run_shell_command", "args": {"command": "false"}}},
                    {"functionCall": {"id": "ok_null_err", "name": "run_shell_command", "args": {"command": "echo ok"}}},
                    {"functionCall": {"id": "pinned_id", "name": "read_file", "args": {"path": "keep.rs"}}},
                    {"functionCall": {"id": "kept_tool_id", "name": "search_file_content", "args": {"pattern": "foo"}}},
                    {"functionCall": {"id": "img_id", "name": "screenshot", "args": {}}}
                ]},
                {"role": "user", "parts": [
                    {"functionResponse": {"id": "cc_id", "name": "cached_read", "response": {"output": big, "cache_control": {"type": "ephemeral"}}}},
                    {"functionResponse": {"id": "e1", "name": "read_file", "response": {"error": err_msg}}},
                    {"functionResponse": {"id": "e2", "name": "api_call", "response": {"error": {"code": 500, "detail": big}}}},
                    {"functionResponse": {"id": "e3", "name": "run_shell_command", "isError": true, "response": {"output": big}}},
                    {"functionResponse": {"id": "e4", "name": "run_shell_command", "response": {"output": big, "is_error": true}}},
                    {"functionResponse": {"id": "ok_null_err", "name": "run_shell_command", "response": {"output": big, "error": null}}},
                    {"functionResponse": {"id": "pinned_id", "name": "read_file", "response": {"output": big}}},
                    {"functionResponse": {"id": "kept_tool_id", "name": "search_file_content", "response": {"output": big}}},
                    {"functionResponse": {"id": "img_id", "name": "screenshot", "response": {"mimeType": "image/png", "data": big}}}
                ]}
            ]
        });

        // With --pin pinned_id and --keep-tool search_file_content and keep=0, ONLY ok_null_err retires!
        let mut masked = req.clone();
        let opts = MaskOptions {
            keep: 0,
            minimum: 1024,
            trigger: 0,
            restore: false,
            pins: vec!["pinned_id"],
            keep_tools: vec!["search_file_content"],
        };
        let (changed, _) = mask_request(&ws, &mut masked, None, &opts).unwrap();
        assert_eq!(changed, 1);
        for protected_idx in [0, 1, 2, 3, 4, 6, 7, 8] {
            assert_eq!(
                masked["contents"][1]["parts"][protected_idx],
                req["contents"][1]["parts"][protected_idx],
                "part {protected_idx} must stay untouched"
            );
        }
        let retired = &masked["contents"][1]["parts"][5]["functionResponse"]["response"];
        assert!(marker(&retired["output"]).is_some());
        assert_eq!(retired["error"], Value::Null);

        // --trigger-bytes gates retirement when eligible bytes are below threshold.
        let mut triggered = req.clone();
        let high_trigger = MaskOptions {
            keep: 0,
            minimum: 1024,
            trigger: 100_000,
            restore: false,
            pins: Vec::new(),
            keep_tools: Vec::new(),
        };
        assert_eq!(
            mask_request(&ws, &mut triggered, None, &high_trigger)
                .unwrap()
                .0,
            0
        );
        assert_eq!(triggered, req);

        // Gemini reasoning safety in `held()` / `reasoning_present()`:
        let plain_gemini = json!({
            "contents": [
                {"role": "model", "parts": [{"text": "calling tool"}, {"thought": false, "text": "x"}, {"thoughtSignature": "", "functionCall": {"name": "a", "args": {}}}]}
            ]
        });
        assert_eq!(held(&plain_gemini, None), None);

        let thought_part = json!({
            "contents": [
                {"role": "model", "parts": [{"thought": true, "text": "reasoning step"}]}
            ]
        });
        assert_eq!(held(&thought_part, None), Some("reasoning-present"));
        assert_eq!(held(&thought_part, Some("gemini-2.5-pro")), None);

        let thought_sig = json!({
            "contents": [
                {"role": "model", "parts": [{"thoughtSignature": "sig_01", "functionCall": {"name": "read_file", "args": {}}}]}
            ]
        });
        assert_eq!(held(&thought_sig, None), Some("reasoning-present"));
        assert_eq!(held(&thought_sig, Some("gemini-2.5-flash")), None);
        assert_eq!(
            held(&thought_sig, Some("claude-opus-5-5")),
            Some("preserved-thinking")
        );

        let thought_sig_snake = json!({
            "model": "gemini-2.5-pro",
            "contents": [
                {"role": "model", "parts": [{"thought_signature": "sig_02", "function_call": {"name": "read_file", "args": {}}}]}
            ]
        });
        assert_eq!(held(&thought_sig_snake, None), None);

        // Plain Gemini contents without tool calls succeed with 0 changes; missing payload errors cleanly.
        let mut plain_chat = json!({"contents": [{"role": "user", "parts": [{"text": "hi"}]}]});
        assert_eq!(
            mask_request(&ws, &mut plain_chat, None, &default_opts(1)).unwrap(),
            (0, 0)
        );
        let err = mask_request(&ws, &mut json!({}), None, &default_opts(1)).unwrap_err();
        assert!(
            err.to_string()
                .contains("expected a request with messages, input, or contents"),
            "{err:#}"
        );
    }

    #[test]
    fn gemini_recall_recovers_archived_string_and_object_observations_verbatim() {
        let (_dir, ws) = test_workspace();
        // A string that happens to contain JSON text must still recall and restore as a string!
        let json_as_string = format!(
            "{{\"note\":\"literal json string\",\"padding\":\"{}\"}}\nline2\nneedle line 3\n",
            "x".repeat(1200)
        );
        let structured_obj = json!({
            "rows": (0..40).map(|i| json!({"id": i, "label": format!("row-{i}")})).collect::<Vec<_>>(),
            "total": 40
        });
        let blocks_val = json!([
            {"type": "text", "text": "block one\n".repeat(80)},
            {"type": "text", "text": "block two\n".repeat(80)}
        ]);

        let original = json!({
            "contents": [
                {"role": "user", "parts": [
                    {"functionResponse": {"id": "r_str", "name": "fetch", "response": {"output": json_as_string}}},
                    {"functionResponse": {"id": "r_obj", "name": "query", "response": structured_obj}},
                    {"functionResponse": {"id": "r_blk", "name": "mcp_read", "response": {"content": blocks_val}}}
                ]}
            ]
        });

        let mut masked = original.clone();
        let (changed, _) = mask_request(&ws, &mut masked, None, &default_opts(0)).unwrap();
        assert_eq!(changed, 3);

        // 1. String containing JSON recalls as exact text, supports --grep / --from..--to, and --json.
        let str_id =
            marker(&masked["contents"][0]["parts"][0]["functionResponse"]["response"]["output"])
                .expect("string marker");
        let str_val = recover(&ws, str_id).unwrap();
        assert!(str_val.is_string());
        let mut buf = Vec::new();
        write_recalled_value(&str_val, false, &whole_selection(), &mut buf).unwrap();
        assert_eq!(String::from_utf8(buf).unwrap(), json_as_string);

        let mut grep_buf = Vec::new();
        let grep_sel = Selection {
            from: 1,
            to: usize::MAX,
            grep: Some("needle"),
            limit: 10,
        };
        write_recalled_value(&str_val, false, &grep_sel, &mut grep_buf).unwrap();
        assert_eq!(String::from_utf8(grep_buf).unwrap(), "3: needle line 3\n");

        // 2. Structured object recalls verbatim JSON in both default and --json mode, and rejects --grep.
        let obj_id =
            marker(&masked["contents"][0]["parts"][1]["functionResponse"]["response"]["output"])
                .expect("object marker");
        let obj_val = recover(&ws, obj_id).unwrap();
        assert_eq!(obj_val, structured_obj);
        for as_json in [false, true] {
            let mut obj_buf = Vec::new();
            write_recalled_value(&obj_val, as_json, &whole_selection(), &mut obj_buf).unwrap();
            assert_eq!(
                serde_json::from_slice::<Value>(&obj_buf).unwrap(),
                structured_obj
            );
        }
        assert!(write_recalled_value(&obj_val, false, &grep_sel, &mut Vec::new()).is_err());

        // 3. Text-block array inside response.content recalls concatenated plain text and exact JSON.
        let blk_id =
            marker(&masked["contents"][0]["parts"][2]["functionResponse"]["response"]["content"])
                .expect("blocks marker");
        let blk_val = recover(&ws, blk_id).unwrap();
        let mut blk_buf = Vec::new();
        write_recalled_value(&blk_val, false, &whole_selection(), &mut blk_buf).unwrap();
        assert_eq!(
            String::from_utf8(blk_buf).unwrap(),
            format!("{}{}", "block one\n".repeat(80), "block two\n".repeat(80))
        );
        let mut blk_json_buf = Vec::new();
        write_recalled_value(&blk_val, true, &whole_selection(), &mut blk_json_buf).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&blk_json_buf).unwrap(),
            blocks_val
        );

        // Full restore reproduces all three shapes (string-containing-JSON, structured object, text blocks) byte-exact.
        let mut restored = masked.clone();
        let mut restore_opts = default_opts(0);
        restore_opts.restore = true;
        mask_request(&ws, &mut restored, None, &restore_opts).unwrap();
        assert_eq!(restored, original);
    }

    #[test]
    fn cache_control_prefix_boundary_protects_cached_prefix_and_allows_restore() {
        let (_dir, ws) = test_workspace();
        let b1 = "turn one build log\n".repeat(90);
        let b2 = "turn two build log\n".repeat(90);
        let b3 = "turn three build log\n".repeat(90);
        let b4 = "turn four build log\n".repeat(90);

        // Anthropic Messages: `cache_control` on system and messages[0] leaves later
        // tool results eligible, while `cache_control` on messages[4] protects both
        // messages[2] (before breakpoint) and messages[4] (at breakpoint), leaving
        // messages[6] (strictly after breakpoint) eligible to retire!
        let original = json!({
            "model": "claude-sonnet-4-6",
            "system": [{"type": "text", "text": "system", "cache_control": {"type": "ephemeral"}}],
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": "start", "cache_control": {"type": "ephemeral"}}]},
                {"role": "assistant", "content": [{"type": "tool_use", "id": "c1", "name": "Bash", "input": {"command": "echo 1"}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "c1", "content": b1}]},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "checking", "signature": "sig_t1"},
                    {"type": "redacted_thinking", "data": "opaque_blob"},
                    {"type": "tool_use", "id": "c2", "name": "Bash", "input": {"command": "echo 2"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "c2", "content": b2, "cache_control": {"type": "ephemeral"}}
                ]},
                {"role": "assistant", "content": [{"type": "tool_use", "id": "c3", "name": "Bash", "input": {"command": "echo 3"}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "c3", "content": b3}]},
                {"role": "assistant", "content": [{"type": "tool_use", "id": "c4", "name": "Bash", "input": {"command": "echo 4"}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "c4", "content": b4}]}
            ]
        });

        let mut masked = original.clone();
        let (changed, _) = mask_request(&ws, &mut masked, None, &default_opts(1)).unwrap();
        assert_eq!(changed, 1);
        // Cached prefix (c1 and c2) and thinking/redacted_thinking blocks stay byte-exact!
        assert_eq!(masked["messages"][2], original["messages"][2]);
        assert_eq!(masked["messages"][3], original["messages"][3]);
        assert_eq!(masked["messages"][4], original["messages"][4]);
        // Strictly after the cache_control breakpoint, c3 retires while c4 stays in keep=1.
        assert!(marker(&masked["messages"][6]["content"][0]["content"]).is_some());
        assert_eq!(masked["messages"][8], original["messages"][8]);

        // Same-message sibling cache_control protects blocks at/before it and allows blocks after it.
        let same_msg = json!({
            "model": "claude-sonnet-4-6",
            "messages": [
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "m1", "content": b1},
                    {"type": "text", "text": "checkpoint", "cache_control": {"type": "ephemeral"}},
                    {"type": "tool_result", "tool_use_id": "m2", "content": b2}
                ]}
            ]
        });
        let mut masked_same = same_msg.clone();
        let (changed, _) = mask_request(&ws, &mut masked_same, None, &default_opts(0)).unwrap();
        assert_eq!(changed, 1);
        assert_eq!(
            masked_same["messages"][0]["content"][0]["content"],
            json!(b1)
        );
        assert!(marker(&masked_same["messages"][0]["content"][2]["content"]).is_some());

        // Even if a cache_control breakpoint later slides onto a message AFTER an
        // already-retired stub, `--restore` still expands the retired stub verbatim.
        let mut slid = masked.clone();
        slid["messages"][8]["content"][0]["cache_control"] = json!({"type": "ephemeral"});
        let mut restore_opts = default_opts(1);
        restore_opts.restore = true;
        let (restored_n, _) = mask_request(&ws, &mut slid, None, &restore_opts).unwrap();
        assert_eq!(restored_n, 1);
        assert_eq!(slid["messages"][6]["content"][0]["content"], json!(b3));
    }

    #[test]
    fn mixed_media_multipart_and_reasoning_blocks_survive_across_all_four_wire_formats() {
        let (_dir, ws) = test_workspace();
        let big = "verifiable wire payload line\n".repeat(90);

        // 1. Anthropic mixed [text, image] + normal text round-trip.
        let anth = json!({
            "model": "claude-sonnet-4-6",
            "messages": [
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "step", "signature": "s1"},
                    {"type": "redacted_thinking", "data": "abc"},
                    {"type": "tool_use", "id": "a1", "name": "Read", "input": {}},
                    {"type": "tool_use", "id": "a2", "name": "Read", "input": {}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "a1", "content": [
                        {"type": "text", "text": big},
                        {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "iVBOR"}}
                    ]},
                    {"type": "tool_result", "tool_use_id": "a2", "content": [{"type": "text", "text": big}]}
                ]}
            ]
        });
        let mut anth_m = anth.clone();
        assert_eq!(
            mask_request(&ws, &mut anth_m, None, &default_opts(0))
                .unwrap()
                .0,
            1
        );
        assert_eq!(anth_m["messages"][0], anth["messages"][0]);
        assert_eq!(
            anth_m["messages"][1]["content"][0],
            anth["messages"][1]["content"][0]
        );
        assert!(marker(&anth_m["messages"][1]["content"][1]["content"]).is_some());
        let mut restore_opts = default_opts(0);
        restore_opts.restore = true;
        mask_request(&ws, &mut anth_m, None, &restore_opts).unwrap();
        assert_eq!(
            serde_json::to_vec(&anth_m).unwrap(),
            serde_json::to_vec(&anth).unwrap()
        );

        // 2. OpenAI Chat Completions mixed [text, image_url] + plain text round-trip.
        let chat = json!({
            "model": "gpt-5.5",
            "messages": [
                {"role": "assistant", "tool_calls": [
                    {"id": "o1", "function": {"name": "view", "arguments": "{}"}},
                    {"id": "o2", "function": {"name": "bash", "arguments": "{}"}}
                ]},
                {"role": "tool", "tool_call_id": "o1", "content": [
                    {"type": "text", "text": big},
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAA"}}
                ]},
                {"role": "tool", "tool_call_id": "o2", "content": big}
            ]
        });
        let mut chat_m = chat.clone();
        assert_eq!(
            mask_request(&ws, &mut chat_m, None, &default_opts(0))
                .unwrap()
                .0,
            1
        );
        assert_eq!(chat_m["messages"][1], chat["messages"][1]);
        assert!(marker(&chat_m["messages"][2]["content"]).is_some());
        mask_request(&ws, &mut chat_m, None, &restore_opts).unwrap();
        assert_eq!(
            serde_json::to_vec(&chat_m).unwrap(),
            serde_json::to_vec(&chat).unwrap()
        );

        // 3. OpenAI Responses mixed [input_text, input_image] + input_text round-trip.
        let resp = json!({
            "model": "gpt-5.5",
            "input": [
                {"type": "function_call", "call_id": "r1", "name": "view", "arguments": "{}"},
                {"type": "function_call", "call_id": "r2", "name": "bash", "arguments": "{}"},
                {"type": "function_call_output", "call_id": "r1", "output": [
                    {"type": "input_text", "text": big},
                    {"type": "input_image", "image_url": "data:image/png;base64,AAA"}
                ]},
                {"type": "function_call_output", "call_id": "r2", "output": [{"type": "input_text", "text": big}]}
            ]
        });
        let mut resp_m = resp.clone();
        assert_eq!(
            mask_request(&ws, &mut resp_m, None, &default_opts(0))
                .unwrap()
                .0,
            1
        );
        assert_eq!(resp_m["input"][2], resp["input"][2]);
        assert!(marker(&resp_m["input"][3]["output"]).is_some());
        mask_request(&ws, &mut resp_m, None, &restore_opts).unwrap();
        assert_eq!(
            serde_json::to_vec(&resp_m).unwrap(),
            serde_json::to_vec(&resp).unwrap()
        );

        // 4. Gemini nested inlineData/fileData + fr.parts media + thought/thoughtSignature preservation.
        let gem = json!({
            "model": "gemini-2.5-pro",
            "contents": [
                {"role": "model", "parts": [
                    {"thought": true, "text": "planning"},
                    {"thoughtSignature": "sig_abc", "functionCall": {"id": "g1", "name": "snap", "args": {}}},
                    {"functionCall": {"id": "g2", "name": "attach", "args": {}}},
                    {"functionCall": {"id": "g3", "name": "parts_media", "args": {}}},
                    {"functionCall": {"id": "g4", "name": "read_file", "args": {"path": "a.rs"}}}
                ]},
                {"role": "user", "parts": [
                    {"functionResponse": {"id": "g1", "name": "snap", "response": {"nested": {"inlineData": {"mimeType": "image/png", "data": big}}}}},
                    {"functionResponse": {"id": "g2", "name": "attach", "response": {"nested": {"fileData": {"fileUri": "gs://bucket/doc.pdf", "note": big}}}}},
                    {"functionResponse": {"id": "g3", "name": "parts_media", "response": {"output": big}, "parts": [{"inlineData": {"mimeType": "image/jpeg", "data": "AA=="}}]}},
                    {"functionResponse": {"id": "g4", "name": "read_file", "response": {"output": big}}}
                ]}
            ]
        });
        assert_eq!(held(&gem, None), None);
        let mut gem_m = gem.clone();
        assert_eq!(
            mask_request(&ws, &mut gem_m, None, &default_opts(0))
                .unwrap()
                .0,
            1
        );
        assert_eq!(gem_m["contents"][0], gem["contents"][0]);
        for protected_part in [0, 1, 2] {
            assert_eq!(
                gem_m["contents"][1]["parts"][protected_part],
                gem["contents"][1]["parts"][protected_part],
                "media part {protected_part} must stay untouched"
            );
        }
        assert!(
            marker(&gem_m["contents"][1]["parts"][3]["functionResponse"]["response"]["output"])
                .is_some()
        );
        mask_request(&ws, &mut gem_m, None, &restore_opts).unwrap();
        assert_eq!(
            serde_json::to_vec(&gem_m).unwrap(),
            serde_json::to_vec(&gem).unwrap()
        );
    }

    #[test]
    fn recover_rejects_missing_non_utf8_corrupt_oversized_and_symlinked_archives_cleanly() {
        let (_dir, ws) = test_workspace();
        ws.prepare_state().unwrap();
        let obs_dir = ws.state.join("observations");
        fs::create_dir_all(&obs_dir).unwrap();

        // 1. Invalid ID reports clear message.
        let err = recover(&ws, "not-a-hex-id").unwrap_err();
        assert!(
            err.to_string().contains("invalid observation ID"),
            "{err:#}"
        );

        // 2. Missing valid 64-hex ID reports clear actionable message with recall --list hint.
        let missing_id = "0".repeat(64);
        let err = recover(&ws, &missing_id).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("no archived observation"), "{msg}");
        assert!(msg.contains("recall --list"), "{msg}");

        // 3. Non-UTF8 / corrupt JSON whose SHA-256 even matches the filename fails closed cleanly.
        let bad_bytes: &[u8] = &[
            0xff, 0xfe, b'{', b'n', b'o', b't', b'-', b'j', b's', b'o', b'n',
        ];
        let bad_id = source_digest(bad_bytes);
        fs::write(obs_dir.join(format!("{bad_id}.json")), bad_bytes).unwrap();
        let err = recover(&ws, &bad_id).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("corrupt archived observation"), "{msg}");

        // 4. Oversized observation fails closed without unbounded allocation.
        let big_val = json!("a".repeat(2048));
        let big_id = archive(&ws, &big_val).unwrap();
        let err = recover_with_cap(&ws, &big_id, 512).unwrap_err();
        assert!(err.to_string().contains("exceeds maximum size"), "{err:#}");
        assert_eq!(recover_with_cap(&ws, &big_id, 4096).unwrap(), big_val);

        // 5. Symlinked observation file fails closed.
        #[cfg(unix)]
        {
            let outside = ws.root.join("outside.json");
            let data = b"\"outside\"";
            let sym_id = source_digest(data);
            fs::write(&outside, data).unwrap();
            std::os::unix::fs::symlink(&outside, obs_dir.join(format!("{sym_id}.json"))).unwrap();
            assert!(recover(&ws, &sym_id).is_err());
        }
    }

    #[test]
    fn recall_selection_and_tool_use_guards_validate_ranges_errors_and_multiformat_cache_control() {
        let (_dir, ws) = test_workspace();
        let recall_cmd = || {
            commands()
                .into_iter()
                .find(|c| c.get_name() == "recall")
                .unwrap()
        };

        // 1. `--from`/`--to` range validation and exact CRLF/UTF-8 slicing.
        for bad_args in [
            &["recall", "id1", "--from", "0"][..],
            &["recall", "id1", "--to", "0"][..],
            &["recall", "id1", "--from", "5", "--to", "2"][..],
            &["recall", "id1", "--from", "abc"][..],
        ] {
            let matches = recall_cmd().try_get_matches_from(bad_args).unwrap();
            assert!(
                Selection::of(&matches).is_err(),
                "expected range error for {bad_args:?}"
            );
        }
        let matches = recall_cmd()
            .try_get_matches_from(["recall", "id1", "--from", "2", "--to", "3"])
            .unwrap();
        let sel = Selection::of(&matches).unwrap();
        let mut sliced = Vec::new();
        sel.write(&mut sliced, "line1\nline2 🦀\r\nline3\nline4\n".as_bytes())
            .unwrap();
        assert_eq!(sliced, "line2 🦀\r\nline3\n".as_bytes());

        // 2. Invalid recall ID prints actionable hint.
        let bad_matches = recall_cmd()
            .try_get_matches_from(["recall", "../bad id"])
            .unwrap();
        let err = recall(&ws, &bad_matches, &whole_selection()).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("invalid ID"), "{msg}");
        assert!(msg.contains("recall --list"), "{msg}");

        // 3. Oversized / symlinked tool_use metadata fails closed cleanly.
        ws.prepare_state().unwrap();
        fs::create_dir_all(ws.state.join("tool-uses")).unwrap();
        let huge_id = "toolu_huge_meta";
        fs::write(
            tool_use_path(&ws, huge_id),
            vec![b' '; (MAX_TOOL_USE_META_BYTES + 16) as usize],
        )
        .unwrap();
        let err = recall_tool_use(&ws, huge_id, false, &whole_selection()).unwrap_err();
        assert!(err.to_string().contains("exceeds maximum size"), "{err:#}");
        #[cfg(unix)]
        {
            let outside = ws.root.join("outside_tu.json");
            fs::write(&outside, "{}").unwrap();
            let sym_id = "toolu_sym_meta";
            std::os::unix::fs::symlink(&outside, tool_use_path(&ws, sym_id)).unwrap();
            assert!(recall_tool_use(&ws, sym_id, false, &whole_selection()).is_err());
        }

        // 4. `cache_control` prefix boundary across OpenAI Chat, Responses, and OpenCode v2.
        let big = "cached prefix test payload line\n".repeat(90);
        let mut chat = json!({
            "model": "gpt-5.5",
            "messages": [
                {"role": "tool", "tool_call_id": "t1", "content": big},
                {"role": "tool", "tool_call_id": "t2", "content": big, "cache_control": {"type": "ephemeral"}},
                {"role": "tool", "tool_call_id": "t3", "content": big}
            ]
        });
        assert_eq!(
            mask_request(&ws, &mut chat, None, &default_opts(0))
                .unwrap()
                .0,
            1
        );
        assert_eq!(chat["messages"][0]["content"], json!(big));
        assert_eq!(chat["messages"][1]["content"], json!(big));
        assert!(marker(&chat["messages"][2]["content"]).is_some());

        let mut responses = json!({
            "model": "gpt-5.5",
            "input": [
                {"type": "function_call_output", "call_id": "r1", "output": big},
                {"type": "function_call_output", "call_id": "r2", "output": big, "cache_control": {"type": "ephemeral"}},
                {"type": "function_call_output", "call_id": "r3", "output": big}
            ]
        });
        assert_eq!(
            mask_request(&ws, &mut responses, None, &default_opts(0))
                .unwrap()
                .0,
            1
        );
        assert_eq!(responses["input"][0]["output"], json!(big));
        assert_eq!(responses["input"][1]["output"], json!(big));
        assert!(marker(&responses["input"][2]["output"]).is_some());

        let mut oc_v2 = json!({
            "messages": [
                {"role": "tool", "content": [
                    {"type": "tool-result", "id": "v1", "name": "read", "result": {"type": "text", "value": big}},
                    {"type": "tool-result", "id": "v2", "name": "read", "providerOptions": {"anthropic": {"cacheControl": {"type": "ephemeral"}}}, "result": {"type": "text", "value": big}},
                    {"type": "tool-result", "id": "v3", "name": "read", "result": {"type": "content", "value": [{"type": "text", "text": big, "extra": true}]}},
                    {"type": "tool-result", "id": "v4", "name": "read", "result": {"type": "text", "value": big}}
                ]}
            ]
        });
        assert_eq!(
            mask_request(&ws, &mut oc_v2, None, &default_opts(0))
                .unwrap()
                .0,
            1
        );
        assert_eq!(
            oc_v2["messages"][0]["content"][0]["result"]["value"],
            json!(big)
        );
        assert_eq!(
            oc_v2["messages"][0]["content"][1]["result"]["value"],
            json!(big)
        );
        assert_eq!(
            oc_v2["messages"][0]["content"][2]["result"]["value"][0]["text"],
            json!(big)
        );
        assert!(marker(&oc_v2["messages"][0]["content"][3]["result"]["value"]).is_some());
    }

    #[test]
    fn corrupt_or_partial_observations_skip_with_warning_during_list_and_pruning() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let ws = Workspace {
            state: root.join(".justless"),
            cwd: root.clone(),
            origin: root.clone(),
            root: root.clone(),
        };
        fs::write(root.join(".justless.toml"), "max_archive_bytes = 3600\n").unwrap();

        // Archive healthy tool-use entries plus observations.
        let healthy_payload = json!(format!("healthy-output-{}", "h".repeat(120)));
        let healthy_call = ToolCall {
            id: "toolu_healthy_1",
            tool: "Read",
            summary: "src/lib.rs",
            input: &json!({"path": "src/lib.rs"}),
        };
        assert!(archive_tool_use(&ws, &healthy_call, &healthy_payload, false).unwrap());

        let broken_ref_payload = json!(format!("broken-ref-output-{}", "b".repeat(120)));
        let broken_ref_call = ToolCall {
            id: "toolu_broken_ref",
            tool: "Bash",
            summary: "cargo test",
            input: &json!({"command": "cargo test"}),
        };
        assert!(archive_tool_use(&ws, &broken_ref_call, &broken_ref_payload, false).unwrap());
        let broken_obs_id = source_digest(&serde_json::to_vec(&broken_ref_payload).unwrap());
        // Simulate a partially written / truncated observation file on disk.
        let obs_dir = ws.state.join("observations");
        fs::write(obs_dir.join(format!("{broken_obs_id}.json")), b"{\"partial").unwrap();

        // Plant a 0-byte observation file, a checksum-mismatched file, and a corrupt tool-use file.
        let empty_id = "1".repeat(64);
        let mismatch_id = "2".repeat(64);
        fs::write(obs_dir.join(format!("{empty_id}.json")), b"").unwrap();
        fs::write(
            obs_dir.join(format!("{mismatch_id}.json")),
            b"\"valid json but wrong sha256\"",
        )
        .unwrap();
        let corrupt_tu_name = format!("{}.json", "3".repeat(64));
        fs::write(ws.state.join("tool-uses").join(&corrupt_tu_name), b"{trunc").unwrap();

        // 1. `recall --list` (`list_tool_uses_to`) must NOT abort: it skips corrupt entries,
        //    emits warnings to stderr, and prints every healthy entry cleanly!
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        list_tool_uses_to(&ws, None, 20, &mut stdout, &mut stderr).unwrap();
        let out_str = String::from_utf8(stdout).unwrap();
        let err_str = String::from_utf8(stderr).unwrap();
        assert!(out_str.contains("toolu_healthy_1"), "{out_str}");
        assert!(!out_str.contains("toolu_broken_ref"), "{out_str}");
        assert!(out_str.contains("1 archived tool results"), "{out_str}");
        assert!(err_str.contains("toolu_broken_ref"), "{err_str}");
        assert!(err_str.contains(&empty_id), "{err_str}");
        assert!(err_str.contains(&mismatch_id), "{err_str}");
        assert!(err_str.contains(&corrupt_tu_name), "{err_str}");

        // 2. Pruning must NOT abort on corrupt/partial observation or tool-use files,
        //    must warn cleanly, and must preserve at least MIN_KEEP_OBSERVATIONS healthy entries!
        let base_time = std::time::SystemTime::now() - std::time::Duration::from_secs(600);
        let mut healthy_ids = Vec::new();
        for i in 0..36usize {
            let payload = json!(format!("prune-healthy-{i:03}-{}", "p".repeat(88)));
            let id = archive(&ws, &payload).unwrap();
            set_file_mtime(
                &obs_dir.join(format!("{id}.json")),
                base_time + std::time::Duration::from_secs(i as u64 * 5),
            );
            healthy_ids.push((id, payload));
        }
        let mut prune_warn = Vec::new();
        let keep_obs = HashSet::new();
        let (_, removed) = prune_observations_dir_with_warn(&ws, 500, &keep_obs, &mut prune_warn);
        let prune_warn_str = String::from_utf8(prune_warn).unwrap();
        assert!(
            prune_warn_str.contains(&broken_obs_id)
                && prune_warn_str.contains(&empty_id)
                && prune_warn_str.contains(&mismatch_id),
            "expected warnings for corrupt observations during pruning:\n{prune_warn_str}"
        );
        // Corrupt files did not displace healthy entries below MIN_KEEP_OBSERVATIONS.
        let surviving_healthy = healthy_ids
            .iter()
            .filter(|(id, _)| !removed.contains(id) && recover(&ws, id).is_ok())
            .count();
        assert!(
            surviving_healthy >= MIN_KEEP_OBSERVATIONS - 1,
            "expected >= {} healthy observations preserved, got {surviving_healthy}",
            MIN_KEEP_OBSERVATIONS - 1
        );

        let mut tu_warn = Vec::new();
        let _ = prune_tool_uses_dir_with_warn(&ws, 500, None, &removed, &mut tu_warn);
        let tu_warn_str = String::from_utf8(tu_warn).unwrap();
        assert!(
            tu_warn_str.contains(&corrupt_tu_name),
            "expected warning for corrupt tool-use index:\n{tu_warn_str}"
        );
    }

    #[test]
    fn large_gemini_function_response_arrays_and_openai_responses_round_trip_byte_exact() {
        let (_dir, ws) = test_workspace();

        // 1. Large Gemini `functionResponse` array turn (20 responses in one `parts` array,
        //    mixing large JSON arrays, nested objects, text blocks, and cache_control) round-trips
        //    byte-exact through `encode_request` / `decode_request` / `mask` / `mask --restore`.
        let mut fc_parts = Vec::new();
        let mut fr_parts = Vec::new();
        for i in 0..20usize {
            let id = format!("gem_arr_{i:02}");
            fc_parts.push(json!({
                "functionCall": {"id": id, "name": "query_batch", "args": {"batch": i}}
            }));
            let response = match i % 4 {
                0 => {
                    let rows: Vec<Value> = (0..60)
                        .map(|r| {
                            json!({
                                "idx": r,
                                "batch": i,
                                "label": format!("row-{i}-{r} 🦀\r\nline"),
                                "tags": ["a", "b", "c"],
                            })
                        })
                        .collect();
                    json!({"items": rows, "total": 60})
                }
                1 => {
                    let output_arr: Vec<Value> = (0..50)
                        .map(|r| json!({"id": r, "val": format!("entry-{i}-{r}")}))
                        .collect();
                    json!({"output": output_arr})
                }
                2 => json!({
                    "content": [
                        {"type": "text", "text": format!("chunk A {i}\n").repeat(60)},
                        {"type": "text", "text": format!("chunk B {i}\n").repeat(60)}
                    ]
                }),
                _ => json!({
                    "output": format!("plain large gemini line {i} — café\r\n").repeat(80),
                    "exitCode": 0
                }),
            };
            fr_parts.push(json!({
                "functionResponse": {"id": id, "name": "query_batch", "response": response}
            }));
        }
        let gemini_original = json!({
            "model": "gemini-2.5-pro",
            "contents": [
                {"role": "model", "parts": fc_parts},
                {"role": "user", "parts": fr_parts}
            ]
        });
        let gemini_bytes = serde_json::to_vec(&gemini_original).unwrap();

        let (mut gemini_masked, gem_surr) = decode_request(&gemini_bytes).unwrap();
        let (changed, saved) =
            mask_request(&ws, &mut gemini_masked, gem_surr.as_ref(), &default_opts(3)).unwrap();
        assert_eq!(changed, 17);
        assert!(saved > 40_000, "saved={saved}");
        let masked_wire = encode_request(&gemini_masked, gem_surr.as_ref()).unwrap();
        assert!(masked_wire.len() < gemini_bytes.len());

        // Even if a cache_control breakpoint later lands on a retired Gemini part,
        // `--restore` still reproduces the exact original bytes!
        let (mut gemini_restored, gem_surr2) = decode_request(&masked_wire).unwrap();
        gemini_restored["contents"][1]["parts"][0]["cache_control"] = json!({"type": "ephemeral"});
        let mut restore_opts = default_opts(3);
        restore_opts.restore = true;
        let (restored_n, _) =
            mask_request(&ws, &mut gemini_restored, gem_surr2.as_ref(), &restore_opts).unwrap();
        assert_eq!(restored_n, 17);
        gemini_restored["contents"][1]["parts"][0]
            .as_object_mut()
            .unwrap()
            .remove("cache_control");
        let restored_wire = encode_request(&gemini_restored, gem_surr2.as_ref()).unwrap();
        assert_eq!(restored_wire, gemini_bytes);

        // 2. Large OpenAI Responses `function_call_output` (string, multi-part `input_text`,
        //    `output_text`, embedded JSON, CRLF/UTF-8, superseded call, incomplete status)
        //    round-trips byte-exact through `mask` -> `mask --restore`.
        let big_utf8 = format!(
            "{{\"nested\":\"json\",\"emoji\":\"🦀\"}}\r\n{}",
            "response line with unicode café & tabs\t123\r\n".repeat(200)
        );
        let big_parts = json!([
            {"type": "input_text", "text": "part-1 payload\r\n".repeat(120)},
            {"type": "input_text", "text": "part-2 payload 🦀\n".repeat(120)},
            {"type": "input_text", "text": "part-3 payload\n".repeat(120)}
        ]);
        let big_out_text = json!([
            {"type": "output_text", "text": "out-part-1\n".repeat(150)},
            {"type": "output_text", "text": "out-part-2\n".repeat(150)}
        ]);
        let incomplete_out = "partial incomplete tool output\n".repeat(120);
        let latest_read = "latest read of src/lib.rs\n".repeat(120);

        let responses_original = json!({
            "model": "gpt-5.5",
            "input": [
                {"type": "function_call", "call_id": "fc_1", "name": "read_file", "arguments": "{\"path\":\"src/lib.rs\"}"},
                {"type": "function_call_output", "call_id": "fc_1", "output": big_utf8},
                {"type": "function_call", "call_id": "fc_2", "name": "run_command", "arguments": "{\"command\":\"cargo check\"}"},
                {"type": "function_call_output", "call_id": "fc_2", "output": big_parts},
                {"type": "function_call", "call_id": "fc_3", "name": "run_command", "arguments": "{\"command\":\"cargo clippy\"}"},
                {"type": "function_call_output", "call_id": "fc_3", "output": big_out_text},
                {"type": "function_call", "call_id": "fc_4", "name": "run_command", "arguments": "{\"command\":\"long\"}"},
                {"type": "function_call_output", "call_id": "fc_4", "status": "incomplete", "output": incomplete_out},
                {"type": "function_call", "call_id": "fc_5", "name": "read_file", "arguments": "{\"path\":\"src/lib.rs\"}"},
                {"type": "function_call_output", "call_id": "fc_5", "output": latest_read}
            ]
        });
        let responses_bytes = serde_json::to_vec(&responses_original).unwrap();

        let (mut resp_masked, resp_surr) = decode_request(&responses_bytes).unwrap();
        let (resp_changed, resp_saved) =
            mask_request(&ws, &mut resp_masked, resp_surr.as_ref(), &default_opts(1)).unwrap();
        // fc_1, fc_2, fc_3 retire; fc_4 stays (status == "incomplete"), fc_5 stays (keep=1).
        assert_eq!(resp_changed, 3);
        assert!(resp_saved > 15_000, "resp_saved={resp_saved}");
        assert_eq!(resp_masked["input"][7]["output"], json!(incomplete_out));
        assert_eq!(resp_masked["input"][9]["output"], json!(latest_read));

        let resp_masked_wire = encode_request(&resp_masked, resp_surr.as_ref()).unwrap();
        let (mut resp_restored, resp_surr2) = decode_request(&resp_masked_wire).unwrap();
        let (resp_restored_n, resp_delta) =
            mask_request(&ws, &mut resp_restored, resp_surr2.as_ref(), &restore_opts).unwrap();
        assert_eq!(resp_restored_n, 3);
        assert_eq!(resp_delta, -resp_saved);
        let resp_restored_wire = encode_request(&resp_restored, resp_surr2.as_ref()).unwrap();
        assert_eq!(resp_restored_wire, responses_bytes);
    }

    #[test]
    fn reasoning_and_thought_blocks_stay_byte_identical_through_mask_and_restore() {
        let (_dir, ws) = test_workspace();
        let out_old = "turn one verbose command output\n".repeat(120);
        let out_mid = "turn two verbose command output\n".repeat(120);
        let out_new = "turn three latest command output\n".repeat(120);
        let mut restore_opts = default_opts(1);
        restore_opts.restore = true;

        // 1. Anthropic Messages: `thinking` (with signature) + `redacted_thinking` blocks
        //    both before AND after retired `tool_result` blocks remain byte-identical through
        //    `mask` and `restore`, while model-less and preserved-thinking models hold back.
        let anth_original = json!({
            "model": "claude-sonnet-4-6",
            "messages": [
                {"role": "user", "content": "audit the workspace"},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "Step 1: run cargo audit first.", "signature": "ErUBCkYIBBgCIkA_sig_turn_1"},
                    {"type": "redacted_thinking", "data": "Cm0K_opaque_redacted_blob_turn_1=="},
                    {"type": "tool_use", "id": "tu_1", "name": "Bash", "input": {"command": "cargo audit"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "tu_1", "content": out_old}
                ]},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "Step 2: check deny policy.", "signature": "ErUBCkYIBBgCIkA_sig_turn_2"},
                    {"type": "redacted_thinking", "data": "Cm0K_opaque_redacted_blob_turn_2=="},
                    {"type": "tool_use", "id": "tu_2", "name": "Bash", "input": {"command": "cargo deny check"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "tu_2", "content": out_new}
                ]}
            ]
        });
        assert_eq!(held(&anth_original, None), None);
        assert_eq!(
            held(&anth_original, Some("claude-opus-5-5")),
            Some("preserved-thinking")
        );
        let mut anth_modelless = anth_original.clone();
        anth_modelless.as_object_mut().unwrap().remove("model");
        assert_eq!(held(&anth_modelless, None), Some("reasoning-present"));

        let anth_bytes = serde_json::to_vec(&anth_original).unwrap();
        let (mut anth_masked, _) = decode_request(&anth_bytes).unwrap();
        let (anth_changed, _) =
            mask_request(&ws, &mut anth_masked, None, &default_opts(1)).unwrap();
        assert_eq!(anth_changed, 1);
        assert!(marker(&anth_masked["messages"][2]["content"][0]["content"]).is_some());
        // Both thinking/redacted_thinking turns stay byte-identical.
        assert_eq!(
            serde_json::to_vec(&anth_masked["messages"][1]).unwrap(),
            serde_json::to_vec(&anth_original["messages"][1]).unwrap()
        );
        assert_eq!(
            serde_json::to_vec(&anth_masked["messages"][3]).unwrap(),
            serde_json::to_vec(&anth_original["messages"][3]).unwrap()
        );
        let anth_masked_wire = encode_request(&anth_masked, None).unwrap();
        let (mut anth_restored, _) = decode_request(&anth_masked_wire).unwrap();
        mask_request(&ws, &mut anth_restored, None, &restore_opts).unwrap();
        assert_eq!(encode_request(&anth_restored, None).unwrap(), anth_bytes);

        // 2. OpenAI Responses: `reasoning` items (with `id`, `status`, `summary`,
        //    `encrypted_content`) before & after retired `function_call_output` stay
        //    byte-identical through `mask` + `restore`, and hold back when model is absent.
        let resp_original = json!({
            "model": "gpt-5.5",
            "input": [
                {"type": "reasoning", "id": "rs_turn_1", "status": "completed", "summary": [{"type": "summary_text", "text": "Checking kubectl events"}], "encrypted_content": "gAAAAAB_enc_turn_1=="},
                {"type": "function_call", "call_id": "fc_1", "name": "shell", "arguments": "{\"command\":\"kubectl events -A\"}"},
                {"type": "function_call_output", "call_id": "fc_1", "output": out_old},
                {"type": "reasoning", "id": "rs_turn_2", "status": "completed", "summary": [{"type": "summary_text", "text": "Checking helm status"}], "encrypted_content": "gAAAAAB_enc_turn_2=="},
                {"type": "function_call", "call_id": "fc_2", "name": "shell", "arguments": "{\"command\":\"helm status web\"}"},
                {"type": "function_call_output", "call_id": "fc_2", "output": out_new}
            ]
        });
        assert_eq!(held(&resp_original, None), None);
        let mut resp_modelless = resp_original.clone();
        resp_modelless.as_object_mut().unwrap().remove("model");
        assert_eq!(held(&resp_modelless, None), Some("reasoning-present"));

        let resp_bytes = serde_json::to_vec(&resp_original).unwrap();
        let (mut resp_masked, _) = decode_request(&resp_bytes).unwrap();
        let (resp_changed, _) =
            mask_request(&ws, &mut resp_masked, None, &default_opts(1)).unwrap();
        assert_eq!(resp_changed, 1);
        assert!(marker(&resp_masked["input"][2]["output"]).is_some());
        assert_eq!(
            serde_json::to_vec(&resp_masked["input"][0]).unwrap(),
            serde_json::to_vec(&resp_original["input"][0]).unwrap()
        );
        assert_eq!(
            serde_json::to_vec(&resp_masked["input"][3]).unwrap(),
            serde_json::to_vec(&resp_original["input"][3]).unwrap()
        );
        let resp_masked_wire = encode_request(&resp_masked, None).unwrap();
        let (mut resp_restored, _) = decode_request(&resp_masked_wire).unwrap();
        mask_request(&ws, &mut resp_restored, None, &restore_opts).unwrap();
        assert_eq!(encode_request(&resp_restored, None).unwrap(), resp_bytes);

        // 3. Gemini GenerateContent: `thought: true`, `thoughtSignature` (camelCase),
        //    `thought_signature` (snake_case), signed `functionResponse` parts, AND user
        //    payload objects that merely happen to contain a `"signature"` key!
        let gem_original = json!({
            "model": "gemini-2.5-pro",
            "contents": [
                {"role": "model", "parts": [
                    {"thought": true, "text": "Plan step 1: inspect function and logs."},
                    {"thoughtSignature": "gem_sig_camel_01==", "functionCall": {"id": "g_1", "name": "inspect_fn", "args": {"name": "foo"}}},
                    {"thought_signature": "gem_sig_snake_02==", "functionCall": {"id": "g_signed", "name": "signed_tool", "args": {}}},
                    {"functionCall": {"id": "g_2", "name": "read_file", "args": {"path": "src/lib.rs"}}}
                ]},
                {"role": "user", "parts": [
                    // Normal payload containing a user-data "signature" key MUST still be eligible to retire.
                    {"functionResponse": {"id": "g_1", "name": "inspect_fn", "response": {"signature": "pub fn foo() -> usize", "body": out_old}}},
                    // A functionResponse part carrying a provider thoughtSignature MUST stay protected.
                    {"thoughtSignature": "gem_resp_sig_03==", "functionResponse": {"id": "g_signed", "name": "signed_tool", "response": {"output": out_mid}}},
                    {"functionResponse": {"id": "g_2", "name": "read_file", "response": {"output": out_new}}}
                ]}
            ]
        });
        assert_eq!(held(&gem_original, None), None);
        let mut gem_modelless = gem_original.clone();
        gem_modelless.as_object_mut().unwrap().remove("model");
        assert_eq!(held(&gem_modelless, None), Some("reasoning-present"));

        let gem_bytes = serde_json::to_vec(&gem_original).unwrap();
        let (mut gem_masked, _) = decode_request(&gem_bytes).unwrap();
        let (gem_changed, _) = mask_request(&ws, &mut gem_masked, None, &default_opts(1)).unwrap();
        assert_eq!(gem_changed, 1);
        // g_1's dominant `body` field retired while `signature` stayed; g_signed stayed untouched!
        assert!(
            marker(&gem_masked["contents"][1]["parts"][0]["functionResponse"]["response"]["body"])
                .is_some()
        );
        assert_eq!(
            gem_masked["contents"][1]["parts"][0]["functionResponse"]["response"]["signature"],
            json!("pub fn foo() -> usize")
        );
        assert_eq!(
            serde_json::to_vec(&gem_masked["contents"][0]).unwrap(),
            serde_json::to_vec(&gem_original["contents"][0]).unwrap()
        );
        assert_eq!(
            serde_json::to_vec(&gem_masked["contents"][1]["parts"][1]).unwrap(),
            serde_json::to_vec(&gem_original["contents"][1]["parts"][1]).unwrap()
        );
        let gem_masked_wire = encode_request(&gem_masked, None).unwrap();
        let (mut gem_restored, _) = decode_request(&gem_masked_wire).unwrap();
        mask_request(&ws, &mut gem_restored, None, &restore_opts).unwrap();
        assert_eq!(encode_request(&gem_restored, None).unwrap(), gem_bytes);

        // 4. OpenCode v1 parity: sibling `reasoning` parts stay byte-identical and any tool
        //    part carrying `providerOptions` reasoning metadata stays protected.
        let mut oc_original = json!({
            "model": "claude-sonnet-4-6",
            "messages": [
                {
                    "info": {"role": "assistant"},
                    "parts": [
                        {"type": "reasoning", "text": "Internal reasoning", "providerOptions": {"anthropic": {"signature": "oc_sig_1"}}},
                        {"type": "tool", "callID": "oc_1", "tool": "bash", "state": {"status": "completed", "output": out_old}},
                        {"type": "tool", "callID": "oc_prot", "tool": "bash", "providerOptions": {"google": {"thoughtSignature": "oc_ts_2"}}, "state": {"status": "completed", "output": out_mid}},
                        {"type": "tool", "callID": "oc_2", "tool": "bash", "state": {"status": "completed", "output": out_new}}
                    ]
                }
            ]
        });
        let oc_bytes = serde_json::to_vec(&oc_original).unwrap();
        let (oc_changed, _) = mask_request(&ws, &mut oc_original, None, &default_opts(1)).unwrap();
        assert_eq!(oc_changed, 1);
        assert!(marker(&oc_original["messages"][0]["parts"][1]["state"]["output"]).is_some());
        assert_eq!(
            oc_original["messages"][0]["parts"][2]["state"]["output"],
            json!(out_mid)
        );
        mask_request(&ws, &mut oc_original, None, &restore_opts).unwrap();
        assert_eq!(serde_json::to_vec(&oc_original).unwrap(), oc_bytes);
    }

    #[test]
    fn gemini_cache_control_prefix_boundary_protects_earlier_contents_and_parts_and_allows_restore()
    {
        let (_dir, ws) = test_workspace();
        let big = |tag: &str| format!("gemini prefix payload {tag}\n").repeat(80);
        let (b0, b1, b2, b3, b4) = (big("c0"), big("c1"), big("c2"), big("c3"), big("c4"));

        // 1. Part-level `cache_control` in `contents[2]` protects every earlier content
        //    (`contents[0]`, `contents[1]`) AND every part `j <= last_cc_part` in `contents[2]`,
        //    while allowing parts after `last_cc_part` (`c3`) and later contents (`c4`) to retire.
        let req = json!({
            "model": "gemini-2.5-pro",
            "contents": [
                {"role": "user", "parts": [{"text": "start", "cache_control": {"type": "ephemeral"}}]},
                {"role": "user", "parts": [
                    {"functionResponse": {"id": "c0", "name": "read_file", "response": {"output": b0}}}
                ]},
                {"role": "user", "parts": [
                    {"functionResponse": {"id": "c1", "name": "read_file", "response": {"output": b1}}},
                    {"functionResponse": {"id": "c2", "name": "read_file", "response": {"output": b2}}, "cache_control": {"type": "ephemeral"}},
                    {"functionResponse": {"id": "c3", "name": "read_file", "response": {"output": b3}}}
                ]},
                {"role": "user", "parts": [
                    {"functionResponse": {"id": "c4", "name": "read_file", "response": {"output": b4}}}
                ]}
            ]
        });

        let mut masked = req.clone();
        let (changed, _) = mask_request(&ws, &mut masked, None, &default_opts(1)).unwrap();
        assert_eq!(changed, 1);
        assert_eq!(
            masked["contents"][1]["parts"][0]["functionResponse"]["response"]["output"],
            json!(b0),
            "earlier content before cache_control breakpoint must stay untouched"
        );
        assert_eq!(
            masked["contents"][2]["parts"][0]["functionResponse"]["response"]["output"],
            json!(b1),
            "part before same-content cache_control breakpoint must stay untouched"
        );
        assert_eq!(
            masked["contents"][2]["parts"][1]["functionResponse"]["response"]["output"],
            json!(b2),
            "part carrying cache_control must stay untouched"
        );
        assert!(
            marker(&masked["contents"][2]["parts"][2]["functionResponse"]["response"]["output"])
                .is_some(),
            "part strictly after cache_control in same content must retire"
        );
        assert_eq!(
            masked["contents"][3]["parts"][0]["functionResponse"]["response"]["output"],
            json!(b4),
            "newest keep=1 response stays unretired"
        );

        // 2. Direct `cache_control` on `contents[2]` protects ALL parts of `contents[2]`
        //    and all earlier contents, while allowing `contents[3]` to retire under keep=0.
        let direct_req = json!({
            "model": "gemini-2.5-pro",
            "contents": [
                {"role": "user", "parts": [
                    {"functionResponse": {"id": "d0", "name": "read_file", "response": {"output": b0}}}
                ]},
                {"role": "user", "cache_control": {"type": "ephemeral"}, "parts": [
                    {"functionResponse": {"id": "d1", "name": "read_file", "response": {"output": b1}}},
                    {"functionResponse": {"id": "d2", "name": "read_file", "response": {"output": b2}}}
                ]},
                {"role": "user", "parts": [
                    {"functionResponse": {"id": "d3", "name": "read_file", "response": {"output": b3}}}
                ]}
            ]
        });
        let mut direct_masked = direct_req.clone();
        let (direct_changed, _) =
            mask_request(&ws, &mut direct_masked, None, &default_opts(0)).unwrap();
        assert_eq!(direct_changed, 1);
        assert_eq!(direct_masked["contents"][0], direct_req["contents"][0]);
        assert_eq!(direct_masked["contents"][1], direct_req["contents"][1]);
        assert!(
            marker(
                &direct_masked["contents"][2]["parts"][0]["functionResponse"]["response"]["output"]
            )
            .is_some()
        );

        // 3. Even when a later `cache_control` lands past an already-retired placeholder,
        //    `--restore` still reproduces the exact original payload.
        let mut slid = masked.clone();
        slid["contents"][3]["cache_control"] = json!({"type": "ephemeral"});
        let mut restore_opts = default_opts(1);
        restore_opts.restore = true;
        let (restored_n, _) = mask_request(&ws, &mut slid, None, &restore_opts).unwrap();
        assert_eq!(restored_n, 1);
        assert_eq!(
            slid["contents"][2]["parts"][2]["functionResponse"]["response"]["output"],
            json!(b3)
        );
    }

    #[test]
    fn observations_oversized_min_keep_floor_uses_cooldown_without_o_n2_rescan_or_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let ws = Workspace {
            state: root.join(".justless"),
            cwd: root.clone(),
            origin: root.clone(),
            root: root.clone(),
        };
        // Budget >= FAST_PRUNE_MIN_BYTES (2 MiB) so the amortized path is active,
        // while 32 files of ~100 KiB (~3.2 MiB) exceed it at the MIN_KEEP_OBSERVATIONS floor.
        fs::write(root.join(".justless.toml"), "max_archive_bytes = 2097152\n").unwrap();
        ws.prepare_state().unwrap();
        let obs_dir = ws.state.join("observations");
        let tu_dir = ws.state.join("tool-uses");
        fs::create_dir_all(&obs_dir).unwrap();
        fs::create_dir_all(&tu_dir).unwrap();

        // Plant corrupt observation and tool-use files alongside healthy ones; hot-path
        // pruning must never panic, abort, or block on them.
        fs::write(obs_dir.join(format!("{}.json", "a".repeat(64))), b"").unwrap();
        fs::write(
            obs_dir.join(format!("{}.json", "b".repeat(64))),
            b"{\"corrupt",
        )
        .unwrap();
        fs::write(tu_dir.join(format!("{}.json", "c".repeat(64))), b"{bad").unwrap();

        let started = std::time::Instant::now();
        let mut ids = Vec::new();
        let mut saw_floor_cooldown_advance = false;
        for i in 0..MIN_KEEP_OBSERVATIONS {
            let payload = json!(format!("oversized-obs-{i:03}-{}", "x".repeat(100 * 1024)));
            let id = archive(&ws, &payload).unwrap();
            ids.push(id);
            let st = load_obs_prune_state(&ws).expect("prune state saved");
            if st.obs_at_floor && st.writes_since_audit > 0 {
                saw_floor_cooldown_advance = true;
            }
        }
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "32 oversized observation writes took too long ({elapsed:?})"
        );
        assert!(
            saw_floor_cooldown_advance,
            "expected floor cooldown to keep writes_since_audit advancing without rescanning every write"
        );
        let st_32 = load_obs_prune_state(&ws).unwrap();
        assert!(st_32.obs_at_floor);
        assert!(
            st_32.writes_since_audit > 0,
            "write #32 must hit the O(1) floor cooldown instead of resetting to 0"
        );
        for id in &ids {
            assert!(recover(&ws, id).is_ok(), "newest 32 must all survive");
        }

        // Hot-path `prune_observations_dir` / `prune_tool_uses_dir` perform metadata-only
        // eviction with zero stderr output (and no checksum re-hashing of healthy files).
        let keep_obs = HashSet::new();
        let (obs_bytes, obs_count, removed) =
            prune_observations_dir(&ws, 2 * 1024 * 1024, &keep_obs);
        assert!(obs_bytes > 2 * 1024 * 1024);
        assert!(obs_count >= MIN_KEEP_OBSERVATIONS);
        // Empty 0-byte observation file was skipped at zero I/O cost.
        assert!(!removed.contains(&"a".repeat(64)));
        let (tu_bytes, tu_count) = prune_tool_uses_dir(&ws, 2 * 1024 * 1024, None, &HashSet::new());
        assert!(tu_count <= 1);
        assert!(tu_bytes <= 1024);
    }
}
