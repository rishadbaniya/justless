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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtime_ns: Option<u64>,
}

/// Stable per-file key inside `base_ws`'s read-gate state so files in nested
/// repositories (e.g. `subrepo/src/lib.rs` vs `src/lib.rs`) never collide.
pub fn state_file_key(base_ws: &Workspace, file_ws: &Workspace, file: &str) -> String {
    if file_ws.root == base_ws.root {
        return file.to_owned();
    }
    if let Ok(rel) = file_ws.root.strip_prefix(&base_ws.root) {
        let joined = rel.join(file);
        if let Some(text) = joined.to_str() {
            return text.replace('\\', "/");
        }
    }
    file.to_owned()
}

/// File modification timestamp in nanoseconds since the Unix epoch, if
/// representable as `u64` (covers dates through 2554).
pub fn file_mtime_ns(meta: &fs::Metadata) -> Option<u64> {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|d| u64::try_from(d.as_nanos()).ok())
}

fn entry_matches_file(entry: &ReadEntry, digest: &str, size: u64, mtime_ns: Option<u64>) -> bool {
    entry.digest == digest
        && entry.size.is_none_or(|s| s == size)
        && entry.mtime_ns.is_none_or(|m| mtime_ns == Some(m))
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
    // Drop any previous record of the same exact span AND any stale entries
    // for the same file from an older digest/size/mtime so reverted or edited
    // files never falsely trigger a repeat-read block.
    state.reads.retain(|r| {
        if r.file != entry.file {
            return true;
        }
        let same_version =
            r.digest == entry.digest && r.size == entry.size && r.mtime_ns == entry.mtime_ns;
        same_version && !(r.from == entry.from && r.to == entry.to)
    });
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

/// Returns `true` when `ws`'s secret redactor fails to load or matches `text`.
pub(crate) fn has_secret_content(ws: &Workspace, text: &str) -> bool {
    let Ok(redactor) = justless_core::redact::for_run(ws) else {
        return true;
    };
    redactor.is_some_and(|r| matches!(r.text(text), std::borrow::Cow::Owned(_)))
}

/// Returns `true` when `text` contains a `.justless` path component
/// (case-insensitively, splitting on both `/` and `\`).
pub(crate) fn has_justless_state_segment(text: &str) -> bool {
    let trimmed = text.trim();
    let stripped = if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("file://") {
        &trimmed[7..]
    } else {
        trimmed
    };
    stripped
        .split(['/', '\\'])
        .any(|segment| segment.eq_ignore_ascii_case(".justless"))
}

/// File extensions belonging to source code or public keys, which should not
/// match generic filename-prefix credential guards such as `kubeconfig*` or
/// `id_rsa*`.
fn has_non_secret_code_ext(name: &str) -> bool {
    matches!(
        name.rsplit_once('.').map(|(_, ext)| ext),
        Some(
            "rs" | "go"
                | "py"
                | "pyi"
                | "ts"
                | "tsx"
                | "js"
                | "jsx"
                | "mjs"
                | "cjs"
                | "java"
                | "kt"
                | "kts"
                | "scala"
                | "cs"
                | "rb"
                | "php"
                | "c"
                | "h"
                | "cc"
                | "cpp"
                | "hpp"
                | "swift"
                | "dart"
                | "zig"
                | "ex"
                | "exs"
                | "lua"
                | "md"
                | "markdown"
                | "pub"
        )
    )
}

/// Extract the normalized ASCII-lowercase final path component, handling both
/// POSIX `/` and Windows `\` separators uniformly.
fn normalized_file_name(path: &Path) -> Option<String> {
    path.components()
        .filter_map(|part| match part {
            std::path::Component::Normal(seg) => Some(seg.to_string_lossy().to_ascii_lowercase()),
            _ => None,
        })
        .flat_map(|seg| {
            seg.split('\\')
                .filter(|piece| !piece.is_empty() && *piece != ".")
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .next_back()
}

/// Whether `path` names a credential, private-key, Terraform state/variable-values,
/// kubeconfig, Kubernetes secret manifest, or service-account file that native
/// read hooks must never outline, cache in read-gate state, record in read
/// history, or archive as an outside read.
///
/// Extends [`justless_core::text::secret_path`] with native-read-specific guards
/// (`*.tfvars`, `*.auto.tfvars`, `*.tfvars.*`, `terraform.tfstate*`, `*.tfstate*`,
/// `kubeconfig*`, `*secret*.yaml`/`*secret*.yml`/`*secret*.json`,
/// `id_rsa*`/`id_ed25519*`/`id_ecdsa*`/`id_dsa*` variants excluding `.pub`,
/// `credentials.json`, and `service-account*.json`) while leaving `justless_core`
/// and `config_outline`'s explicit CLI key-only outlines untouched.
pub fn is_secret_read_path(path: &Path) -> bool {
    if justless_core::text::secret_path(path) {
        return true;
    }
    let Some(name) = normalized_file_name(path) else {
        return false;
    };
    if (name.ends_with(".yaml") || name.ends_with(".yml") || name.ends_with(".json"))
        && name.contains("secret")
    {
        return true;
    }
    if name == ".tfvars" || name.ends_with(".tfvars") || name.contains(".tfvars.") {
        return true;
    }
    if name == "terraform.tfstate"
        || name.starts_with("terraform.tfstate.")
        || name.ends_with(".tfstate")
        || name.contains(".tfstate.")
    {
        return true;
    }
    if name == "kubeconfig"
        || name.ends_with(".kubeconfig")
        || ((name.starts_with("kubeconfig.")
            || name.starts_with("kubeconfig-")
            || name.starts_with("kubeconfig_"))
            && !has_non_secret_code_ext(&name))
    {
        return true;
    }
    if !has_non_secret_code_ext(&name)
        && ["id_rsa", "id_ed25519", "id_ecdsa", "id_dsa"]
            .iter()
            .any(|prefix| name.starts_with(prefix))
    {
        return true;
    }
    name == "credentials.json"
        || name.ends_with(".credentials.json")
        || name.ends_with("-credentials.json")
        || name.ends_with("_credentials.json")
        || (name.ends_with(".json")
            && (name.starts_with("service-account")
                || name.starts_with("service_account")
                || name.contains("-service-account")
                || name.contains("_service_account")
                || name.starts_with("client_secret")))
}

fn is_yaml_path(path: &Path) -> bool {
    normalized_file_name(path).is_some_and(|name| name.ends_with(".yaml") || name.ends_with(".yml"))
}

fn is_json_path(path: &Path) -> bool {
    normalized_file_name(path).is_some_and(|name| name.ends_with(".json"))
}

fn json_value_has_secret_kind(root: &serde_json::Value) -> bool {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        match node {
            serde_json::Value::Object(map) => {
                for (key, value) in map {
                    if key.eq_ignore_ascii_case("kind")
                        && let Some(kind) = value.as_str()
                    {
                        let lower = kind.trim().to_ascii_lowercase();
                        if lower.ends_with("secret") || lower.ends_with("secretlist") {
                            return true;
                        }
                    }
                    stack.push(value);
                }
            }
            serde_json::Value::Array(items) => {
                stack.extend(items.iter());
            }
            _ => {}
        }
    }
    false
}

fn yaml_strip_comment_and_flow_tail(raw: &str) -> &str {
    let s = raw.trim();
    if let Some(rest) = s.strip_prefix('"') {
        let mut escaped = false;
        for (idx, ch) in rest.char_indices() {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                return &s[..idx + 2];
            }
        }
        return s;
    }
    if let Some(rest) = s.strip_prefix('\'') {
        let bytes = rest.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'\'' {
                if bytes.get(i + 1) == Some(&b'\'') {
                    i += 2;
                    continue;
                }
                return &s[..i + 2];
            }
            i += 1;
        }
        return s;
    }
    let without_comment = if s.starts_with('#') {
        ""
    } else if let Some(pos) = s.find(" #").or_else(|| s.find("\t#")) {
        s[..pos].trim_end()
    } else {
        s
    };
    without_comment
        .trim_end_matches(|c: char| matches!(c, ',' | '}' | ']') || c.is_ascii_whitespace())
}

fn yaml_kind_value_is_secret(raw: &str) -> bool {
    let mut s = yaml_strip_comment_and_flow_tail(raw);
    if s.is_empty() {
        return false;
    }
    // Fail closed on YAML aliases, anchors, tags, block/flow indicators, or backslash escapes
    // (such as `"Sec\u0072et"`).
    if s.starts_with(['*', '|', '>', '{', '[', '!', '&']) || s.contains('\\') {
        return true;
    }
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        s = s[1..s.len() - 1].trim();
        if s.starts_with(['*', '|', '>', '{', '[', '!', '&']) || s.contains('\\') {
            return true;
        }
    }
    if s.is_empty() {
        return false;
    }
    let lower = s.to_ascii_lowercase();
    lower.ends_with("secret") || lower.ends_with("secretlist")
}

/// Returns `true` when `path` is a YAML or JSON file whose contents declare a
/// Kubernetes Secret-like resource (`kind: Secret`, `SecretList`,
/// `SealedSecret`, `ExternalSecret`, including inside multi-doc `---`
/// streams, `List` items, YAML 1.2 JSON-style flow mappings, explicit `? kind`,
/// or multiline `kind:\n  Secret`). Non-secret manifests that merely reference
/// a secret name (e.g. `Deployment` with `secretName:` / `secretKeyRef:`)
/// return `false`.
pub(crate) fn is_k8s_secret_manifest(path: &Path, text: &str) -> bool {
    if is_json_path(path) {
        if justless_core::view_util::find_ascii_ci_bytes(text.as_bytes(), b"kind").is_none()
            && !text.contains("\\u")
        {
            return false;
        }
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(text) {
            return json_value_has_secret_kind(&value);
        }
        // Fall through to the YAML 1.2 line scanner for NDJSON, JSONC, or malformed JSON.
    } else if !is_yaml_path(path) {
        return false;
    }
    let mut pending_kind = false;
    for raw in text.lines() {
        let mut t = raw.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        loop {
            if let Some(rest) = t.strip_prefix("---")
                && (rest.is_empty() || rest.starts_with([' ', '\t']))
            {
                t = rest.trim_start();
                continue;
            }
            if let Some(rest) = t.strip_prefix('-')
                && (rest.is_empty() || rest.starts_with([' ', '\t']))
            {
                t = rest.trim_start();
                continue;
            }
            break;
        }
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        if std::mem::take(&mut pending_kind) {
            if let Some(explicit_val) = t
                .strip_prefix(':')
                .filter(|rest| rest.is_empty() || rest.starts_with([' ', '\t', ',', '}', ']']))
            {
                let explicit_val = explicit_val.trim();
                if explicit_val.is_empty() || explicit_val.starts_with('#') {
                    pending_kind = true;
                } else if yaml_kind_value_is_secret(explicit_val) {
                    return true;
                }
                continue;
            }
            let is_nested_mapping = t.ends_with(':') || t.contains(": ") || t.contains(":\t");
            if !is_nested_mapping && yaml_kind_value_is_secret(t) {
                return true;
            }
        }
        if let Some(qrest) = t.strip_prefix('?').filter(|r| r.starts_with([' ', '\t'])) {
            let key = yaml_strip_comment_and_flow_tail(qrest).trim_matches(['"', '\'']);
            if key.eq_ignore_ascii_case("kind") || key.contains('\\') {
                pending_kind = true;
                continue;
            }
        }
        let mut segments = t.split([',', '{', '[']).peekable();
        while let Some(segment) = segments.next() {
            let seg = segment.trim();
            let Some((raw_key, val)) = seg.split_once(':') else {
                continue;
            };
            let trimmed_key = raw_key.trim();
            let key_is_quoted = trimmed_key.len() >= 2
                && ((trimmed_key.starts_with('"') && trimmed_key.ends_with('"'))
                    || (trimmed_key.starts_with('\'') && trimmed_key.ends_with('\'')));
            if !(val.is_empty()
                || val.starts_with([' ', '\t', ',', '}', ']'])
                || key_is_quoted && val.starts_with(['"', '\'', '*', '&', '!']))
            {
                continue;
            }
            let key = trimmed_key.trim_matches(['"', '\'']);
            if key.eq_ignore_ascii_case("kind") {
                let val_trimmed = val.trim();
                if val_trimmed.is_empty() || val_trimmed.starts_with('#') {
                    if segments.peek().is_none() {
                        pending_kind = true;
                    }
                } else if yaml_kind_value_is_secret(val_trimmed) {
                    return true;
                }
            }
        }
    }
    false
}

/// Fail-open secret-path, K8s-secret-manifest & secret-redaction check and
/// snapshot indexing: returns `None` if `file` matches [`is_secret_read_path`],
/// if `text` declares a Kubernetes Secret manifest, if `for_run(ws)` fails, if
/// any secret matches `text`, or if indexing fails, so credential files and
/// secrets are never outlined or mishandled.
pub fn prepare_outline(
    ws: &Workspace,
    file: &str,
    text: &str,
) -> Option<justless_source::source::Snapshot> {
    let path = Path::new(file);
    if is_secret_read_path(path) || is_k8s_secret_manifest(path, text) {
        return None;
    }
    if has_secret_content(ws, text) {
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
    if is_secret_read_path(Path::new(req.file)) {
        return None;
    }
    let ws = req.file_ws;
    let settings = ws.settings().ok()?;
    if settings.lossless_only || (profile.check_agy_setting && !settings.agy_read_outline) {
        return None;
    }
    let source_path = ws.source_path(req.file).ok()?;
    if source_path
        .strip_prefix(&req.base_ws.root)
        .is_ok_and(is_secret_read_path)
    {
        return None;
    }
    let meta = fs::metadata(&source_path).ok()?;
    if meta.len() > settings.max_file_bytes {
        return None;
    }
    let file_mtime = file_mtime_ns(&meta);
    let bytes = justless_core::text::read_regular(&source_path).ok()?;
    if bytes.contains(&0) {
        return None;
    }
    let file_size = bytes.len() as u64;
    let text = String::from_utf8(bytes).ok()?;
    if is_k8s_secret_manifest(Path::new(req.file), &text) {
        return None;
    }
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
    let state_file = state_file_key(req.base_ws, ws, req.file);
    let digest = justless_core::text::source_digest(text.as_bytes());
    let denied_key = DeniedKey {
        file: state_file.clone(),
        from: first,
        to: last,
        ranged,
        digest: digest.clone(),
    };
    let explicit_conv = req.conv_id.filter(|id| !id.is_empty());
    let state_conv = explicit_conv.unwrap_or(DEFAULT_CONV);
    let mut state = load_state(req.base_ws, profile.state_dir, state_conv);
    let mut state_dirty = false;

    // Purge stale read entries for this file whenever its digest, size, or
    // modification time has changed on disk so an edited (or later reverted)
    // file can never falsely trigger a repeat-read block.
    let before_len = state.reads.len();
    state
        .reads
        .retain(|r| r.file != state_file || entry_matches_file(r, &digest, file_size, file_mtime));
    if state.reads.len() != before_len {
        state_dirty = true;
    }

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
                    file: state_file,
                    from: first,
                    to: last,
                    digest,
                    step_idx: step,
                    size: Some(file_size),
                    mtime_ns: file_mtime,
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
            r.file == state_file
                && r.from == first
                && r.to == last
                && entry_matches_file(r, &digest, file_size, file_mtime)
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

    let finish_allow = |mut state: ReadState, mut dirty: bool, cache: bool| -> Option<Decision> {
        if cache
            && explicit_conv.is_some()
            && slice_bytes > settings.context_budget
            && let Some(step) = req.step_idx
            && !has_secret_content(ws, &text)
        {
            upsert_read(
                &mut state,
                ReadEntry {
                    file: state_file.clone(),
                    from: first,
                    to: last,
                    digest: digest.clone(),
                    step_idx: step,
                    size: Some(file_size),
                    mtime_ns: file_mtime,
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
            return finish_allow(state, state_dirty, true);
        }
        let Some(source) = prepare_outline(ws, req.file, &text) else {
            return finish_allow(state, state_dirty, false);
        };
        let Some(outline) = source.window(first, last) else {
            return finish_allow(state, state_dirty, true);
        };
        let Some(uncovered) = crate::agents::uncovered_code(req.file, &source) else {
            return finish_allow(state, state_dirty, true);
        };
        let uncovered: Vec<usize> = uncovered
            .into_iter()
            .filter(|index| (first - 1..last).contains(index))
            .collect();
        if uncovered.len() > 20 {
            return finish_allow(state, state_dirty, true);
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
            return finish_allow(state, state_dirty, true);
        };
        if (content.len() + hint.len()) * 2 > slice_bytes {
            return finish_allow(state, state_dirty, true);
        }
        let reason = format!("{hint}{content}");
        state.last_denied = Some(denied_key);
        save_state(req.base_ws, profile.state_dir, state_conv, &state);
        justless_state::history::saw_range(ws, req.file, first, last, digest, true);
        return Some(Decision::Deny { reason });
    }

    if text.len() <= settings.context_budget || total_lines as u64 <= settings.read_outline_lines {
        return finish_allow(state, state_dirty, true);
    }
    let Some(source) = prepare_outline(ws, req.file, &text) else {
        return finish_allow(state, state_dirty, false);
    };
    let symbols = source.symbols();
    if symbols.is_empty() || symbols.iter().any(|(_, kind, ..)| kind == "text") {
        return finish_allow(state, state_dirty, true);
    }
    let Some(uncovered) = crate::agents::uncovered_code(req.file, &source) else {
        return finish_allow(state, state_dirty, true);
    };
    if uncovered.len() > 20 {
        return finish_allow(state, state_dirty, true);
    }
    let Ok(page) = source.page("", None, 40, settings.context_budget) else {
        return finish_allow(state, state_dirty, true);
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
            return finish_allow(state, state_dirty, true);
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
        return finish_allow(state, state_dirty, true);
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
    if is_secret_read_path(path) || is_secret_read_path(resolved) {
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
    if is_k8s_secret_manifest(path, &text) || is_k8s_secret_manifest(resolved, &text) {
        return None;
    }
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
    let source = prepare_outline(ws, name, &text)?;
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

    #[test]
    fn secret_path_guard_fails_open_without_outlining_or_caching_state() {
        let (_temp, ws) = temp_workspace();
        // Large dotenv / key / config content with NO vendor secret token prefixes,
        // so `redact::for_run` alone would NOT match — `secret_path` must reject it!
        let mut plain_env = String::new();
        for i in 0..700 {
            plain_env.push_str(&format!("APP_SETTING_{i:04}=internal-value-{i:04}\n"));
        }
        assert!(plain_env.len() > 16_000 && plain_env.lines().count() >= 700);

        let secret_files = [
            ".env",
            ".env.local",
            ".env-prod",
            ".env_staging",
            "config/prod.env",
            ".npmrc",
            ".netrc",
            "tls/server.key",
            "certs/ca.pem",
            ".ssh/id_rsa",
            ".aws/credentials",
            ".kube/config",
            ".gnupg/secring.gpg",
        ];
        for rel in secret_files {
            let full = ws.root.join(rel);
            if let Some(parent) = full.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&full, &plain_env).unwrap();
            assert!(
                prepare_outline(&ws, rel, &plain_env).is_none(),
                "prepare_outline must reject secret path `{rel}`"
            );
            for profile in [&AGY, &CURSOR, &GEMINI, &WINDSURF, &KIRO] {
                for (start, end, step) in [
                    (None, None, Some(1)),
                    (None, None, Some(2)),
                    (Some(1), Some(650), Some(3)),
                ] {
                    let req = WorkspaceRead {
                        base_ws: &ws,
                        file_ws: &ws,
                        file: rel,
                        start_line: start,
                        end_line: end,
                        conv_id: Some("conv-secret-paths"),
                        step_idx: step,
                    };
                    assert_eq!(
                        evaluate_workspace(profile, &req),
                        Decision::Allow,
                        "{} must fail open on `{rel}` ({start:?}..{end:?})",
                        profile.state_dir
                    );
                }
            }
        }
        // Secret-path reads must NEVER create `.justless/` or cache read-gate state.
        assert!(
            !ws.state.exists(),
            "secret-path reads must never create state dir"
        );

        // Outside-workspace secret paths also fail open without creating state.
        let outside_dir = tempfile::tempdir().unwrap();
        let outside_base = outside_dir.path().canonicalize().unwrap();
        for rel in [
            "prod.env",
            "server.key",
            "keys/id_rsa",
            "backup/.aws/credentials",
        ] {
            let full = outside_base.join(rel);
            if let Some(parent) = full.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&full, &plain_env).unwrap();
            assert_eq!(
                evaluate_outside(&AGY, &ws, &full, &full, Some("conv-outside-secret")),
                Decision::Allow,
                "evaluate_outside must fail open on `{rel}`"
            );
        }
        assert!(!ws.state.exists());

        // Secret-bearing source files fail open on BOTH initial and repeated reads.
        let mut secret_rs = synthetic_rust(30, 21);
        let fake_token = ["ghp_", "A7bK9mQ2xR4vL8nP1wZ6cT3yF5hJ0dS8eU2g"].concat();
        secret_rs.push_str(&format!("pub const TOKEN: &str = \"{fake_token}\";\n"));
        fs::write(ws.root.join("src/secret.rs"), &secret_rs).unwrap();
        for step in [1, 2, 3] {
            let req = WorkspaceRead {
                base_ws: &ws,
                file_ws: &ws,
                file: "src/secret.rs",
                start_line: None,
                end_line: None,
                conv_id: Some("conv-secret-content"),
                step_idx: Some(step),
            };
            assert_eq!(
                evaluate_workspace(&AGY, &req),
                Decision::Allow,
                "secret-bearing source must fail open at step {step}"
            );
        }
    }

    #[test]
    fn repeat_read_and_ranged_retry_safety_across_edits_and_nested_repos() {
        let (_temp, ws) = temp_workspace();
        let v1 = synthetic_rust(36, 23); // 936 lines
        let path = ws.root.join("src/big.rs");
        fs::write(&path, &v1).unwrap();

        let mk = |start, end, conv, step| WorkspaceRead {
            base_ws: &ws,
            file_ws: &ws,
            file: "src/big.rs",
            start_line: start,
            end_line: end,
            conv_id: conv,
            step_idx: step,
        };

        // 1. Exact `REPEAT_WINDOW_STEPS` boundary (+15 triggers repeat notice; +16 does not).
        assert!(matches!(
            evaluate_workspace(&CURSOR, &mk(None, None, Some("c-win"), Some(1))),
            Decision::Deny { .. }
        ));
        assert_eq!(
            evaluate_workspace(&CURSOR, &mk(None, None, Some("c-win"), Some(2))),
            Decision::Allow
        );
        match evaluate_workspace(
            &CURSOR,
            &mk(None, None, Some("c-win"), Some(2 + REPEAT_WINDOW_STEPS)),
        ) {
            Decision::Deny { reason } => {
                assert!(reason.contains("unchanged since step 2"), "{reason}");
            }
            Decision::Allow => panic!("expected repeat-read notice at exact boundary"),
        }
        // Retry immediately after repeat notice succeeds cleanly.
        assert_eq!(
            evaluate_workspace(
                &CURSOR,
                &mk(None, None, Some("c-win"), Some(3 + REPEAT_WINDOW_STEPS))
            ),
            Decision::Allow
        );
        // Past `REPEAT_WINDOW_STEPS` (+16) returns normal outline, NOT repeat-read notice.
        match evaluate_workspace(
            &CURSOR,
            &mk(
                None,
                None,
                Some("c-win"),
                Some(3 + REPEAT_WINDOW_STEPS + REPEAT_WINDOW_STEPS + 1),
            ),
        ) {
            Decision::Deny { reason } => {
                assert!(
                    reason.contains("Justless outline of src/big.rs")
                        && !reason.contains("unchanged since step"),
                    "{reason}"
                );
            }
            Decision::Allow => panic!("expected fresh outline past repeat window"),
        }

        // 2. Same-size content edit (different digest, potentially identical mtime)
        //    must NEVER falsely return a repeat-read block.
        assert!(matches!(
            evaluate_workspace(&CURSOR, &mk(None, None, Some("c-mod"), Some(1))),
            Decision::Deny { .. }
        ));
        assert_eq!(
            evaluate_workspace(&CURSOR, &mk(None, None, Some("c-mod"), Some(2))),
            Decision::Allow
        );
        let v2_same_len = v1.replacen("deterministic padding", "DETERMINISTIC PADDING", 1);
        assert_eq!(v1.len(), v2_same_len.len());
        fs::write(&path, &v2_same_len).unwrap();
        match evaluate_workspace(&CURSOR, &mk(None, None, Some("c-mod"), Some(3))) {
            Decision::Deny { reason } => {
                assert!(
                    reason.contains("Justless outline of src/big.rs")
                        && !reason.contains("unchanged since step"),
                    "edited file must not falsely repeat-block: {reason}"
                );
            }
            Decision::Allow => panic!("expected fresh outline for edited file"),
        }
        assert_eq!(
            evaluate_workspace(&CURSOR, &mk(None, None, Some("c-mod"), Some(4))),
            Decision::Allow
        );

        // 3. Reverting back to v1 after reading v2 must NOT falsely match stale v1 entry.
        fs::write(&path, &v1).unwrap();
        match evaluate_workspace(&CURSOR, &mk(None, None, Some("c-mod"), Some(5))) {
            Decision::Deny { reason } => {
                assert!(
                    !reason.contains("unchanged since step"),
                    "reverted file must not falsely repeat-block: {reason}"
                );
            }
            Decision::Allow => panic!("expected fresh outline for reverted file"),
        }
        assert_eq!(
            evaluate_workspace(&CURSOR, &mk(None, None, Some("c-mod"), Some(6))),
            Decision::Allow
        );

        // 4. Changing only `mtime` (same content & size) must NOT falsely repeat-block.
        let bumped = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(bumped)
            .unwrap();
        match evaluate_workspace(&CURSOR, &mk(None, None, Some("c-mod"), Some(7))) {
            Decision::Deny { reason } => {
                assert!(
                    !reason.contains("unchanged since step"),
                    "touched file with new mtime must not falsely repeat-block: {reason}"
                );
            }
            Decision::Allow => panic!("expected outline after mtime bump"),
        }

        // 5. Ranged reads (`StartLine`/`EndLine`) on large files: exact 1-shot retry
        //    always succeeds cleanly and never deadlocks (both named & anonymous convs).
        for profile in [&AGY, &CURSOR, &GEMINI, &WINDSURF, &KIRO] {
            for (conv, start, end) in [
                (Some("c-range"), Some(1), Some(700)),
                (None, Some(1), Some(700)),
                (Some("c-open-end"), Some(100), None),
            ] {
                let req = mk(start, end, conv, Some(1));
                match evaluate_workspace(profile, &req) {
                    Decision::Deny { reason } => {
                        assert!(
                            reason.contains("Justless outline of src/big.rs lines"),
                            "{}: {reason}",
                            profile.state_dir
                        );
                    }
                    Decision::Allow => {
                        panic!("{} expected ranged outline deny", profile.state_dir)
                    }
                }
                let retry = mk(start, end, conv, Some(2));
                assert_eq!(
                    evaluate_workspace(profile, &retry),
                    Decision::Allow,
                    "{} ranged 1-shot retry must succeed without deadlocking",
                    profile.state_dir
                );
            }
        }
        // Ranged repeat within window notices `file:1-700`, retry allows, edit invalidates.
        match evaluate_workspace(&AGY, &mk(Some(1), Some(700), Some("c-range"), Some(4))) {
            Decision::Deny { reason } => {
                assert!(
                    reason.contains("src/big.rs:1-700 is unchanged since step 2"),
                    "{reason}"
                );
            }
            Decision::Allow => panic!("expected ranged repeat-read notice"),
        }
        assert_eq!(
            evaluate_workspace(&AGY, &mk(Some(1), Some(700), Some("c-range"), Some(5))),
            Decision::Allow
        );
        // Narrow ranged read (<= READ_WINDOW_LINES = 150) always passes through even
        // when `read_outline_lines` is set smaller.
        fs::write(ws.root.join(".justless.toml"), "read_outline_lines = 40\n").unwrap();
        assert_eq!(
            evaluate_workspace(&AGY, &mk(Some(1), Some(150), Some("c-narrow"), Some(1))),
            Decision::Allow
        );

        // 6. Nested `.git` repository file key isolation: reading `src/big.rs` in the
        //    outer repo must not collide with an identical `src/big.rs` in a nested repo.
        let nested_root = ws.root.join("subrepo");
        fs::create_dir_all(nested_root.join(".git")).unwrap();
        fs::create_dir_all(nested_root.join("src")).unwrap();
        fs::write(nested_root.join("src/big.rs"), &v1).unwrap();
        let nested_ws = ws.nested(nested_root);
        assert_eq!(state_file_key(&ws, &ws, "src/big.rs"), "src/big.rs");
        assert_eq!(
            state_file_key(&ws, &nested_ws, "src/big.rs"),
            "subrepo/src/big.rs"
        );
        let nested_req = WorkspaceRead {
            base_ws: &ws,
            file_ws: &nested_ws,
            file: "src/big.rs",
            start_line: Some(1),
            end_line: Some(700),
            conv_id: Some("c-range"),
            step_idx: Some(6),
        };
        match evaluate_workspace(&AGY, &nested_req) {
            Decision::Deny { reason } => {
                assert!(
                    !reason.contains("unchanged since step"),
                    "nested repo read must not collide with outer repo entry: {reason}"
                );
            }
            Decision::Allow => panic!("expected fresh outline for nested repo file"),
        }
    }

    #[test]
    fn wave28_outline_formats_outline_cleanly_and_retry_allows() {
        let (_temp, ws) = temp_workspace();

        // 1. OpenAPI 3.1 YAML (>600 lines, >8KB)
        let mut openapi =
            String::from("openapi: 3.1.0\ninfo:\n  title: Ledger API\n  version: 1.0.0\npaths:\n");
        for i in 0..45 {
            openapi.push_str(&format!(
                "  /v1/orders/{i}:\n\
                 \x20   get:\n\
                 \x20     operationId: getOrder{i}\n\
                 \x20     summary: Fetch order {i}\n\
                 \x20     parameters:\n\
                 \x20       - name: include_items\n\
                 \x20         in: query\n\
                 \x20         required: false\n\
                 \x20         schema:\n\
                 \x20           type: boolean\n\
                 \x20     responses:\n\
                 \x20       '200':\n\
                 \x20         description: Order {i} details payload\n\
                 \x20         content:\n\
                 \x20           application/json:\n\
                 \x20             schema:\n\
                 \x20               $ref: '#/components/schemas/Order{i}'\n"
            ));
        }
        openapi.push_str("components:\n  schemas:\n    Order0:\n      type: object\n");

        // 2. GitLab CI `.gitlab-ci.yml` (>600 lines, >8KB)
        let mut gitlab = String::from("stages:\n  - lint\n  - test\n  - package\n\n");
        for i in 0..45 {
            gitlab.push_str(&format!(
                "job_check_{i:02}:\n\
                 \x20 stage: test\n\
                 \x20 image: rust:1.91-slim\n\
                 \x20 variables:\n\
                 \x20   CARGO_TERM_COLOR: always\n\
                 \x20   RUST_BACKTRACE: '1'\n\
                 \x20 before_script:\n\
                 \x20   - rustc --version\n\
                 \x20   - cargo --version\n\
                 \x20 script:\n\
                 \x20   - cargo test --package crate_{i:02} --locked\n\
                 \x20   - cargo clippy --package crate_{i:02} --all-targets\n\
                 \x20 rules:\n\
                 \x20   - if: '$CI_PIPELINE_SOURCE == \"merge_request_event\"'\n\
                 \x20   - if: '$CI_COMMIT_BRANCH == $CI_DEFAULT_BRANCH'\n\n"
            ));
        }

        // 3. GitHub Actions `.github/workflows/ci.yml` (>600 lines, >8KB)
        let mut gha = String::from(
            "name: CI\non:\n  push:\n    branches: [main]\n  pull_request:\n\njobs:\n",
        );
        for i in 0..35 {
            gha.push_str(&format!(
                "  verify_{i:02}:\n\
                 \x20   runs-on: ubuntu-latest\n\
                 \x20   timeout-minutes: 15\n\
                 \x20   steps:\n\
                 \x20     - name: Checkout repository\n\
                 \x20       uses: actions/checkout@v4\n\
                 \x20     - name: Install Rust toolchain\n\
                 \x20       uses: dtolnay/rust-toolchain@stable\n\
                 \x20     - name: Build module {i:02}\n\
                 \x20       run: |\n\
                 \x20         cargo check --package mod_{i:02} --locked\n\
                 \x20         cargo clippy --package mod_{i:02} --all-targets\n\
                 \x20     - name: Run test suite {i:02}\n\
                 \x20       run: |\n\
                 \x20         cargo test --package mod_{i:02} --locked\n\
                 \x20         echo \"completed verification for module {i:02}\"\n\n"
            ));
        }

        // 4. Justfile (>600 lines, >8KB)
        let mut justfile = String::from("set shell := [\"sh\", \"-eu\", \"-c\"]\n\n");
        for i in 0..45 {
            justfile.push_str(&format!(
                "# Verify package {i:02} build and tests\n\
                 verify-pkg-{i:02} target=\"debug\":\n\
                 \x20   @echo \"checking package {i:02} ({{{{target}}}})\"\n\
                 \x20   cargo fmt --all -- --check\n\
                 \x20   cargo check --package pkg_{i:02} --locked\n\
                 \x20   cargo clippy --package pkg_{i:02} --all-targets -- -D warnings\n\
                 \x20   cargo test --package pkg_{i:02} --locked\n\
                 \x20   @echo \"package {i:02} step 1 ok\"\n\
                 \x20   @echo \"package {i:02} step 2 ok\"\n\
                 \x20   @echo \"package {i:02} step 3 ok\"\n\
                 \x20   @echo \"package {i:02} step 4 ok\"\n\
                 \x20   @echo \"package {i:02} step 5 ok\"\n\
                 \x20   @echo \"package {i:02} step 6 ok\"\n\
                 \x20   @echo \"package {i:02} step 7 ok\"\n\
                 \x20   @echo \"package {i:02} done\"\n\n"
            ));
        }

        // 5. SQL `schema.sql` (>600 lines, >8KB)
        let mut sql = String::from("-- Core ledger schema\n\n");
        for i in 0..45 {
            sql.push_str(&format!(
                "CREATE TABLE ledger_entries_{i:02} (\n\
                 \x20   id BIGINT PRIMARY KEY,\n\
                 \x20   account_id BIGINT NOT NULL,\n\
                 \x20   tenant_id UUID NOT NULL,\n\
                 \x20   currency_code CHAR(3) NOT NULL,\n\
                 \x20   amount_cents BIGINT NOT NULL,\n\
                 \x20   balance_after BIGINT NOT NULL,\n\
                 \x20   reference_key TEXT NOT NULL,\n\
                 \x20   status TEXT NOT NULL DEFAULT 'posted',\n\
                 \x20   metadata JSONB NOT NULL DEFAULT '{{}}'::jsonb,\n\
                 \x20   created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),\n\
                 \x20   updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()\n\
                 );\n\n\
                 CREATE INDEX idx_ledger_entries_{i:02}_account ON ledger_entries_{i:02} (account_id, created_at);\n\n"
            ));
        }

        let cases = [
            ("openapi.yaml", openapi, "GET /v1/orders/0"),
            (".gitlab-ci.yml", gitlab, "job_check_00"),
            (".github/workflows/ci.yml", gha, "verify_00"),
            ("Justfile", justfile, "verify-pkg-00"),
            ("schema.sql", sql, "ledger_entries_00"),
        ];

        for (rel, content, expected_symbol) in cases {
            assert!(
                content.lines().count() > 600 && content.len() > 8_192,
                "{rel} fixture must exceed default outline thresholds ({} lines, {} bytes)",
                content.lines().count(),
                content.len()
            );
            let full = ws.root.join(rel);
            if let Some(parent) = full.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&full, &content).unwrap();

            let req = WorkspaceRead {
                base_ws: &ws,
                file_ws: &ws,
                file: rel,
                start_line: None,
                end_line: None,
                conv_id: Some("conv-wave28"),
                step_idx: Some(1),
            };
            match evaluate_workspace(&CURSOR, &req) {
                Decision::Deny { reason } => {
                    assert!(
                        reason.contains(&format!("Justless outline of {rel}")),
                        "{rel}: {reason}"
                    );
                    assert!(
                        reason.contains(expected_symbol),
                        "{rel} missing `{expected_symbol}` in outline:\n{reason}"
                    );
                }
                Decision::Allow => panic!("expected read_gate outline for `{rel}`"),
            }
            // Exact 1-shot retry immediately allows.
            let retry = WorkspaceRead {
                step_idx: Some(2),
                ..req
            };
            assert_eq!(
                evaluate_workspace(&CURSOR, &retry),
                Decision::Allow,
                "1-shot retry must allow `{rel}`"
            );
        }
    }

    #[test]
    fn expanded_secret_read_paths_fail_open_and_wave31_non_secret_configs_outline() {
        let (_temp, ws) = temp_workspace();

        // 1. Direct unit matrix for `is_secret_read_path`: all sensitive credential/state/tfvars
        //    files match (including Windows paths & mixed case), while non-secret infra/API/code
        //    files and public SSH keys stay allowed.
        for secret in [
            ".env",
            ".env.local",
            ".env.production",
            "certs/server.pem",
            "tls/private.key",
            "certs/client.p12",
            "certs/bundle.pfx",
            "keys/id_rsa",
            "keys/id_rsa_prod",
            "keys/id_rsa-deploy",
            "keys/id_ed25519",
            "keys/id_ed25519_work",
            "keys/ID_ED25519-CI",
            ".npmrc",
            ".pypirc",
            ".netrc",
            "terraform.tfstate",
            "infra/terraform.tfstate.backup",
            "infra/prod.tfstate",
            "infra/prod.tfstate.1700000000.backup",
            "terraform.tfvars",
            "env/prod.tfvars",
            "env/prod.auto.tfvars",
            "env/prod.tfvars.json",
            "env/PROD.AUTO.TFVARS.JSON",
            "kubeconfig",
            "k8s/kubeconfig.yaml",
            "k8s/kubeconfig-prod.yml",
            "k8s/cluster.kubeconfig",
            ".kube/config",
            "credentials.json",
            "gcp/credentials.json",
            "gcp/application_default_credentials.json",
            "gcp/service-account.json",
            "gcp/service-account-prod.json",
            "gcp/billing-service-account.json",
            "gcp/service_account_key.json",
            ".aws/credentials",
            ".docker/config.json",
            r"C:\infra\prod.auto.tfvars",
            r"C:\infra\terraform.tfstate.backup",
            r"C:\Users\dev\.docker\config.json",
        ] {
            assert!(
                is_secret_read_path(Path::new(secret)),
                "must guard secret read path `{secret}`"
            );
        }
        for allowed in [
            "main.tf",
            "infra/variables.tf",
            "infra/outputs.tf",
            "infra/providers.tofu",
            "infra/terragrunt.hcl",
            "asyncapi.yaml",
            "events/asyncapi.json",
            "docker-compose.yml",
            "compose.prod.yaml",
            "openapi.yaml",
            "Dockerfile",
            "package.json",
            "src/kubeconfig.go",
            "src/kubeconfig.rs",
            "src/credentials.rs",
            "keys/id_rsa.pub",
            "keys/id_ed25519.pub",
        ] {
            assert!(
                !is_secret_read_path(Path::new(allowed)),
                "must NOT falsely guard `{allowed}`"
            );
        }

        // 2. End-to-end native read gating on large plain-value secret files (no vendor token
        //    prefixes) fails open across all 5 profiles and outside-workspace reads, creating
        //    zero `.justless/` state.
        let mut big_tfvars = String::new();
        let mut big_json = String::from("{\n");
        for i in 0..700 {
            big_tfvars.push_str(&format!("setting_{i:04} = \"plain-val-{i:04}\"\n"));
            let comma = if i + 1 == 700 { "" } else { "," };
            big_json.push_str(&format!(
                "  \"entry_{i:04}\": \"plain-val-{i:04}\"{comma}\n"
            ));
        }
        big_json.push_str("}\n");
        assert!(big_tfvars.len() > 16_000 && big_json.len() > 16_000);

        for (rel, body) in [
            ("infra/prod.tfvars", big_tfvars.as_str()),
            ("infra/prod.auto.tfvars", big_tfvars.as_str()),
            ("infra/prod.tfvars.json", big_json.as_str()),
            ("infra/terraform.tfstate", big_json.as_str()),
            ("infra/terraform.tfstate.backup", big_json.as_str()),
            ("k8s/kubeconfig", big_tfvars.as_str()),
            ("k8s/kubeconfig.yaml", big_tfvars.as_str()),
            ("gcp/credentials.json", big_json.as_str()),
            ("gcp/service-account-prod.json", big_json.as_str()),
            ("keys/id_rsa_deploy", big_tfvars.as_str()),
            ("keys/id_ed25519-ci", big_tfvars.as_str()),
            (".pypirc", big_tfvars.as_str()),
            (".docker/config.json", big_json.as_str()),
            ("certs/client.p12", big_tfvars.as_str()),
            ("certs/bundle.pfx", big_tfvars.as_str()),
        ] {
            let full = ws.root.join(rel);
            if let Some(parent) = full.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&full, body).unwrap();
            assert!(
                prepare_outline(&ws, rel, body).is_none(),
                "prepare_outline must refuse `{rel}`"
            );
            for profile in [&AGY, &CURSOR, &GEMINI, &WINDSURF, &KIRO] {
                let req = WorkspaceRead {
                    base_ws: &ws,
                    file_ws: &ws,
                    file: rel,
                    start_line: None,
                    end_line: None,
                    conv_id: Some("conv-w33-secrets"),
                    step_idx: Some(1),
                };
                assert_eq!(
                    evaluate_workspace(profile, &req),
                    Decision::Allow,
                    "{} must fail open on `{rel}`",
                    profile.state_dir
                );
            }
        }
        assert!(
            !ws.state.exists(),
            "secret-path native reads must never create .justless/"
        );

        let outside_dir = tempfile::tempdir().unwrap();
        let outside_base = outside_dir.path().canonicalize().unwrap();
        for (rel, body) in [
            ("prod.auto.tfvars", big_tfvars.as_str()),
            ("prod.tfvars.json", big_json.as_str()),
            ("terraform.tfstate", big_json.as_str()),
            ("kubeconfig", big_tfvars.as_str()),
            ("service-account-prod.json", big_json.as_str()),
        ] {
            let full = outside_base.join(rel);
            fs::write(&full, body).unwrap();
            assert_eq!(
                evaluate_outside(&AGY, &ws, &full, &full, Some("conv-outside-w33")),
                Decision::Allow,
                "evaluate_outside must fail open on `{rel}`"
            );
        }
        assert!(!ws.state.exists());

        // 3. Wave 31-4 non-secret infra/API configs (`asyncapi.yaml`, `docker-compose.yml`,
        //    `main.tf`) outline cleanly across all 5 read-gate profiles with 1-shot retry bypass.
        let mut asyncapi = String::from(
            "asyncapi: 2.6.0\ninfo:\n  title: Order Events\n  version: 1.0.0\nchannels:\n",
        );
        for i in 0..45 {
            asyncapi.push_str(&format!(
                "  orders/v1/topic_{i:02}:\n\
                 \x20   description: Order lifecycle stream {i:02}\n\
                 \x20   publish:\n\
                 \x20     operationId: publishOrder{i:02}\n\
                 \x20     summary: Emit order event {i:02}\n\
                 \x20     message:\n\
                 \x20       name: OrderEvent{i:02}\n\
                 \x20       contentType: application/json\n\
                 \x20       payload:\n\
                 \x20         type: object\n\
                 \x20         properties:\n\
                 \x20           orderId:\n\
                 \x20             type: string\n\
                 \x20           amountCents:\n\
                 \x20             type: integer\n"
            ));
        }

        let mut compose = String::from("services:\n");
        for i in 0..45 {
            compose.push_str(&format!(
                "  worker_{i:02}:\n\
                 \x20   image: ghcr.io/acme/worker:{i}.0.0\n\
                 \x20   restart: unless-stopped\n\
                 \x20   ports:\n\
                 \x20     - \"{}:8080\"\n\
                 \x20   environment:\n\
                 \x20     APP_ENV: production\n\
                 \x20     LOG_LEVEL: info\n\
                 \x20     WORKER_POOL: pool_{i:02}\n\
                 \x20   healthcheck:\n\
                 \x20     test: [\"CMD\", \"curl\", \"-f\", \"http://localhost:8080/health\"]\n\
                 \x20     interval: 30s\n\
                 \x20     timeout: 5s\n\
                 \x20     retries: 3\n\
                 \x20   networks:\n\
                 \x20     - backend\n",
                8100 + i
            ));
        }
        compose.push_str("networks:\n  backend:\n    driver: bridge\n");

        let mut main_tf = String::from(
            "terraform {\n  required_version = \">= 1.6.0\"\n}\n\nprovider \"aws\" {\n  region = \"us-east-1\"\n}\n\n",
        );
        for i in 0..45 {
            main_tf.push_str(&format!(
                "resource \"aws_s3_bucket\" \"archive_{i:02}\" {{\n\
                 \x20 bucket        = \"acme-archive-bucket-{i:02}\"\n\
                 \x20 force_destroy = false\n\
                 \x20 tags = {{\n\
                 \x20   Environment = \"production\"\n\
                 \x20   Service     = \"ledger\"\n\
                 \x20   Shard       = \"shard-{i:02}\"\n\
                 \x20   Owner       = \"platform\"\n\
                 \x20   ManagedBy   = \"terraform\"\n\
                 \x20   CostCenter  = \"eng-{i:02}\"\n\
                 \x20   Tier        = \"standard\"\n\
                 \x20   Retention   = \"365d\"\n\
                 \x20 }}\n\
                 }}\n\n"
            ));
        }

        for (rel, content, expected_symbol) in [
            (
                "asyncapi.yaml",
                asyncapi,
                "operation publish orders/v1/topic_00",
            ),
            ("docker-compose.yml", compose, "service.worker_00"),
            ("main.tf", main_tf, "aws_s3_bucket.archive_00"),
        ] {
            assert!(
                content.lines().count() > 600 && content.len() > 8_192,
                "{rel} fixture too small ({} lines, {} bytes)",
                content.lines().count(),
                content.len()
            );
            fs::write(ws.root.join(rel), &content).unwrap();

            for profile in [&AGY, &CURSOR, &GEMINI, &WINDSURF, &KIRO] {
                let conv = format!("conv-w31-{}", profile.state_dir);
                let req = WorkspaceRead {
                    base_ws: &ws,
                    file_ws: &ws,
                    file: rel,
                    start_line: None,
                    end_line: None,
                    conv_id: Some(&conv),
                    step_idx: Some(1),
                };
                match evaluate_workspace(profile, &req) {
                    Decision::Deny { reason } => {
                        assert!(
                            reason.contains(&format!("Justless outline of {rel}")),
                            "{} {rel}: {reason}",
                            profile.state_dir
                        );
                        assert!(
                            reason.contains(expected_symbol),
                            "{} {rel} missing `{expected_symbol}`:\n{reason}",
                            profile.state_dir
                        );
                        assert!(reason.len() < content.len(), "{rel}: {reason}");
                    }
                    Decision::Allow => {
                        panic!(
                            "{} expected read_gate outline for `{rel}`",
                            profile.state_dir
                        )
                    }
                }
                let retry = WorkspaceRead {
                    step_idx: Some(2),
                    ..req
                };
                assert_eq!(
                    evaluate_workspace(profile, &retry),
                    Decision::Allow,
                    "{} 1-shot retry must allow `{rel}`",
                    profile.state_dir
                );
            }

            // Outside-workspace large non-secret Wave 31-4 configs also outline cleanly.
            let outside_file = outside_base.join(rel);
            fs::write(&outside_file, &content).unwrap();
            match evaluate_outside(&CURSOR, &ws, &outside_file, &outside_file, Some("conv-o")) {
                Decision::Deny { reason } => {
                    assert!(
                        reason.contains(expected_symbol),
                        "outside {rel} missing `{expected_symbol}`:\n{reason}"
                    );
                }
                Decision::Allow => panic!("expected outside outline for `{rel}`"),
            }
            assert_eq!(
                evaluate_outside(&CURSOR, &ws, &outside_file, &outside_file, Some("conv-o")),
                Decision::Allow,
                "outside 1-shot retry must allow `{rel}`"
            );
        }
    }

    #[test]
    fn wave34_k8s_secret_safety_and_makefile_package_json_k8s_outlines() {
        let (_temp, ws) = temp_workspace();
        let outside_dir = tempfile::tempdir().unwrap();
        let outside_base = outside_dir.path().canonicalize().unwrap();

        // 1. Path guard covers `*secret*.yaml` / `*secret*.yml` / `secrets.yaml` while leaving
        //    non-secret K8s manifests, Makefiles, `package.json`, and source files allowed.
        for secret in [
            "secrets.yaml",
            "secrets.yml",
            "k8s/secrets.yaml",
            "k8s/SECRETS.YML",
            "deploy/app-secret.yaml",
            "deploy/db_secret.yml",
            "charts/app/templates/secret.yaml",
            "k8s/sealed-secret.yaml",
            "k8s/external-secret.yml",
            r"C:\k8s\prod-secrets.yaml",
        ] {
            assert!(
                is_secret_read_path(Path::new(secret)),
                "must guard secret yaml path `{secret}`"
            );
        }
        for allowed in [
            "k8s/deploy.yaml",
            "k8s/deployment.yaml",
            "k8s/service.yml",
            "k8s/ingress.yaml",
            "k8s/hpa.yaml",
            "Makefile",
            "GNUmakefile",
            "build/rules.mk",
            "package.json",
            "src/secret.rs",
            "docs/secrets.md",
        ] {
            assert!(
                !is_secret_read_path(Path::new(allowed)),
                "must NOT falsely guard `{allowed}`"
            );
        }

        // 2. Content guard detects Kubernetes Secret-like manifests across single-doc,
        //    multi-doc, List items, flow YAML, multiline `kind:`, explicit `? kind`,
        //    escaped scalars, and aliases — without false positives on non-secret manifests
        //    that reference `secretName:` / `secretKeyRef:` or OpenAPI `kind:` properties.
        for (path, body) in [
            (
                "k8s/bundle.yaml",
                "apiVersion: v1\nkind: Secret\nmetadata:\n  name: app-creds\ndata:\n  db_user: YWRtaW4=\n",
            ),
            (
                "k8s/bundle.yml",
                "apiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: web\n---\napiVersion: v1\nkind: Secret\nmetadata:\n  name: app-creds\n",
            ),
            (
                "k8s/list.yaml",
                "apiVersion: v1\nkind: List\nitems:\n  - apiVersion: v1\n    kind: Secret\n    metadata:\n      name: item-creds\n",
            ),
            (
                "k8s/sl.yaml",
                "apiVersion: v1\nkind: SecretList\nitems: []\n",
            ),
            (
                "k8s/sealed.yaml",
                "apiVersion: bitnami.com/v1alpha1\nkind: SealedSecret\nmetadata:\n  name: sealed\n",
            ),
            (
                "k8s/ext.yaml",
                "apiVersion: external-secrets.io/v1beta1\nkind: ExternalSecret\nmetadata:\n  name: ext\n",
            ),
            (
                "k8s/quoted.yaml",
                "apiVersion: v1\nkind: \"Secret\" # prod\nmetadata:\n  name: quoted\n",
            ),
            (
                "k8s/single.yaml",
                "apiVersion: v1\nkind: 'Secret' # prod\nmetadata:\n  name: single\n",
            ),
            (
                "k8s/flow.yaml",
                "{apiVersion: v1, kind: Secret, metadata: {name: flow}}\n",
            ),
            (
                "k8s/multiline.yaml",
                "apiVersion: v1\nkind:\n  Secret\nmetadata:\n  name: multi\n",
            ),
            (
                "k8s/explicit.yaml",
                "apiVersion: v1\n? kind\n: Secret\nmetadata:\n  name: exp\n",
            ),
            (
                "k8s/escaped.yaml",
                "apiVersion: v1\nkind: \"Sec\\u0072et\"\nmetadata:\n  name: esc\n",
            ),
            (
                "k8s/alias.yaml",
                "apiVersion: v1\nkind: *secret_kind\nmetadata:\n  name: alias\n",
            ),
        ] {
            assert!(
                is_k8s_secret_manifest(Path::new(path), body),
                "must detect K8s secret manifest in `{path}`"
            );
        }
        for (path, body) in [
            (
                "k8s/deploy.yaml",
                "apiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: web\nspec:\n  template:\n    spec:\n      volumes:\n        - name: creds\n          secret:\n            secretName: app-secret\n",
            ),
            (
                "k8s/ingress.yaml",
                "apiVersion: networking.k8s.io/v1\nkind: Ingress\nmetadata:\n  name: web\nspec:\n  tls:\n    - secretName: tls-cert\n",
            ),
            (
                "k8s/comment.yaml",
                "# kind: Secret\napiVersion: v1\nkind: ConfigMap\nmetadata:\n  name: cfg\n",
            ),
            (
                "openapi.yaml",
                "openapi: 3.1.0\ncomponents:\n  schemas:\n    Item:\n      properties:\n        kind:\n          description: describes the kind of secret\n          type: string\n",
            ),
            ("src/lib.rs", "const DOC: &str = \"kind: Secret\";\n"),
        ] {
            assert!(
                !is_k8s_secret_manifest(Path::new(path), body),
                "must NOT falsely flag `{path}` as a K8s secret manifest"
            );
        }

        // 3. End-to-end K8s Secret safety (plain base64 entries without vendor token prefixes
        //    so `redact::for_run` does NOT fire — path & manifest guards must protect them):
        //    both `*secret*.yaml` paths and innocent filenames containing `kind: Secret`
        //    (single-doc and multi-doc) fail open across all 5 read-gate profiles and outside
        //    reads, creating ZERO `.justless/` state.
        let mut single_secret = String::from(
            "apiVersion: v1\nkind: Secret\nmetadata:\n  name: app-credentials\n  namespace: prod\ntype: Opaque\ndata:\n",
        );
        for i in 0..660 {
            single_secret.push_str(&format!("  entry_{i:04}: dGVzdC12YWx1ZS0{i:04}\n"));
        }
        let mut multi_doc_with_secret = String::from(
            "apiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: web\n  namespace: prod\nspec:\n  replicas: 3\n  template:\n    spec:\n      containers:\n        - name: web\n          image: ghcr.io/acme/web:1.0.0\n---\n",
        );
        multi_doc_with_secret.push_str(&single_secret);
        assert!(single_secret.len() > 16_000 && single_secret.lines().count() > 650);

        for (rel, body) in [
            ("k8s/secrets.yaml", single_secret.as_str()),
            ("k8s/app-secret.yml", single_secret.as_str()),
            ("k8s/bundle.yaml", single_secret.as_str()),
            ("k8s/all.yaml", multi_doc_with_secret.as_str()),
        ] {
            let full = ws.root.join(rel);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(&full, body).unwrap();
            assert!(
                prepare_outline(&ws, rel, body).is_none(),
                "prepare_outline must reject `{rel}`"
            );
            for profile in [&AGY, &CURSOR, &GEMINI, &WINDSURF, &KIRO] {
                for (start, end, step) in [(None, None, Some(1)), (Some(1), Some(650), Some(2))] {
                    let req = WorkspaceRead {
                        base_ws: &ws,
                        file_ws: &ws,
                        file: rel,
                        start_line: start,
                        end_line: end,
                        conv_id: Some("conv-w34-k8s-secret"),
                        step_idx: step,
                    };
                    assert_eq!(
                        evaluate_workspace(profile, &req),
                        Decision::Allow,
                        "{} must fail open on `{rel}` ({start:?}..{end:?})",
                        profile.state_dir
                    );
                }
            }
            let outside_file = outside_base.join(Path::new(rel).file_name().unwrap());
            fs::write(&outside_file, body).unwrap();
            assert_eq!(
                evaluate_outside(
                    &AGY,
                    &ws,
                    &outside_file,
                    &outside_file,
                    Some("conv-out-secret")
                ),
                Decision::Allow,
                "evaluate_outside must fail open on `{rel}`"
            );
        }
        assert!(
            !ws.state.exists(),
            "K8s secret native reads must never create .justless/ or cache state"
        );

        // 4. Wave 34 non-secret configs (`Makefile`, `GNUmakefile`, `build/rules.mk`, large
        //    `package.json`, and K8s `Deployment`/`Service`/`Ingress`/`HPA` `k8s/deploy.yaml`)
        //    outline cleanly across all 5 read-gate profiles + outside reads with 1-shot retry.
        let mut makefile = String::from(
            "SHELL := /usr/bin/env bash\nCARGO ?= cargo\n\n.PHONY: all build test check\n\n",
        );
        for i in 0..45 {
            makefile.push_str(&format!(
                "# Build and verify component {i:02}\n\
                 target-{i:02}: ## Run verification steps for component {i:02}\n\
                 \t@echo \"checking component {i:02}\"\n\
                 \t$(CARGO) check --package comp_{i:02} --locked\n\
                 \t$(CARGO) clippy --package comp_{i:02} --all-targets -- -D warnings\n\
                 \t$(CARGO) test --package comp_{i:02} --locked\n\
                 \t@echo \"component {i:02} step 1 ok\"\n\
                 \t@echo \"component {i:02} step 2 ok\"\n\
                 \t@echo \"component {i:02} step 3 ok\"\n\
                 \t@echo \"component {i:02} step 4 ok\"\n\
                 \t@echo \"component {i:02} step 5 ok\"\n\
                 \t@echo \"component {i:02} step 6 ok\"\n\
                 \t@echo \"component {i:02} step 7 ok\"\n\
                 \t@echo \"component {i:02} done\"\n\n"
            ));
        }

        let mut pkg_json = String::from(
            "{\n  \"name\": \"@acme/platform\",\n  \"version\": \"2.4.0\",\n  \"type\": \"module\",\n  \"scripts\": {\n",
        );
        for i in 0..220 {
            let comma = if i + 1 == 220 { "" } else { "," };
            pkg_json.push_str(&format!(
                "    \"verify:pkg-{i:03}\": \"pnpm --filter @acme/pkg-{i:03} run build && pnpm --filter @acme/pkg-{i:03} run test\"{comma}\n"
            ));
        }
        pkg_json.push_str("  },\n  \"exports\": {\n");
        for i in 0..120 {
            let comma = if i + 1 == 120 { "" } else { "," };
            pkg_json.push_str(&format!(
                "    \"./mod-{i:03}\": \"./dist/mod-{i:03}.js\"{comma}\n"
            ));
        }
        pkg_json.push_str("  },\n  \"dependencies\": {\n");
        for i in 0..220 {
            let comma = if i + 1 == 220 { "" } else { "," };
            pkg_json.push_str(&format!("    \"@acme/dep-{i:03}\": \"^1.{i}.0\"{comma}\n"));
        }
        pkg_json.push_str("  },\n  \"devDependencies\": {\n");
        for i in 0..120 {
            let comma = if i + 1 == 120 { "" } else { "," };
            pkg_json.push_str(&format!(
                "    \"@types/tool-{i:03}\": \"^2.{i}.0\"{comma}\n"
            ));
        }
        pkg_json.push_str("  }\n}\n");

        let mut k8s_deploy = String::new();
        for i in 0..14 {
            if i > 0 {
                k8s_deploy.push_str("---\n");
            }
            k8s_deploy.push_str(&format!(
                "apiVersion: apps/v1\n\
                 kind: Deployment\n\
                 metadata:\n\
                 \x20 name: svc-{i:02}\n\
                 \x20 namespace: prod\n\
                 spec:\n\
                 \x20 replicas: 3\n\
                 \x20 selector:\n\
                 \x20   matchLabels:\n\
                 \x20     app: svc-{i:02}\n\
                 \x20 template:\n\
                 \x20   metadata:\n\
                 \x20     labels:\n\
                 \x20       app: svc-{i:02}\n\
                 \x20   spec:\n\
                 \x20     containers:\n\
                 \x20       - name: api\n\
                 \x20         image: ghcr.io/acme/svc-{i:02}:1.4.2\n\
                 \x20         ports:\n\
                 \x20           - containerPort: 8080\n\
                 \x20         envFrom:\n\
                 \x20           - secretRef:\n\
                 \x20               name: svc-{i:02}-env\n\
                 ---\n\
                 apiVersion: v1\n\
                 kind: Service\n\
                 metadata:\n\
                 \x20 name: svc-{i:02}\n\
                 \x20 namespace: prod\n\
                 spec:\n\
                 \x20 type: ClusterIP\n\
                 \x20 selector:\n\
                 \x20   app: svc-{i:02}\n\
                 \x20 ports:\n\
                 \x20   - port: 80\n\
                 \x20     targetPort: 8080\n\
                 ---\n\
                 apiVersion: networking.k8s.io/v1\n\
                 kind: Ingress\n\
                 metadata:\n\
                 \x20 name: svc-{i:02}-ing\n\
                 \x20 namespace: prod\n\
                 spec:\n\
                 \x20 tls:\n\
                 \x20   - hosts:\n\
                 \x20       - svc-{i:02}.example.test\n\
                 \x20 rules:\n\
                 \x20   - host: svc-{i:02}.example.test\n\
                 \x20     http:\n\
                 \x20       paths:\n\
                 \x20         - path: /\n\
                 \x20           pathType: Prefix\n\
                 ---\n\
                 apiVersion: autoscaling/v2\n\
                 kind: HorizontalPodAutoscaler\n\
                 metadata:\n\
                 \x20 name: svc-{i:02}-hpa\n\
                 \x20 namespace: prod\n\
                 spec:\n\
                 \x20 scaleTargetRef:\n\
                 \x20   apiVersion: apps/v1\n\
                 \x20   kind: Deployment\n\
                 \x20   name: svc-{i:02}\n\
                 \x20 minReplicas: 2\n\
                 \x20 maxReplicas: 10\n"
            ));
        }

        for (rel, content, expected_symbols) in [
            ("Makefile", makefile.as_str(), &["target-00"][..]),
            ("GNUmakefile", makefile.as_str(), &["target-00"][..]),
            ("build/rules.mk", makefile.as_str(), &["target-00"][..]),
            (
                "package.json",
                pkg_json.as_str(),
                &[
                    "@acme/platform",
                    "section scripts [220 scripts]",
                    "deps dependencies [220: @acme/dep-000",
                ][..],
            ),
            (
                "k8s/deploy.yaml",
                k8s_deploy.as_str(),
                &["deployment", "service", "ingress", "hpa", "prod/svc-00"][..],
            ),
        ] {
            assert!(
                content.lines().count() > 600 && content.len() > 8_192,
                "{rel} fixture too small ({} lines, {} bytes)",
                content.lines().count(),
                content.len()
            );
            let full = ws.root.join(rel);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(&full, content).unwrap();

            for profile in [&AGY, &CURSOR, &GEMINI, &WINDSURF, &KIRO] {
                let conv = format!("conv-w34-{}", profile.state_dir);
                let req = WorkspaceRead {
                    base_ws: &ws,
                    file_ws: &ws,
                    file: rel,
                    start_line: None,
                    end_line: None,
                    conv_id: Some(&conv),
                    step_idx: Some(1),
                };
                match evaluate_workspace(profile, &req) {
                    Decision::Deny { reason } => {
                        assert!(
                            reason.contains(&format!("Justless outline of {rel}")),
                            "{} {rel}: {reason}",
                            profile.state_dir
                        );
                        for sym in expected_symbols {
                            assert!(
                                reason.contains(sym),
                                "{} {rel} missing `{sym}`:\n{reason}",
                                profile.state_dir
                            );
                        }
                        assert!(reason.len() < content.len(), "{rel}: {reason}");
                    }
                    Decision::Allow => {
                        panic!(
                            "{} expected read_gate outline for `{rel}`",
                            profile.state_dir
                        );
                    }
                }
                let retry = WorkspaceRead {
                    step_idx: Some(2),
                    ..req
                };
                assert_eq!(
                    evaluate_workspace(profile, &retry),
                    Decision::Allow,
                    "{} 1-shot retry must allow `{rel}`",
                    profile.state_dir
                );
            }

            let outside_file = outside_base.join(Path::new(rel).file_name().unwrap());
            fs::write(&outside_file, content).unwrap();
            match evaluate_outside(
                &CURSOR,
                &ws,
                &outside_file,
                &outside_file,
                Some("conv-out-w34"),
            ) {
                Decision::Deny { reason } => {
                    for sym in expected_symbols {
                        assert!(
                            reason.contains(sym),
                            "outside {rel} missing `{sym}`:\n{reason}"
                        );
                    }
                }
                Decision::Allow => panic!("expected outside outline for `{rel}`"),
            }
            assert_eq!(
                evaluate_outside(
                    &CURSOR,
                    &ws,
                    &outside_file,
                    &outside_file,
                    Some("conv-out-w34")
                ),
                Decision::Allow,
                "outside 1-shot retry must allow `{rel}`"
            );
        }
    }

    #[test]
    fn p0_yaml12_flow_json_k8s_secrets_and_tfvars_tfstate_secret_json_paths() {
        let (_temp, ws) = temp_workspace();
        let outside_dir = tempfile::tempdir().unwrap();
        let outside_base = outside_dir.path().canonicalize().unwrap();

        // 1. `is_secret_read_path` guards `*secret*.json`, `*.tfvars.*`, and `*.tfstate.*`.
        for secret in [
            "secret.json",
            "k8s/secrets.json",
            "deploy/k8s-secret.json",
            "deploy/PROD_SECRETS.JSON",
            "k8s/sealed-secret.json",
            "infra/prod.tfvars.bak",
            "infra/prod.auto.tfvars.old",
            "infra/.tfvars.bak",
            "infra/prod.tfstate.bak",
            "infra/.tfstate.backup",
            r"C:\infra\prod.tfvars.bak",
            r"C:\k8s\app-secret.json",
        ] {
            assert!(
                is_secret_read_path(Path::new(secret)),
                "must guard secret path `{secret}`"
            );
        }
        for allowed in [
            "package.json",
            "k8s/deploy.json",
            "openapi.json",
            "src/tfvars.rs",
            "src/secret.rs",
        ] {
            assert!(
                !is_secret_read_path(Path::new(allowed)),
                "must NOT falsely guard `{allowed}`"
            );
        }

        // 2. YAML 1.2 JSON-style flow mappings & `.json` Kubernetes Secret manifests.
        for (path, body) in [
            (
                "k8s/flow.yaml",
                r#"{"apiVersion":"v1","kind":"Secret","data":{"db_pass":"c2VjcmV0"}}"#,
            ),
            (
                "k8s/flow-single.yml",
                "{'apiVersion':'v1','kind':'Secret','data':{'db_pass':'c2VjcmV0'}}\n",
            ),
            (
                "k8s/flow-list.yaml",
                r#"{"apiVersion":"v1","kind":"SecretList","items":[]}"#,
            ),
            (
                "k8s/flow-sealed.yaml",
                r#"{"apiVersion":"bitnami.com/v1alpha1","kind":"SealedSecret","spec":{}}"#,
            ),
            (
                "k8s/flow-ext.yaml",
                r#"{"apiVersion":"external-secrets.io/v1beta1","kind":"ExternalSecret"}"#,
            ),
            (
                "k8s/flow-esc.yaml",
                r#"{"apiVersion":"v1","kind":"Sec\u0072et"}"#,
            ),
            (
                "k8s/bundle.json",
                r#"{"apiVersion":"v1","kind":"Secret","metadata":{"name":"app-creds"},"data":{"db_pass":"c2VjcmV0"}}"#,
            ),
            (
                "k8s/pretty.json",
                "{\n  \"apiVersion\": \"v1\",\n  \"kind\": \"Secret\",\n  \"data\": {\n    \"db_pass\": \"c2VjcmV0\"\n  }\n}\n",
            ),
            (
                "k8s/list.json",
                r#"{"apiVersion":"v1","kind":"List","items":[{"apiVersion":"v1","kind":"Secret","data":{"k":"dg=="}}]}"#,
            ),
            (
                "k8s/secretlist.json",
                r#"{"apiVersion":"v1","kind":"SecretList","items":[]}"#,
            ),
            (
                "k8s/sealed.json",
                r#"{"apiVersion":"bitnami.com/v1alpha1","kind":"SealedSecret"}"#,
            ),
            (
                "k8s/escaped.json",
                r#"{"apiVersion":"v1","k\u0069nd":"Sec\u0072et"}"#,
            ),
            (
                "k8s/ndjson.json",
                "{\"apiVersion\":\"apps/v1\",\"kind\":\"Deployment\"}\n{\"apiVersion\":\"v1\",\"kind\":\"Secret\",\"data\":{\"k\":\"dg==\"}}\n",
            ),
        ] {
            assert!(
                is_k8s_secret_manifest(Path::new(path), body),
                "must detect K8s secret manifest in `{path}`"
            );
        }

        // Non-secret JSON & YAML 1.2 flow manifests stay allowed.
        for (path, body) in [
            (
                "k8s/deploy.json",
                r#"{"apiVersion":"apps/v1","kind":"Deployment","spec":{"volumes":[{"secret":{"secretName":"app-secret"}}]}}"#,
            ),
            (
                "openapi.json",
                r#"{"openapi":"3.1.0","components":{"schemas":{"Item":{"properties":{"kind":{"type":"string","description":"kind of secret"}}}}}}"#,
            ),
            (
                "package.json",
                r#"{"name":"app","description":"example {\"kind\":\"Secret\"} doc"}"#,
            ),
            (
                "k8s/flow-deploy.yaml",
                r#"{"apiVersion":"apps/v1","kind":"Deployment","spec":{"note":"kind: Secret"}}"#,
            ),
        ] {
            assert!(
                !is_k8s_secret_manifest(Path::new(path), body),
                "must NOT falsely flag `{path}`"
            );
        }

        // 3. End-to-end read_gate fails open on large YAML 1.2 flow and JSON K8s Secret files
        //    with zero `.justless/` state written.
        let mut big_json_secret = String::from(
            "{\n  \"apiVersion\": \"v1\",\n  \"kind\": \"Secret\",\n  \"metadata\": {\"name\": \"prod\"},\n  \"data\": {\n",
        );
        for i in 0..650 {
            let comma = if i + 1 == 650 { "" } else { "," };
            big_json_secret.push_str(&format!(
                "    \"k_{i:04}\": \"dGVzdC12YWx1ZS0{i:04}\"{comma}\n"
            ));
        }
        big_json_secret.push_str("  }\n}\n");

        let mut big_yaml_flow =
            String::from("{\"apiVersion\":\"v1\",\"kind\":\"Secret\",\"data\":{\n");
        for i in 0..650 {
            let comma = if i + 1 == 650 { "" } else { "," };
            big_yaml_flow.push_str(&format!(
                "  \"k_{i:04}\":\"dGVzdC12YWx1ZS0{i:04}\"{comma}\n"
            ));
        }
        big_yaml_flow.push_str("}}\n");

        for (rel, body) in [
            ("k8s/bundle.json", big_json_secret.as_str()),
            ("k8s/flow-bundle.yaml", big_yaml_flow.as_str()),
        ] {
            let full = ws.root.join(rel);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(&full, body).unwrap();
            assert!(prepare_outline(&ws, rel, body).is_none(), "{rel}");
            let req = WorkspaceRead {
                base_ws: &ws,
                file_ws: &ws,
                file: rel,
                start_line: None,
                end_line: None,
                conv_id: Some("conv-p0-k8s"),
                step_idx: Some(1),
            };
            assert_eq!(evaluate_workspace(&AGY, &req), Decision::Allow, "{rel}");
            let outside_file = outside_base.join(Path::new(rel).file_name().unwrap());
            fs::write(&outside_file, body).unwrap();
            assert_eq!(
                evaluate_outside(&AGY, &ws, &outside_file, &outside_file, Some("conv-p0-out")),
                Decision::Allow,
                "outside {rel}"
            );
        }
        assert!(
            !ws.state.exists(),
            "YAML 1.2 flow and JSON K8s secrets must never create .justless/"
        );
    }
}
