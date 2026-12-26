//! Shared deterministic read-gating engine for coding-agent pre-read hooks
//! (Antigravity CLI, Cursor, Gemini CLI, Windsurf Cascade, and Kiro).
//!
//! Large workspace reads (unbounded or wide ranges above `read_outline_lines`
//! and `context_budget`) and large unbounded outside-workspace structured reads
//! are answered with a compact symbol outline. An immediate exact retry always
//! bypasses the gate (1-shot retry bypass) so an agent can never deadlock.
//! Unchanged large reads repeated within a short step window receive a one-line
//! notice that also bypasses on immediate retry.
//!
//! Per-conversation state lives under `.justless/<client>-reads/` inside the
//! project workspace — never in `$HOME/.justless/` or another outside directory.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use justless_core::workspace::{Workspace, private_dir, write_json};

/// Maximum lines in a narrow ranged read that is never outlined, matching the
/// Claude Code native read window.
pub const READ_WINDOW_LINES: u64 = 150;
/// Maximum recent reads tracked per conversation for the repeat-read guard.
pub const READ_MAX_ENTRIES: usize = 64;
/// Step window within which an unchanged large repeat read triggers a notice.
pub const REPEAT_WINDOW_STEPS: u64 = 15;
/// Maximum per-conversation state files retained under `.justless/<client>-reads/`.
pub const STATE_MAX_FILES: usize = 64;

/// Fallback conversation key used only for 1-shot retry tracking when a client
/// payload omits any session or conversation identifier, so an immediate exact
/// retry still bypasses without deadlocking.
const DEFAULT_CONV: &str = "_default";

/// Per-client parameters for the shared read-gating engine.
#[derive(Clone, Copy, Debug)]
pub struct ClientProfile {
    /// Subdirectory under `.justless/` for per-conversation retry/read state
    /// (e.g. `"agy-reads"`, `"cursor-reads"`, `"gemini-reads"`,
    /// `"windsurf-reads"`, `"kiro-reads"`).
    pub state_dir: &'static str,
    /// Client read tool name shown in outline hints (e.g. `"read_file"`, `"read"`).
    pub tool_name: &'static str,
    /// Range parameters shown in unbounded outline hints (e.g. `"StartLine/EndLine"`).
    pub range_hint: &'static str,
    /// Maximum lines a single native read returns when unbounded (e.g. `Some(800)`
    /// for Antigravity CLI, `None` when the client reads the whole file).
    pub max_native_lines: Option<usize>,
    /// Maximum bytes a single native read returns (e.g. `Some(46_080)` for
    /// Antigravity CLI, `None` when unbounded).
    pub max_native_bytes: Option<usize>,
    /// Whether to also honor `settings.agy_read_outline`.
    pub check_agy_setting: bool,
}

pub const AGY: ClientProfile = ClientProfile {
    state_dir: "agy-reads",
    tool_name: "read_file",
    range_hint: "StartLine/EndLine",
    max_native_lines: Some(800),
    max_native_bytes: Some(46_080),
    check_agy_setting: true,
};

pub const CURSOR: ClientProfile = ClientProfile {
    state_dir: "cursor-reads",
    tool_name: "read_file",
    range_hint: "a line range",
    max_native_lines: None,
    max_native_bytes: None,
    check_agy_setting: false,
};

pub const GEMINI: ClientProfile = ClientProfile {
    state_dir: "gemini-reads",
    tool_name: "read_file",
    range_hint: "start_line/end_line",
    max_native_lines: None,
    max_native_bytes: None,
    check_agy_setting: false,
};

pub const WINDSURF: ClientProfile = ClientProfile {
    state_dir: "windsurf-reads",
    tool_name: "read",
    range_hint: "start_line/end_line",
    max_native_lines: None,
    max_native_bytes: None,
    check_agy_setting: false,
};

pub const KIRO: ClientProfile = ClientProfile {
    state_dir: "kiro-reads",
    tool_name: "read",
    range_hint: "start_line/end_line",
    max_native_lines: None,
    max_native_bytes: None,
    check_agy_setting: false,
};

/// Result of evaluating a pre-read request.
#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    /// Pass the native read through verbatim.
    Allow,
    /// Replace/block the read with a compact outline or repeat-read notice.
    Deny { reason: String },
}

/// Request to evaluate a workspace file read.
pub struct WorkspaceRead<'a> {
    /// Base project workspace where `.justless/<client>-reads/` lives.
    pub base_ws: &'a Workspace,
    /// Workspace owning `file` (may be a nested `.git` checkout under `base_ws`).
    pub file_ws: &'a Workspace,
    /// Workspace-relative file path inside `file_ws`.
    pub file: &'a str,
    /// Optional 1-based inclusive start line.
    pub start_line: Option<u64>,
    /// Optional 1-based inclusive end line.
    pub end_line: Option<u64>,
    /// Optional conversation/session identifier for retry & repeat tracking.
    pub conv_id: Option<&'a str>,
    /// Optional monotonic conversation step index for the repeat-read guard.
    pub step_idx: Option<u64>,
}

#[derive(Default, Serialize, Deserialize)]
pub struct ReadState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_denied: Option<DeniedKey>,
    #[serde(default)]
    pub reads: Vec<ReadEntry>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub grep_hinted: bool,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeniedKey {
    pub file: String,
    pub from: usize,
    pub to: usize,
    pub ranged: bool,
    pub digest: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct ReadEntry {
    pub file: String,
    pub from: usize,
    pub to: usize,
    pub digest: String,
    pub step_idx: u64,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Short deterministic file stem for a conversation or tool call identifier.
pub fn state_key(text: &str) -> String {
    justless_core::text::source_digest(text.as_bytes())[..24].to_owned()
}

/// Keep at most `max_files` `.json` state files in `dir`, pruning the oldest.
pub fn prune_dir_oldest(dir: &Path, max_files: usize) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if path.extension().is_none_or(|ext| ext != "json") {
                return None;
            }
            let modified = entry
                .metadata()
                .ok()
                .and_then(|meta| meta.modified().ok())
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            Some((modified, path))
        })
        .collect();
    if files.len() < max_files {
        return;
    }
    files.sort_by_key(|(modified, _)| *modified);
    let remove = files.len().saturating_sub(max_files.saturating_sub(1));
    for (_, path) in files.into_iter().take(remove) {
        let _ = fs::remove_file(path);
    }
}

fn state_path(ws: &Workspace, state_dir: &str, conv_id: &str) -> PathBuf {
    ws.state
        .join(state_dir)
        .join(format!("{}.json", state_key(conv_id)))
}

pub fn load_state(ws: &Workspace, state_dir: &str, conv_id: &str) -> ReadState {
    justless_core::text::read_regular(&state_path(ws, state_dir, conv_id))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// Persists per-conversation read state under `<ws.state>/<state_dir>/`.
/// Never writes inside `$HOME`, `/`, or any client config directory.
pub fn save_state(ws: &Workspace, state_dir: &str, conv_id: &str, state: &ReadState) {
    if crate::global::outside(&ws.root) {
        return;
    }
    let path = state_path(ws, state_dir, conv_id);
    if ws.prepare_state().is_err() {
        return;
    }
    let dir = path.parent().unwrap();
    if private_dir(dir).is_err() {
        return;
    }
    if !path.exists() {
        prune_dir_oldest(dir, STATE_MAX_FILES);
    }
    let _ = write_json(&path, state);
}

/// Drops persisted read-gate state for `conv_id` (or all conversations when
/// `None`) after context compaction. Never creates `.justless/`.
pub fn clear_state(ws: &Workspace, state_dir: &str, conv_id: Option<&str>) {
    let dir = ws.state.join(state_dir);
    if !fs::symlink_metadata(&dir).is_ok_and(|meta| meta.is_dir()) {
        return;
    }
    match conv_id.filter(|id| !id.is_empty()) {
        Some(id) => {
            let _ = fs::remove_file(state_path(ws, state_dir, id));
        }
        None => {
            let _ = fs::remove_dir_all(&dir);
        }
    }
}

pub fn upsert_read(state: &mut ReadState, entry: ReadEntry) {
    if let Some(pos) = state
        .reads
        .iter()
        .position(|r| r.file == entry.file && r.from == entry.from && r.to == entry.to)
    {
        state.reads.remove(pos);
    }
    state.reads.insert(0, entry);
    state.reads.truncate(READ_MAX_ENTRIES);
}

pub fn slice_byte_len(text: &str, first: usize, last: usize) -> usize {
    text.as_bytes()
        .split_inclusive(|&byte| byte == b'\n')
        .skip(first.saturating_sub(1))
        .take(last.saturating_sub(first) + 1)
        .map(<[u8]>::len)
        .sum()
}

/// Fail-open secret-redaction check and snapshot indexing: returns `None` if
/// `for_run(ws)` fails, if any secret matches `text`, or if indexing fails,
/// so secrets are never leaked into outline headers or mishandled.
pub fn prepare_outline(
    ws: &Workspace,
    file: &str,
    text: &str,
) -> Option<justless_source::source::Snapshot> {
    let redactor = justless_core::redact::for_run(ws).ok()?;
    if let Some(redactor) = redactor
        && matches!(redactor.text(text), std::borrow::Cow::Owned(_))
    {
        return None;
    }
    let mut source = justless_source::source::Snapshot::from_text(file, text.to_owned());
    source.index(file).ok()?;
    Some(source)
}

/// Evaluates a workspace file read against `profile`:
/// - Respects `settings.lossless_only`, `settings.read_outline_lines`,
///   `settings.max_file_bytes`, and `settings.context_budget`.
/// - Immediately allows an exact 1-shot retry after any deny (never deadlocks).
/// - Guards unchanged large repeat reads within `REPEAT_WINDOW_STEPS` when
///   both `conv_id` and `step_idx` are provided.
/// - Fails open (`Decision::Allow`) if secrets match `redact::for_run` or on
///   any unreadable/binary/plain-text/unparseable file.
pub fn evaluate_workspace(profile: &ClientProfile, req: &WorkspaceRead<'_>) -> Decision {
    evaluate_workspace_inner(profile, req).unwrap_or(Decision::Allow)
}

fn evaluate_workspace_inner(profile: &ClientProfile, req: &WorkspaceRead<'_>) -> Option<Decision> {
    if crate::global::outside(&req.base_ws.root) || crate::global::outside(&req.file_ws.root) {
        return None;
    }
    let ws = req.file_ws;
    let settings = ws.settings().ok()?;
    if settings.lossless_only || (profile.check_agy_setting && !settings.agy_read_outline) {
        return None;
    }
    let source_path = ws.source_path(req.file).ok()?;
    let meta = fs::metadata(&source_path).ok()?;
    if meta.len() > settings.max_file_bytes {
        return None;
    }
    let bytes = justless_core::text::read_regular(&source_path).ok()?;
    if bytes.contains(&0) {
        return None;
    }
    let text = String::from_utf8(bytes).ok()?;
    let total_lines = text.lines().count();
    if total_lines == 0 {
        return None;
    }
    let ranged = req.start_line.is_some() || req.end_line.is_some();
    let (first, last) = if ranged {
        let first = usize::try_from(req.start_line.unwrap_or(1).max(1)).ok()?;
        if first > total_lines {
            return None;
        }
        let last = match req.end_line {
            Some(end) => usize::try_from(end).ok()?.min(total_lines),
            None => match profile.max_native_lines {
                Some(max) => total_lines.min(first.saturating_add(max.saturating_sub(1))),
                None => total_lines,
            },
        };
        if last < first {
            return None;
        }
        (first, last)
    } else {
        let last = match profile.max_native_lines {
            Some(max) => total_lines.min(max),
            None => total_lines,
        };
        (1, last)
    };
    let span_lines = (last - first + 1) as u64;
    let raw_slice_bytes = slice_byte_len(&text, first, last);
    let slice_bytes = match profile.max_native_bytes {
        Some(cap) => raw_slice_bytes.min(cap),
        None => raw_slice_bytes,
    };
    let digest = justless_core::text::source_digest(text.as_bytes());
    let denied_key = DeniedKey {
        file: req.file.to_owned(),
        from: first,
        to: last,
        ranged,
        digest: digest.clone(),
    };
    let explicit_conv = req.conv_id.filter(|id| !id.is_empty());
    let state_conv = explicit_conv.unwrap_or(DEFAULT_CONV);
    let mut state = load_state(req.base_ws, profile.state_dir, state_conv);
    let mut state_dirty = false;

    // 1-shot retry bypass: exact retry immediately allows verbatim.
    if state.last_denied.as_ref() == Some(&denied_key) {
        state.last_denied = None;
        if explicit_conv.is_some()
            && slice_bytes > settings.context_budget
            && let Some(step) = req.step_idx
        {
            upsert_read(
                &mut state,
                ReadEntry {
                    file: req.file.to_owned(),
                    from: first,
                    to: last,
                    digest,
                    step_idx: step,
                },
            );
        }
        save_state(req.base_ws, profile.state_dir, state_conv, &state);
        return Some(Decision::Allow);
    }
    if state.last_denied.is_some() {
        state.last_denied = None;
        state_dirty = true;
    }

    // Safe repeat-read guard: unchanged large read repeated within REPEAT_WINDOW_STEPS.
    if let (Some(conv), Some(step)) = (explicit_conv, req.step_idx)
        && slice_bytes > settings.context_budget
        && let Some(prev) = state.reads.iter().find(|r| {
            r.file == req.file
                && r.from == first
                && r.to == last
                && r.digest == digest
                && step >= r.step_idx
                && step - r.step_idx <= REPEAT_WINDOW_STEPS
        })
    {
        let prev_step = prev.step_idx;
        state.last_denied = Some(denied_key);
        save_state(req.base_ws, profile.state_dir, conv, &state);
        let target = if ranged {
            format!("{}:{first}-{last}", req.file)
        } else {
            req.file.to_owned()
        };
        let reason = format!(
            "Justless: {target} is unchanged since step {prev_step} (already in context). Retry this exact `{}` call to load it again.",
            profile.tool_name
        );
        return Some(Decision::Deny { reason });
    }

    let finish_allow = |mut state: ReadState, mut dirty: bool| -> Option<Decision> {
        if explicit_conv.is_some()
            && slice_bytes > settings.context_budget
            && let Some(step) = req.step_idx
        {
            upsert_read(
                &mut state,
                ReadEntry {
                    file: req.file.to_owned(),
                    from: first,
                    to: last,
                    digest: digest.clone(),
                    step_idx: step,
                },
            );
            dirty = true;
        }
        if dirty {
            save_state(req.base_ws, profile.state_dir, state_conv, &state);
        }
        Some(Decision::Allow)
    };

    if ranged {
        if span_lines <= READ_WINDOW_LINES
            || span_lines <= settings.read_outline_lines
            || slice_bytes <= settings.context_budget
        {
            return finish_allow(state, state_dirty);
        }
        let Some(source) = prepare_outline(ws, req.file, &text) else {
            return finish_allow(state, state_dirty);
        };
        let Some(outline) = source.window(first, last) else {
            return finish_allow(state, state_dirty);
        };
        let Some(uncovered) = crate::agents::uncovered_code(req.file, &source) else {
            return finish_allow(state, state_dirty);
        };
        let uncovered: Vec<usize> = uncovered
            .into_iter()
            .filter(|index| (first - 1..last).contains(index))
            .collect();
        if uncovered.len() > 20 {
            return finish_allow(state, state_dirty);
        }
        let mut code = String::new();
        if !uncovered.is_empty() {
            let lines: Vec<&str> = source.text.lines().collect();
            code.push_str("Code outside these rows:\n");
            for index in uncovered {
                let line = lines[index].trim_end_matches('\r');
                code.push_str(&format!("L{}: {line}\n", index + 1));
            }
        }
        let quoted = justless_core::workspace::shell_path(req.file);
        let justless = ws.invocation().files;
        let tool = profile.tool_name;
        let hint = format!(
            "Justless outline of {} lines {first}-{last} ({span_lines} lines, {}). Use `{tool}` with a range of at most {READ_WINDOW_LINES} lines, `{justless} expand {quoted} 'REV#N'` for a row, or retry this exact `{tool}` call for the raw lines:\n",
            req.file,
            justless_state::history::human_bytes(slice_bytes as u64)
        );
        let Some(content) = [true, false]
            .into_iter()
            .map(|signatures| outline.display(signatures) + &code)
            .find(|content| content.len() <= settings.context_budget)
        else {
            return finish_allow(state, state_dirty);
        };
        if (content.len() + hint.len()) * 2 > slice_bytes {
            return finish_allow(state, state_dirty);
        }
        let reason = format!("{hint}{content}");
        state.last_denied = Some(denied_key);
        save_state(req.base_ws, profile.state_dir, state_conv, &state);
        justless_state::history::saw_range(ws, req.file, first, last, digest, true);
        return Some(Decision::Deny { reason });
    }

    if text.len() <= settings.context_budget || total_lines as u64 <= settings.read_outline_lines {
        return finish_allow(state, state_dirty);
    }
    let Some(source) = prepare_outline(ws, req.file, &text) else {
        return finish_allow(state, state_dirty);
    };
    let symbols = source.symbols();
    if symbols.is_empty() || symbols.iter().any(|(_, kind, ..)| kind == "text") {
        return finish_allow(state, state_dirty);
    }
    let Some(uncovered) = crate::agents::uncovered_code(req.file, &source) else {
        return finish_allow(state, state_dirty);
    };
    if uncovered.len() > 20 {
        return finish_allow(state, state_dirty);
    }
    let Ok(page) = source.page("", None, 40, settings.context_budget) else {
        return finish_allow(state, state_dirty);
    };
    let mut display = page.display();
    if !uncovered.is_empty() {
        let lines: Vec<&str> = source.text.lines().collect();
        let mut code = String::from("Code outside these rows:\n");
        for index in uncovered {
            let line = lines[index].trim_end_matches('\r');
            code.push_str(&format!("L{}: {line}\n", index + 1));
        }
        if code.len() > settings.context_budget {
            return finish_allow(state, state_dirty);
        }
        display.push_str(&code);
    }
    let size = justless_state::history::human_bytes(text.len() as u64);
    let quoted = justless_core::workspace::shell_path(req.file);
    let justless = ws.invocation().files;
    let tool = profile.tool_name;
    let range_hint = profile.range_hint;
    let reason = format!(
        "Justless outline of {} ({total_lines} lines, {size}). Use `{tool}` with {range_hint} or `{justless} expand {quoted} 'REV#N'` to read exact spans (or retry this exact `{tool}` call for the raw file):\n{display}",
        req.file
    );
    let compare_len = match profile.max_native_bytes {
        Some(cap) => text.len().min(cap),
        None => text.len(),
    };
    if reason.len() >= compare_len {
        return finish_allow(state, state_dirty);
    }
    state.last_denied = Some(denied_key);
    save_state(req.base_ws, profile.state_dir, state_conv, &state);
    justless_state::history::saw_outline_measured(
        ws,
        req.file,
        digest,
        text.len() as u64,
        reason.len() as u64,
    );
    Some(Decision::Deny { reason })
}

/// Evaluates an unbounded read of a structured file outside the workspace
/// without opening `.justless/index.json` or taking any index lock. Blocks
/// dotfiles, `$HOME/.*`, `tool-results`, and symlinks; fails open on secrets.
pub fn evaluate_outside(
    profile: &ClientProfile,
    ws: &Workspace,
    path: &Path,
    resolved: &Path,
    conv_id: Option<&str>,
) -> Decision {
    evaluate_outside_inner(profile, ws, path, resolved, conv_id).unwrap_or(Decision::Allow)
}

fn evaluate_outside_inner(
    profile: &ClientProfile,
    ws: &Workspace,
    path: &Path,
    resolved: &Path,
    conv_id: Option<&str>,
) -> Option<Decision> {
    if crate::global::outside(&ws.root) {
        return None;
    }
    let settings = ws.settings().ok()?;
    if settings.lossless_only || (profile.check_agy_setting && !settings.agy_read_outline) {
        return None;
    }
    if fs::symlink_metadata(path).ok()?.file_type().is_symlink()
        || fs::symlink_metadata(resolved)
            .ok()?
            .file_type()
            .is_symlink()
    {
        return None;
    }
    if !crate::agents::outside_file(&ws.root, path)
        || !crate::agents::outside_file(&ws.root, resolved)
    {
        return None;
    }
    let meta = fs::metadata(resolved).ok()?;
    if meta.len() > settings.max_file_bytes || meta.len() as usize <= settings.context_budget {
        return None;
    }
    let bytes = justless_core::text::read_regular(resolved).ok()?;
    if bytes.contains(&0) {
        return None;
    }
    let text = String::from_utf8(bytes).ok()?;
    let total_lines = text.lines().count();
    if total_lines as u64 <= settings.read_outline_lines {
        return None;
    }
    let digest = justless_core::text::source_digest(text.as_bytes());
    let name = resolved.to_str()?;
    let to = match profile.max_native_lines {
        Some(max) => total_lines.min(max),
        None => total_lines,
    };
    let denied_key = DeniedKey {
        file: name.to_owned(),
        from: 1,
        to,
        ranged: false,
        digest,
    };
    let state_conv = conv_id.filter(|id| !id.is_empty()).unwrap_or(DEFAULT_CONV);
    let mut state = load_state(ws, profile.state_dir, state_conv);
    if state.last_denied.as_ref() == Some(&denied_key) {
        state.last_denied = None;
        save_state(ws, profile.state_dir, state_conv, &state);
        return Some(Decision::Allow);
    }
    if state.last_denied.is_some() {
        state.last_denied = None;
        save_state(ws, profile.state_dir, state_conv, &state);
    }
    if let Some(redactor) = justless_core::redact::for_run(ws).ok()?
        && matches!(redactor.text(&text), std::borrow::Cow::Owned(_))
    {
        return None;
    }
    let mut source = justless_source::source::Snapshot::from_text(name, text.clone());
    source.index(name).ok()?;
    let symbols = source.symbols();
    if symbols.is_empty() || symbols.iter().any(|(_, kind, ..)| kind == "text") {
        return None;
    }
    let uncovered = crate::agents::uncovered_code(name, &source)?;
    if uncovered.len() > 20 {
        return None;
    }
    let page = source.page("", None, 40, settings.context_budget).ok()?;
    let next_entry = page.next_index();
    let display = page.display();
    let (_, rows) = display.split_once('\n')?;
    let (mut body, cursor): (String, String) = rows
        .split_inclusive('\n')
        .partition(|line| !line.starts_with("next --after ") && !line.starts_with("… "));
    let tool = profile.tool_name;
    let range_hint = profile.range_hint;
    if let Some((_, _, first, _)) = next_entry
        .and_then(|index| symbols.get(index))
        .filter(|_| !cursor.is_empty())
    {
        body.push_str(&format!(
            "More rows start at L{first}; use `{tool}` starting at line {first} for them.\n"
        ));
    }
    if !uncovered.is_empty() {
        let source_lines: Vec<&str> = text.lines().collect();
        let mut code = String::from("Code outside these rows:\n");
        for index in uncovered {
            let line = source_lines[index].trim_end_matches('\r');
            code.push_str(&format!("L{}: {line}\n", index + 1));
        }
        if code.len() > settings.context_budget {
            return None;
        }
        body.push_str(&code);
    }
    let size = justless_state::history::human_bytes(text.len() as u64);
    let reason = format!(
        "Justless outline of outside file {name} ({total_lines} lines, {size}). Use `{tool}` with {range_hint} (at most {READ_WINDOW_LINES} lines) or retry this exact `{tool}` call for the raw file:\n{body}"
    );
    let compare_len = match profile.max_native_bytes {
        Some(cap) => text.len().min(cap),
        None => text.len(),
    };
    if reason.len() >= compare_len {
        return None;
    }
    state.last_denied = Some(denied_key);
    save_state(ws, profile.state_dir, state_conv, &state);
    Some(Decision::Deny { reason })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_rust(funcs: usize, body_lines: usize) -> String {
        let mut out = String::new();
        for f in 0..funcs {
            out.push_str(&format!("pub fn item_{f:03}(x: usize) -> usize {{\n"));
            out.push_str("    let mut acc = x;\n");
            for l in 0..body_lines {
                out.push_str(&format!(
                    "    acc = acc.wrapping_add({l} + {f}); // deterministic padding\n"
                ));
            }
            out.push_str("    acc\n}\n\n");
        }
        out
    }

    fn temp_workspace() -> (tempfile::TempDir, Workspace) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("Cargo.toml"), "[package]\nname = \"rg\"\n").unwrap();
        let ws = Workspace::discover_from(&root).unwrap();
        (temp, ws)
    }

    #[test]
    fn outline_retry_bypass_and_client_state_isolation() {
        let (_temp, ws) = temp_workspace();
        let big = synthetic_rust(30, 21);
        fs::write(ws.root.join("src/big.rs"), &big).unwrap();

        let req = WorkspaceRead {
            base_ws: &ws,
            file_ws: &ws,
            file: "src/big.rs",
            start_line: None,
            end_line: None,
            conv_id: Some("conv-1"),
            step_idx: Some(1),
        };
        // First read outlines and records state under `.justless/cursor-reads/`.
        let first = evaluate_workspace(&CURSOR, &req);
        match &first {
            Decision::Deny { reason } => {
                assert!(
                    reason.contains("Justless outline of src/big.rs"),
                    "{reason}"
                );
                assert!(reason.contains("function item_000"), "{reason}");
            }
            Decision::Allow => panic!("expected outline deny"),
        }
        assert!(ws.state.join("cursor-reads").is_dir());
        assert!(!ws.state.join("gemini-reads").exists());

        // Immediate exact retry bypasses (never deadlocks).
        let retry = WorkspaceRead {
            step_idx: Some(2),
            ..req
        };
        assert_eq!(evaluate_workspace(&CURSOR, &retry), Decision::Allow);

        // Repeat within 15 steps triggers the 1-line repeat guard, and retrying allows.
        let repeat = WorkspaceRead {
            step_idx: Some(5),
            ..req
        };
        match evaluate_workspace(&CURSOR, &repeat) {
            Decision::Deny { reason } => {
                assert!(reason.contains("unchanged since step 2"), "{reason}");
            }
            Decision::Allow => panic!("expected repeat-read notice"),
        }
        let repeat_retry = WorkspaceRead {
            step_idx: Some(6),
            ..req
        };
        assert_eq!(evaluate_workspace(&CURSOR, &repeat_retry), Decision::Allow);

        // Even with `conv_id: None`, exact retry immediately bypasses.
        let anon = WorkspaceRead {
            base_ws: &ws,
            file_ws: &ws,
            file: "src/big.rs",
            start_line: None,
            end_line: None,
            conv_id: None,
            step_idx: None,
        };
        assert!(matches!(
            evaluate_workspace(&KIRO, &anon),
            Decision::Deny { .. }
        ));
        assert!(ws.state.join("kiro-reads").is_dir());
        assert_eq!(evaluate_workspace(&KIRO, &anon), Decision::Allow);
    }

    #[test]
    fn secret_redaction_fails_open_and_settings_are_honored() {
        let (_temp, ws) = temp_workspace();
        let mut secret = synthetic_rust(30, 21);
        let fake_token = ["ghp_", "A7bK9mQ2xR4vL8nP1wZ6cT3yF5hJ0dS8eU2g"].concat();
        secret.push_str(&format!("pub const TOKEN: &str = \"{fake_token}\";\n"));
        fs::write(ws.root.join("src/secret.rs"), &secret).unwrap();

        let big = synthetic_rust(30, 21);
        fs::write(ws.root.join("src/big.rs"), &big).unwrap();

        // Secret content fails open (never outlined).
        let secret_req = WorkspaceRead {
            base_ws: &ws,
            file_ws: &ws,
            file: "src/secret.rs",
            start_line: None,
            end_line: None,
            conv_id: Some("conv-s"),
            step_idx: None,
        };
        assert_eq!(evaluate_workspace(&GEMINI, &secret_req), Decision::Allow);

        // `lossless_only = true` passes through.
        fs::write(ws.root.join(".justless.toml"), "lossless_only = true\n").unwrap();
        let big_req = WorkspaceRead {
            base_ws: &ws,
            file_ws: &ws,
            file: "src/big.rs",
            start_line: None,
            end_line: None,
            conv_id: Some("conv-l"),
            step_idx: None,
        };
        assert_eq!(evaluate_workspace(&WINDSURF, &big_req), Decision::Allow);

        // High `read_outline_lines` passes through.
        fs::write(
            ws.root.join(".justless.toml"),
            "read_outline_lines = 5000\n",
        )
        .unwrap();
        assert_eq!(evaluate_workspace(&WINDSURF, &big_req), Decision::Allow);

        // Low `max_file_bytes` passes through.
        fs::write(ws.root.join(".justless.toml"), "max_file_bytes = 4096\n").unwrap();
        assert_eq!(evaluate_workspace(&WINDSURF, &big_req), Decision::Allow);

        // High `context_budget` passes through.
        fs::write(ws.root.join(".justless.toml"), "context_budget = 1000000\n").unwrap();
        assert_eq!(evaluate_workspace(&WINDSURF, &big_req), Decision::Allow);
    }

    #[test]
    fn outside_workspace_guard_prevents_home_state_writes() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        fs::write(root.join("Cargo.toml"), "[package]\nname = \"o\"\n").unwrap();
        let big = synthetic_rust(30, 21);
        fs::write(root.join("big.rs"), &big).unwrap();

        // When `root` is an outside directory (such as a client's own config dir),
        // `read_gate` must fail open and never create `.justless/` there.
        let outside_ws = Workspace::discover_from(&root).unwrap();
        let home_ws = Workspace {
            root: PathBuf::from("/"),
            cwd: PathBuf::from("/"),
            state: root.join(".justless"),
            origin: PathBuf::from("/"),
        };
        let req = WorkspaceRead {
            base_ws: &home_ws,
            file_ws: &outside_ws,
            file: "big.rs",
            start_line: None,
            end_line: None,
            conv_id: Some("conv-home"),
            step_idx: None,
        };
        assert_eq!(evaluate_workspace(&CURSOR, &req), Decision::Allow);
        assert!(!root.join(".justless").exists());
    }
}
