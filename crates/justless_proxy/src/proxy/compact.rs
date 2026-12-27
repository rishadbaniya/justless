//! Live-zone and sticky-prefix compaction for oversized tool results.
//!
//! Mutating any message inside a cached prompt prefix invalidates the provider's
//! prompt cache (and breaks Anthropic preserved-thinking / Gemini thoughtSignature
//! bindings). By contrast, newest uncached tool outputs strictly at the tail of
//! a request — after at least one prior assistant / call turn (or stateful OpenAI
//! `previous_response_id`) and strictly after any `cache_control` breakpoint —
//! have never been written to the prompt cache:
//! - Anthropic `/v1/messages`: `tool_result` blocks in the final `user` message.
//! - OpenAI `/chat/completions`: trailing contiguous run of `role: "tool"` messages.
//! - OpenAI `/responses`: trailing contiguous run of `type: "function_call_output"`
//!   items (including single-item deltas when `previous_response_id` is set).
//! - Google Gemini `:generateContent` / `:streamGenerateContent`: `functionResponse`
//!   parts in the final `user` / `function` (or omitted-role) entry of `contents[]`,
//!   strictly preserving Gemini's JSON-object invariant on `functionResponse.response`
//!   and leaving `thought` / `thoughtSignature` parts untouched.
//!
//! Once upstream returns 2xx for Turn K, each newly compacted replacement is
//! committed to an in-memory bounded LRU [`StickyCache`] keyed by provider call
//! identity AND `sha256(raw_text)`. On Turn K+1..K+N, matching prior-turn tool
//! results deterministically replay the exact wire-encoded JSON literal before
//! compacting the new live tail so upstream sees a 100% byte-identical prompt
//! prefix while original raw bytes remain archived for exact `justless recall`.
//!
//! Each eligible oversized text block is:
//! 1. Checked against strict safety guards (tail-only live zone, prior turn or
//!    stateful `previous_response_id`, strictly after any `cache_control`,
//!    text-only, `>= min_bytes`, not already carrying a `[justless ` marker).
//! 2. Compacted on its redacted text through Justless's content-aware compactors
//!    (Tree-sitter/`syn` source-code & Markdown structural outlining, JSON
//!    envelope unwrapping, `jsonview`, deterministic HTML/DOM compaction,
//!    unified diff index, `buildkit`, `tableview`, `csvview`, test-runner
//!    summaries, compiler/linter rule grouping, search/grep file grouping,
//!    dependency trees/graphs via `deptree`, directory/file listings, `logview`,
//!    `stacktrace`, `floor` + failure-preserving bounded preview).
//! 3. Replaced **only** when the compacted text plus its exact recall footer fits
//!    within `compact_live_budget` and saves at least 30% of the original bytes.
//! 4. Archived verbatim via `justless_state::observations::archive` *before* replacement so
//!    `justless recall <id>` always reproduces 100% exact original bytes.
//!
//! All bytes outside the replaced string spans are copied byte-for-byte untouched.
//! Any parse, archive, or format error fails open and forwards the original block.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::{LazyLock, Mutex};

use regex::Regex;
use serde_json::Value;
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};

use super::diff;
use super::html;
use super::ledger::LiveCompacted;
use super::plan::{self, Body, Options};
use super::tool_views::{self, is_secret_path};
use justless_core::workspace::Workspace;
use justless_state::history::human_bytes;
use justless_syntax::polyglot::Grammar;
use justless_syntax::snapshot::Snapshot;

/// Upper bound on text fed to structured compactors to keep latency bounded.
const MAX_STRUCTURED_BYTES: usize = 2 * 1024 * 1024;
/// Minimum percentage of UTF-8 bytes that must be saved (strictly smaller by >= 30%).
const MIN_SAVED_PERCENT: usize = 30;
/// Exact length of an observation SHA-256 hex ID.
const OBSERVATION_ID_LEN: usize = 64;
/// Maximum number of sticky compaction entries retained in memory.
const MAX_STICKY_ENTRIES: usize = 2048;
/// Maximum approximate bytes retained by [`StickyCache`].
const MAX_STICKY_BYTES: usize = 8 * 1024 * 1024;
/// Maximum recursive depth when unwrapping nested JSON tool-output envelopes.
const MAX_ENVELOPE_DEPTH: usize = 3;
/// Maximum recursive depth walked inside JSON payloads when screening for
/// secret file paths (`FILE_PATH_KEYS`), Kubernetes Secret objects, and nested
/// YAML/JSON Secret manifests.
const MAX_SECRET_JSON_DEPTH: usize = 6;

static LOG_ISO_TS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^\[?\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(?:[.,]\d+)?(?:Z|\s?[+-]\d{2}:?\d{2})?(?:\s+(?:UTC|GMT))?\]?(?:\s+|$)",
    )
    .expect("iso log timestamp pattern")
});
static LOG_SYSLOG_TS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec)\s+\d{1,2}\s+\d{2}:\d{2}:\d{2}\s+",
    )
    .expect("syslog timestamp pattern")
});
static LOG_CLOCK_TS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\[?\d{2}:\d{2}:\d{2}(?:[.,]\d+)?\]?\s+").expect("clock timestamp pattern")
});
static LOG_KLOG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[IWEF]\d{4}\s+\d{2}:\d{2}:\d{2}\.\d+\s+\d+\s+").expect("klog pattern")
});
static LOG_LEVEL_PREFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:\[\d+\]\s+)?(?:\[\s*(?i:trace|trc|debug|dbg|info|inf|notice|warn|warning|wrn|error|err|erro|fatal|fata|crit|critical|severe)(?:\s+[A-Za-z_][A-Za-z0-9_:-]*)?\s*\]|(?:TRACE|TRC|DEBUG|DBG|INFO|INF|NOTICE|WARN|WARNING|WRN|ERROR|ERR|ERRO|FATAL|FATA|CRIT|CRITICAL|SEVERE)(?:\s*[:|\-]\s*|\s+))",
    )
    .expect("log level prefix pattern")
});
static LOG_LOGFMT_LEVEL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:^|\s)(?:level|lvl|severity)=[A-Za-z]+").expect("logfmt level pattern")
});
static LOG_LOGFMT_TS_MSG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"^(?:ts|time|t|timestamp)="?\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}\S*"?\s+.*\b(?:msg|message)="#,
    )
    .expect("logfmt ts+msg pattern")
});
static LOG_CLF_ACCESS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"^[A-Za-z0-9._:\[\]-]{1,128}\s+[A-Za-z0-9._@-]{1,64}\s+[A-Za-z0-9._@+%-]{1,64}\s+\[\d{2}/(?:Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec)/\d{4}:\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:\s+[+-]\d{4})?\]\s+"(?:GET|POST|PUT|PATCH|DELETE|HEAD|OPTIONS|CONNECT|TRACE)\s+\S+(?:\s+HTTP/\d(?:\.\d)?)?"\s+[1-5]\d\d(?:\s+(?:\d+|-)(?:\s|$)|$)"#,
    )
    .expect("clf access log pattern")
});
static LOG_K8S_PREFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\[([A-Za-z0-9._-]+/[A-Za-z0-9._-]+)\]\s+(.*)$").expect("k8s prefix pattern")
});
static LOG_COMPOSE_PREFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^([A-Za-z0-9._-]{1,48})\s*\|\s+(.*)$").expect("compose prefix pattern")
});

/// Wire endpoint family for [`StickyCache`] isolation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StickyEndpoint {
    Anthropic,
    OpenAiChat,
    OpenAiResponses,
    Gemini,
}

/// Provider call identity paired with `sha256(raw_text)` inside [`StickyKey`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum StickyLocator {
    /// Keyed by provider call ID (`tool_use_id`, `tool_call_id`, `call_id`, or
    /// Gemini `functionResponse.id`). `field_key` distinguishes named fields in
    /// Gemini `functionResponse.response`, and `block_idx` distinguishes parts
    /// within an array-valued content/output field so a later uncached block
    /// can never replay onto an earlier protected block with identical text.
    CallId {
        call_id: String,
        field_key: Option<String>,
        block_idx: Option<usize>,
    },
    /// Unkeyed Gemini `functionResponse` (absent `id`): keyed by
    /// `(fn_name, field_key, part_idx, block_idx)` so a skipped earlier sibling
    /// in the same turn with identical text can never collide on StickyCache replay.
    GeminiUnkeyed {
        fn_name: String,
        field_key: String,
        part_idx: usize,
        block_idx: Option<usize>,
    },
}

impl StickyLocator {
    fn with_block_idx(&self, idx: usize) -> Self {
        match self {
            Self::CallId {
                call_id, field_key, ..
            } => Self::CallId {
                call_id: call_id.clone(),
                field_key: field_key.clone(),
                block_idx: Some(idx),
            },
            Self::GeminiUnkeyed {
                fn_name,
                field_key,
                part_idx,
                ..
            } => Self::GeminiUnkeyed {
                fn_name: fn_name.clone(),
                field_key: field_key.clone(),
                part_idx: *part_idx,
                block_idx: Some(idx),
            },
        }
    }
}

/// Exact lookup key for replaying a previously compacted tool result on later turns.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct StickyKey {
    pub endpoint: StickyEndpoint,
    pub locator: StickyLocator,
    pub raw_sha256: [u8; 32],
}

/// Cached wire-encoded JSON literal and byte accounting for one compacted tool result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StickyEntry {
    /// Exact wire-encoded JSON string literal (including surrounding quotes).
    pub encoded_json: String,
    pub before_bytes: u64,
    pub after_bytes: u64,
    /// Minimum turn index eligible to match this entry (0 normally; set to the
    /// live turn index only when an unkeyed Gemini result collided with an
    /// already-uncompacted earlier turn in the same request).
    pub min_turn_index: usize,
}

struct StickySlot {
    last_used: u64,
    weight: usize,
    entry: StickyEntry,
}

/// Bounded in-memory LRU cache of compacted wire literals committed only after
/// upstream accepts a turn (2xx).
pub struct StickyCache {
    entries: HashMap<StickyKey, StickySlot>,
    tick: u64,
    total_bytes: usize,
    min_before_bytes: Option<usize>,
    max_entries: usize,
    max_bytes: usize,
}

impl Default for StickyCache {
    fn default() -> Self {
        Self::with_limits(MAX_STICKY_ENTRIES, MAX_STICKY_BYTES)
    }
}

impl StickyCache {
    pub fn with_limits(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            tick: 0,
            total_bytes: 0,
            min_before_bytes: None,
            max_entries: max_entries.max(1),
            max_bytes: max_bytes.max(1024),
        }
    }

    pub fn min_before_bytes(&self) -> Option<usize> {
        self.min_before_bytes
    }

    pub fn lookup(&mut self, key: &StickyKey, turn_index: usize) -> Option<StickyEntry> {
        let slot = self.entries.get_mut(key)?;
        if turn_index < slot.entry.min_turn_index {
            return None;
        }
        self.tick = self.tick.wrapping_add(1);
        slot.last_used = self.tick;
        Some(slot.entry.clone())
    }

    pub fn commit(&mut self, key: StickyKey, entry: StickyEntry) {
        self.tick = self.tick.wrapping_add(1);
        if let Some(slot) = self.entries.get_mut(&key) {
            // Preserve the first committed wire literal so repeated commits never
            // alter already-cached prefix bytes; refresh recency only.
            slot.last_used = self.tick;
            return;
        }
        let weight = sticky_weight(&key, &entry);
        let mut evicted = false;
        while self.entries.len() >= self.max_entries
            || (self.total_bytes.saturating_add(weight) > self.max_bytes
                && !self.entries.is_empty())
        {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, slot)| slot.last_used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(removed) = self.entries.remove(&oldest) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.weight);
                evicted = true;
            }
        }
        let before = entry.before_bytes as usize;
        self.total_bytes = self.total_bytes.saturating_add(weight);
        self.entries.insert(
            key,
            StickySlot {
                last_used: self.tick,
                weight,
                entry,
            },
        );
        if evicted {
            self.min_before_bytes = self
                .entries
                .values()
                .map(|slot| slot.entry.before_bytes as usize)
                .min();
        } else {
            self.min_before_bytes =
                Some(self.min_before_bytes.map_or(before, |cur| cur.min(before)));
        }
    }

    pub fn commit_all(&mut self, items: Vec<(StickyKey, StickyEntry)>) {
        for (key, entry) in items {
            self.commit(key, entry);
        }
    }
}

fn sticky_weight(key: &StickyKey, entry: &StickyEntry) -> usize {
    let locator_bytes = match &key.locator {
        StickyLocator::CallId {
            call_id, field_key, ..
        } => call_id.len() + field_key.as_ref().map_or(0, String::len) + 8,
        StickyLocator::GeminiUnkeyed {
            fn_name, field_key, ..
        } => fn_name.len() + field_key.len() + 16,
    };
    entry.encoded_json.len() + locator_bytes + 96
}

fn sha256_str(text: &str) -> [u8; 32] {
    Sha256::digest(text.as_bytes()).into()
}

fn sticky_min_before(sticky: Option<&Mutex<StickyCache>>) -> Option<usize> {
    let cache = sticky?;
    cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .min_before_bytes()
}

fn sticky_lookup(
    sticky: Option<&Mutex<StickyCache>>,
    key: &StickyKey,
    turn_index: usize,
) -> Option<StickyEntry> {
    let cache = sticky?;
    cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .lookup(key, turn_index)
}

/// Result of replaying prior sticky entries and/or compacting one request's uncached live zone.
pub struct LiveResult {
    pub body: Vec<u8>,
    /// Newly compacted live-tail stats (`results == 0` when only prior sticky entries replayed).
    pub stats: LiveCompacted,
    /// Number of prior-turn results replayed from [`StickyCache`].
    #[cfg_attr(not(test), allow(dead_code))]
    pub sticky_replayed: u64,
    /// Newly compacted entries to commit into [`StickyCache`] ONLY on 2xx upstream responses.
    pub pending_sticky: Vec<(StickyKey, StickyEntry)>,
}

/// Byte-exact replacement of one JSON string literal span inside the request body.
struct Replacement {
    start: usize,
    end: usize,
    encoded_json: String,
    before_bytes: u64,
    after_bytes: u64,
    is_sticky_replay: bool,
}

/// Replays matching prior sticky compactions and attempts to compact eligible
/// oversized `tool_result` text blocks in the final uncached `user` message of
/// an Anthropic Messages request `body`.
///
/// Returns `None` if nothing was replaced or on any parse/safety/archive error
/// (fail-open). All bytes outside the replaced string spans are preserved verbatim.
pub fn compact_live_zone(
    ws: &Workspace,
    body: &Body<'_>,
    options: &Options,
    sticky: Option<&Mutex<StickyCache>>,
) -> Option<LiveResult> {
    if !live_enabled(options) {
        return None;
    }
    let raw_messages = body.raw("messages")?;
    let messages: Vec<&RawValue> = serde_json::from_str(raw_messages.get()).ok()?;
    if messages.is_empty() {
        return None;
    }

    let last_idx = messages.len() - 1;
    let mut prior_msg_count = messages.len();
    let mut earlier_last_blocks: Vec<&RawValue> = Vec::new();
    let mut live_blocks: Vec<&RawValue> = Vec::new();

    if messages.len() >= 2
        && has_role(&messages[..last_idx], "assistant")
        && let Some(msg_members) = plan::parse_members(messages[last_idx].get())
        && member_str_eq(&msg_members, "role", "user")
        && !has_non_null_member(&msg_members, "cache_control")
        && let Some(raw_content) = member(&msg_members, "content")
        && raw_content.get().trim_start().starts_with('[')
        && let Ok(blocks) = serde_json::from_str::<Vec<&RawValue>>(raw_content.get())
    {
        prior_msg_count = last_idx;
        let eligible_len = after_last_anthropic_protected_block(&blocks).len();
        let split = blocks.len() - eligible_len;
        earlier_last_blocks = blocks[..split].to_vec();
        live_blocks = blocks[split..].to_vec();
    }

    let mut replacements: Vec<Replacement> = Vec::new();
    let mut pending_sticky: Vec<(StickyKey, StickyEntry)> = Vec::new();

    // 1. Deterministically replay sticky compactions onto prior turns FIRST so
    //    upstream sees a 100% byte-identical prompt prefix across turns.
    if let Some(min_before) = sticky_min_before(sticky) {
        for (turn_idx, raw_msg) in messages[..prior_msg_count].iter().enumerate() {
            let Some(msg_members) = plan::parse_members(raw_msg.get()) else {
                continue;
            };
            if !member_str_eq(&msg_members, "role", "user") {
                continue;
            }
            let Some(raw_content) = member(&msg_members, "content") else {
                continue;
            };
            if !raw_content.get().trim_start().starts_with('[') {
                continue;
            }
            let Ok(blocks) = serde_json::from_str::<Vec<&RawValue>>(raw_content.get()) else {
                continue;
            };
            replay_anthropic_blocks(
                body,
                &blocks,
                turn_idx,
                sticky,
                min_before,
                &mut replacements,
            );
        }
        if !earlier_last_blocks.is_empty() {
            replay_anthropic_blocks(
                body,
                &earlier_last_blocks,
                last_idx,
                sticky,
                min_before,
                &mut replacements,
            );
        }
    }

    // 2. Compact eligible oversized results in the newest uncached live tail.
    if !live_blocks.is_empty() {
        let call_ctx = anthropic_call_context(&messages[..last_idx]);
        let mut redactor: Option<Option<&'static justless_core::redact::Redactor>> = None;

        for raw_block in live_blocks {
            let Some(block_members) = plan::parse_members(raw_block.get()) else {
                continue;
            };
            if !member_str_eq(&block_members, "type", "tool_result")
                || has_non_null_member(&block_members, "cache_control")
                || is_retrieval_result(&block_members, "tool_use_id", &call_ctx.retrieval_ids)
            {
                continue;
            }
            let Some(content_raw) = member(&block_members, "content") else {
                continue;
            };
            let call_id = member_str(&block_members, "tool_use_id");
            let file_hint = call_id
                .as_deref()
                .and_then(|id| call_ctx.file_paths.get(id).map(String::as_str));
            let cmd_hint = call_id
                .as_deref()
                .and_then(|id| call_ctx.commands.get(id).map(String::as_str));
            let locator = call_id.map(|call_id| StickyLocator::CallId {
                call_id,
                field_key: None,
                block_idx: None,
            });
            compact_field_raw(
                ws,
                body,
                content_raw,
                &["text"],
                options,
                StickyEndpoint::Anthropic,
                locator.as_ref(),
                file_hint,
                cmd_hint,
                last_idx,
                sticky,
                None,
                &mut redactor,
                &mut replacements,
                &mut pending_sticky,
            );
        }
    }

    apply_replacements(body, replacements, pending_sticky)
}

fn replay_anthropic_blocks(
    body: &Body<'_>,
    blocks: &[&RawValue],
    turn_idx: usize,
    sticky: Option<&Mutex<StickyCache>>,
    min_before: usize,
    replacements: &mut Vec<Replacement>,
) {
    for raw_block in blocks {
        let Some(block_members) = plan::parse_members(raw_block.get()) else {
            continue;
        };
        if !member_str_eq(&block_members, "type", "tool_result") {
            continue;
        }
        let Some(call_id) = member_str(&block_members, "tool_use_id") else {
            continue;
        };
        let Some(content_raw) = member(&block_members, "content") else {
            continue;
        };
        let locator = StickyLocator::CallId {
            call_id,
            field_key: None,
            block_idx: None,
        };
        replay_field_raw(
            body,
            content_raw,
            &["text"],
            StickyEndpoint::Anthropic,
            &locator,
            turn_idx,
            sticky,
            Some(min_before),
            None,
            replacements,
        );
    }
}

/// Replays matching prior sticky compactions and attempts to compact eligible
/// oversized trailing `role: "tool"` messages in an OpenAI Chat Completions
/// request `body` (`/chat/completions`).
///
/// Only the trailing contiguous run of `role: "tool"` messages strictly after at
/// least one prior `role: "assistant"` message (and after any `cache_control`
/// breakpoint) is eligible for new compaction; matching prior turns replay their
/// committed sticky replacements verbatim.
pub fn compact_openai_chat_live_zone(
    ws: &Workspace,
    body: &Body<'_>,
    options: &Options,
    sticky: Option<&Mutex<StickyCache>>,
) -> Option<LiveResult> {
    if !live_enabled(options) {
        return None;
    }
    let raw_messages = body.raw("messages")?;
    if !raw_messages.get().trim_start().starts_with('[') {
        return None;
    }
    let messages: Vec<&RawValue> = serde_json::from_str(raw_messages.get()).ok()?;
    if messages.is_empty() {
        return None;
    }

    let mut run_start = messages.len();
    while run_start > 0 {
        let Some(members) = plan::parse_members(messages[run_start - 1].get()) else {
            break;
        };
        if !member_str_eq(&members, "role", "tool") {
            break;
        }
        run_start -= 1;
    }
    let has_live_run = messages.len() >= 2
        && run_start < messages.len()
        && run_start > 0
        && has_role(&messages[..run_start], "assistant");

    let live_start = if has_live_run {
        let eligible_len = after_last_cache_control(&messages[run_start..]).len();
        messages.len() - eligible_len
    } else {
        messages.len()
    };

    let mut replacements: Vec<Replacement> = Vec::new();
    let mut pending_sticky: Vec<(StickyKey, StickyEntry)> = Vec::new();

    // 1. Replay matching sticky entries onto prior `role: "tool"` messages.
    if let Some(min_before) = sticky_min_before(sticky) {
        for (turn_idx, raw_msg) in messages[..live_start].iter().enumerate() {
            let Some(msg_members) = plan::parse_members(raw_msg.get()) else {
                continue;
            };
            if !member_str_eq(&msg_members, "role", "tool") {
                continue;
            }
            let Some(call_id) = member_str(&msg_members, "tool_call_id") else {
                continue;
            };
            let Some(content_raw) = member(&msg_members, "content") else {
                continue;
            };
            let locator = StickyLocator::CallId {
                call_id,
                field_key: None,
                block_idx: None,
            };
            replay_field_raw(
                body,
                content_raw,
                &["text"],
                StickyEndpoint::OpenAiChat,
                &locator,
                turn_idx,
                sticky,
                Some(min_before),
                None,
                &mut replacements,
            );
        }
    }

    // 2. Compact eligible trailing live-zone `role: "tool"` messages.
    if has_live_run && live_start < messages.len() {
        let call_ctx = openai_chat_call_context(&messages[..run_start]);
        let mut redactor: Option<Option<&'static justless_core::redact::Redactor>> = None;

        for (offset, raw_msg) in messages[live_start..].iter().enumerate() {
            let Some(msg_members) = plan::parse_members(raw_msg.get()) else {
                continue;
            };
            if has_non_null_member(&msg_members, "cache_control")
                || is_retrieval_result(&msg_members, "tool_call_id", &call_ctx.retrieval_ids)
            {
                continue;
            }
            let Some(content_raw) = member(&msg_members, "content") else {
                continue;
            };
            let call_id = member_str(&msg_members, "tool_call_id");
            let file_hint = call_id
                .as_deref()
                .and_then(|id| call_ctx.file_paths.get(id).map(String::as_str));
            let cmd_hint = call_id
                .as_deref()
                .and_then(|id| call_ctx.commands.get(id).map(String::as_str));
            let locator = call_id.map(|call_id| StickyLocator::CallId {
                call_id,
                field_key: None,
                block_idx: None,
            });
            compact_field_raw(
                ws,
                body,
                content_raw,
                &["text"],
                options,
                StickyEndpoint::OpenAiChat,
                locator.as_ref(),
                file_hint,
                cmd_hint,
                live_start + offset,
                sticky,
                None,
                &mut redactor,
                &mut replacements,
                &mut pending_sticky,
            );
        }
    }

    apply_replacements(body, replacements, pending_sticky)
}

/// Replays matching prior sticky compactions and attempts to compact eligible
/// oversized trailing `type: "function_call_output"` items in an OpenAI Responses
/// API request `body` (`/responses`, `input[]`).
///
/// For stateless requests, requires at least one prior `function_call` or
/// `message` item before the trailing run. For stateful chained delta requests
/// carrying a non-null `previous_response_id`, allows compacting single-item
/// delta `input: [function_call_output]` (`items.len() >= 1`, `run_start == 0`).
pub fn compact_openai_responses_live_zone(
    ws: &Workspace,
    body: &Body<'_>,
    options: &Options,
    sticky: Option<&Mutex<StickyCache>>,
) -> Option<LiveResult> {
    if !live_enabled(options) {
        return None;
    }
    let raw_input = body.raw("input")?;
    if !raw_input.get().trim_start().starts_with('[') {
        return None;
    }
    let items: Vec<&RawValue> = serde_json::from_str(raw_input.get()).ok()?;
    if items.is_empty() {
        return None;
    }

    let has_prev_response = body
        .raw("previous_response_id")
        .and_then(|raw| serde_json::from_str::<String>(raw.get()).ok())
        .is_some_and(|id| !id.is_empty());

    let mut run_start = items.len();
    while run_start > 0 {
        let Some(members) = plan::parse_members(items[run_start - 1].get()) else {
            break;
        };
        if !member_str_eq(&members, "type", "function_call_output") {
            break;
        }
        run_start -= 1;
    }

    let has_live_run = if run_start == items.len() {
        false
    } else if has_prev_response {
        // Stateful delta calls carry only new tool outputs; prior turns live on
        // the server under `previous_response_id`.
        true
    } else if items.len() >= 2 && run_start > 0 {
        items[..run_start].iter().any(|raw| {
            let Some(members) = plan::parse_members(raw.get()) else {
                return false;
            };
            let kind =
                member(&members, "type").and_then(|t| serde_json::from_str::<String>(t.get()).ok());
            match kind.as_deref() {
                Some("function_call" | "message") => true,
                None => member(&members, "role")
                    .and_then(|r| serde_json::from_str::<String>(r.get()).ok())
                    .is_some(),
                _ => false,
            }
        })
    } else {
        false
    };

    let live_start = if has_live_run {
        let eligible_len = after_last_cache_control(&items[run_start..]).len();
        items.len() - eligible_len
    } else {
        items.len()
    };

    let mut replacements: Vec<Replacement> = Vec::new();
    let mut pending_sticky: Vec<(StickyKey, StickyEntry)> = Vec::new();

    // 1. Replay matching sticky entries onto prior `function_call_output` items.
    if let Some(min_before) = sticky_min_before(sticky) {
        for (item_idx, raw_item) in items[..live_start].iter().enumerate() {
            let Some(item_members) = plan::parse_members(raw_item.get()) else {
                continue;
            };
            if !member_str_eq(&item_members, "type", "function_call_output") {
                continue;
            }
            let Some(call_id) = member_str(&item_members, "call_id") else {
                continue;
            };
            let Some(output_raw) = member(&item_members, "output") else {
                continue;
            };
            let locator = StickyLocator::CallId {
                call_id,
                field_key: None,
                block_idx: None,
            };
            replay_field_raw(
                body,
                output_raw,
                &["input_text", "text"],
                StickyEndpoint::OpenAiResponses,
                &locator,
                item_idx,
                sticky,
                Some(min_before),
                None,
                &mut replacements,
            );
        }
    }

    // 2. Compact eligible trailing `function_call_output` items.
    if has_live_run && live_start < items.len() {
        let call_ctx = openai_responses_call_context(&items[..run_start]);
        let mut redactor: Option<Option<&'static justless_core::redact::Redactor>> = None;

        for (offset, raw_item) in items[live_start..].iter().enumerate() {
            let Some(item_members) = plan::parse_members(raw_item.get()) else {
                continue;
            };
            if has_non_null_member(&item_members, "cache_control")
                || is_retrieval_result(&item_members, "call_id", &call_ctx.retrieval_ids)
            {
                continue;
            }
            let Some(output_raw) = member(&item_members, "output") else {
                continue;
            };
            let call_id = member_str(&item_members, "call_id");
            let file_hint = call_id
                .as_deref()
                .and_then(|id| call_ctx.file_paths.get(id).map(String::as_str));
            let cmd_hint = call_id
                .as_deref()
                .and_then(|id| call_ctx.commands.get(id).map(String::as_str));
            let locator = call_id.map(|call_id| StickyLocator::CallId {
                call_id,
                field_key: None,
                block_idx: None,
            });
            compact_field_raw(
                ws,
                body,
                output_raw,
                &["input_text", "text"],
                options,
                StickyEndpoint::OpenAiResponses,
                locator.as_ref(),
                file_hint,
                cmd_hint,
                live_start + offset,
                sticky,
                None,
                &mut redactor,
                &mut replacements,
                &mut pending_sticky,
            );
        }
    }

    apply_replacements(body, replacements, pending_sticky)
}

/// Replays matching prior sticky compactions and attempts to compact eligible
/// oversized `functionResponse` string fields in the final `user` or `function`
/// entry of a Google Gemini `generateContent` / `streamGenerateContent` request
/// `body` (`contents[]`).
///
/// Only the final `contents` entry strictly after at least one prior `model`
/// turn is eligible for new compaction. `systemInstruction`, `cachedContent`,
/// `tools`, and all unmatched earlier `contents` entries stay byte-for-byte
/// untouched; matched earlier `functionResponse` fields replay verbatim.
pub fn compact_gemini_live_zone(
    ws: &Workspace,
    body: &Body<'_>,
    options: &Options,
    sticky: Option<&Mutex<StickyCache>>,
) -> Option<LiveResult> {
    if !live_enabled(options) {
        return None;
    }
    let raw_contents = body.raw("contents")?;
    if !raw_contents.get().trim_start().starts_with('[') {
        return None;
    }
    let contents: Vec<&RawValue> = serde_json::from_str(raw_contents.get()).ok()?;
    if contents.is_empty() {
        return None;
    }

    let last_idx = contents.len() - 1;
    let mut prior_content_count = contents.len();
    let mut earlier_last_parts: Vec<&RawValue> = Vec::new();
    let mut live_parts: Vec<&RawValue> = Vec::new();

    if contents.len() >= 2
        && has_role(&contents[..last_idx], "model")
        && let Some(last_members) = plan::parse_members(contents[last_idx].get())
        && is_gemini_response_role(&last_members)
        && !has_non_null_member(&last_members, "cache_control")
        && !is_gemini_thought_part(&last_members)
        && let Some(raw_parts) = member(&last_members, "parts")
        && raw_parts.get().trim_start().starts_with('[')
        && let Ok(parts) = serde_json::from_str::<Vec<&RawValue>>(raw_parts.get())
    {
        prior_content_count = last_idx;
        let eligible_len = after_last_gemini_protected_part(&parts).len();
        let split = parts.len() - eligible_len;
        earlier_last_parts = parts[..split].to_vec();
        live_parts = parts[split..].to_vec();
    }

    let mut replacements: Vec<Replacement> = Vec::new();
    let mut pending_sticky: Vec<(StickyKey, StickyEntry)> = Vec::new();
    let mut earlier_raw_unkeyed: HashSet<StickyKey> = HashSet::new();

    // 1. Replay matching sticky entries on prior turns (and record unkeyed raw
    //    oversized entries that remained uncompacted so a later identical unkeyed
    //    live turn cannot retroactively mutate an earlier raw turn).
    let min_before = sticky_min_before(sticky);
    let scan_prior = min_before.is_some() || !live_parts.is_empty();
    if scan_prior {
        for (turn_idx, raw_entry) in contents[..prior_content_count].iter().enumerate() {
            let Some(entry_members) = plan::parse_members(raw_entry.get()) else {
                continue;
            };
            if !is_gemini_response_role(&entry_members) {
                continue;
            }
            let Some(raw_parts) = member(&entry_members, "parts") else {
                continue;
            };
            if !raw_parts.get().trim_start().starts_with('[') {
                continue;
            }
            let Ok(parts) = serde_json::from_str::<Vec<&RawValue>>(raw_parts.get()) else {
                continue;
            };
            replay_gemini_parts(
                body,
                &parts,
                turn_idx,
                sticky,
                min_before,
                options.compact_live_min_bytes,
                &mut earlier_raw_unkeyed,
                &mut replacements,
            );
        }
        if !earlier_last_parts.is_empty() {
            replay_gemini_parts(
                body,
                &earlier_last_parts,
                last_idx,
                sticky,
                min_before,
                options.compact_live_min_bytes,
                &mut earlier_raw_unkeyed,
                &mut replacements,
            );
        }
    }

    // 2. Compact eligible `functionResponse` parts in the final live turn.
    if !live_parts.is_empty() {
        let mut call_ctx = gemini_call_context(&contents[..last_idx], &earlier_last_parts);
        let mut redactor: Option<Option<&'static justless_core::redact::Redactor>> = None;
        let part_base = earlier_last_parts.len();

        for (live_offset, raw_part) in live_parts.into_iter().enumerate() {
            let part_idx = part_base + live_offset;
            let Some(part_members) = plan::parse_members(raw_part.get()) else {
                continue;
            };
            let Some(fr_raw) = member(&part_members, "functionResponse")
                .or_else(|| member(&part_members, "function_response"))
            else {
                continue;
            };
            let Some(fr_members) = plan::parse_members(fr_raw.get()) else {
                continue;
            };
            // Always pair/consume from the FIFO queue first so skipping a
            // protected part never desynchronizes subsequent unkeyed parts.
            let matched = call_ctx.take_match(&fr_members);
            if is_gemini_thought_part(&part_members)
                || has_non_null_member(&part_members, "cache_control")
                || has_non_null_member(&fr_members, "cache_control")
            {
                continue;
            }
            let call_id = non_empty_member_str(&fr_members, "id");
            let fn_name = member_str(&fr_members, "name").unwrap_or_default();
            let is_skipped = is_retrieval_tool_name(&fn_name)
                || matched.as_ref().is_some_and(|m| m.is_retrieval)
                || (matched.is_none()
                    && call_id.is_none()
                    && call_ctx
                        .last_model_unkeyed_retrieval_names
                        .contains(&fn_name));
            if is_skipped {
                continue;
            }
            let Some(resp_raw) = member(&fr_members, "response") else {
                continue;
            };
            let Some(resp_members) = plan::parse_members(resp_raw.get()) else {
                continue;
            };
            let matched_file_hint = matched.as_ref().and_then(|m| m.file_path.as_deref());
            if has_non_null_member(&resp_members, "cache_control")
                || raw_has_k8s_secret_object(resp_raw.get())
                || json_str_has_secret_guard(resp_raw.get(), matched_file_hint)
            {
                continue;
            }
            let resp_path_hint = envelope_file_hint(&resp_members);
            let file_hint = merge_envelope_file_hint(matched_file_hint, resp_path_hint.as_deref());
            let cmd_hint = matched.as_ref().and_then(|m| m.command.as_deref());
            let has_binary_mime = member_str(&resp_members, "mimeType")
                .or_else(|| member_str(&resp_members, "mime_type"))
                .is_some_and(|m| {
                    let lower = m.to_ascii_lowercase();
                    !lower.starts_with("text/") && lower != "application/json"
                });
            let before_reps = replacements.len();
            let mut had_oversized_string_field = false;
            for (key, val_raw) in &resp_members {
                if key == "cache_control"
                    || matches!(
                        key.as_str(),
                        "inlineData"
                            | "inline_data"
                            | "fileData"
                            | "file_data"
                            | "thought"
                            | "thoughtSignature"
                            | "thought_signature"
                    )
                    || (has_binary_mime && key == "data")
                {
                    continue;
                }
                if field_has_oversized_string(val_raw, options.compact_live_min_bytes) {
                    had_oversized_string_field = true;
                }
                let locator = match &call_id {
                    Some(id) => Some(StickyLocator::CallId {
                        call_id: id.clone(),
                        field_key: Some(key.clone()),
                        block_idx: None,
                    }),
                    None if !fn_name.is_empty() => Some(StickyLocator::GeminiUnkeyed {
                        fn_name: fn_name.clone(),
                        field_key: key.clone(),
                        part_idx,
                        block_idx: None,
                    }),
                    None => None,
                };
                compact_field_raw(
                    ws,
                    body,
                    val_raw,
                    &["text"],
                    options,
                    StickyEndpoint::Gemini,
                    locator.as_ref(),
                    file_hint,
                    cmd_hint,
                    last_idx,
                    sticky,
                    Some(&earlier_raw_unkeyed),
                    &mut redactor,
                    &mut replacements,
                    &mut pending_sticky,
                );
            }
            // Structured non-string `functionResponse.response` objects (e.g.
            // `{"items": [...]}`): compact via jsonview and wrap inside
            // `{"output": "..."}` so Gemini's JSON-object invariant is preserved.
            if replacements.len() == before_reps
                && !had_oversized_string_field
                && !has_binary_mime
                && resp_raw.get().len() >= options.compact_live_min_bytes
                && !raw_has_cache_control(resp_raw.get())
                && !raw_has_gemini_media(resp_raw.get())
                && !raw_has_gemini_thought(resp_raw.get())
                && !response_has_justless_marker(&resp_members)
            {
                let obj_locator = match &call_id {
                    Some(id) => Some(StickyLocator::CallId {
                        call_id: id.clone(),
                        field_key: None,
                        block_idx: None,
                    }),
                    None if !fn_name.is_empty() => Some(StickyLocator::GeminiUnkeyed {
                        fn_name: fn_name.clone(),
                        field_key: String::new(),
                        part_idx,
                        block_idx: None,
                    }),
                    None => None,
                };
                if let Some(rep) = compact_gemini_structured_response_raw(
                    ws,
                    body,
                    resp_raw,
                    options,
                    obj_locator.as_ref(),
                    file_hint,
                    cmd_hint,
                    last_idx,
                    sticky,
                    Some(&earlier_raw_unkeyed),
                    &mut redactor,
                    &mut pending_sticky,
                ) {
                    replacements.push(rep);
                }
            }
        }
    }

    apply_replacements(body, replacements, pending_sticky)
}

#[allow(clippy::too_many_arguments)]
fn replay_gemini_parts(
    body: &Body<'_>,
    parts: &[&RawValue],
    turn_idx: usize,
    sticky: Option<&Mutex<StickyCache>>,
    min_before: Option<usize>,
    live_min_bytes: usize,
    earlier_raw_unkeyed: &mut HashSet<StickyKey>,
    replacements: &mut Vec<Replacement>,
) {
    for (part_idx, raw_part) in parts.iter().enumerate() {
        let Some(part_members) = plan::parse_members(raw_part.get()) else {
            continue;
        };
        if is_gemini_thought_part(&part_members) {
            continue;
        }
        let Some(fr_raw) = member(&part_members, "functionResponse")
            .or_else(|| member(&part_members, "function_response"))
        else {
            continue;
        };
        let Some(fr_members) = plan::parse_members(fr_raw.get()) else {
            continue;
        };
        let Some(resp_raw) = member(&fr_members, "response") else {
            continue;
        };
        let Some(resp_members) = plan::parse_members(resp_raw.get()) else {
            continue;
        };
        let call_id = non_empty_member_str(&fr_members, "id");
        let fn_name = member_str(&fr_members, "name").unwrap_or_default();

        // Try whole-object structured response sticky replay first (`field_key: None` / `""`).
        let resp_wire = resp_raw.get();
        let obj_locator = match &call_id {
            Some(id) => Some((
                StickyLocator::CallId {
                    call_id: id.clone(),
                    field_key: None,
                    block_idx: None,
                },
                false,
            )),
            None if !fn_name.is_empty() => Some((
                StickyLocator::GeminiUnkeyed {
                    fn_name: fn_name.clone(),
                    field_key: String::new(),
                    part_idx,
                    block_idx: None,
                },
                true,
            )),
            None => None,
        };
        if let Some((locator, track_unkeyed)) = obj_locator {
            let can_hit_sticky = min_before.is_some_and(|m| resp_wire.len() >= m);
            let can_track = track_unkeyed && resp_wire.len() >= live_min_bytes;
            if can_hit_sticky || can_track {
                let key = StickyKey {
                    endpoint: StickyEndpoint::Gemini,
                    locator,
                    raw_sha256: sha256_str(resp_wire),
                };
                if can_hit_sticky
                    && let Some(entry) = sticky_lookup(sticky, &key, turn_idx)
                    && entry.encoded_json.len() < resp_wire.len()
                {
                    let (start, end) = body.span(resp_raw);
                    replacements.push(Replacement {
                        start,
                        end,
                        encoded_json: entry.encoded_json,
                        before_bytes: entry.before_bytes,
                        after_bytes: entry.after_bytes,
                        is_sticky_replay: true,
                    });
                    continue;
                }
                if can_track {
                    earlier_raw_unkeyed.insert(key);
                }
            }
        }

        for (key, val_raw) in &resp_members {
            if key == "cache_control"
                || matches!(
                    key.as_str(),
                    "inlineData" | "inline_data" | "fileData" | "file_data"
                )
            {
                continue;
            }
            let (locator, track_unkeyed) = match &call_id {
                Some(id) => (
                    StickyLocator::CallId {
                        call_id: id.clone(),
                        field_key: Some(key.clone()),
                        block_idx: None,
                    },
                    false,
                ),
                None if !fn_name.is_empty() => (
                    StickyLocator::GeminiUnkeyed {
                        fn_name: fn_name.clone(),
                        field_key: key.clone(),
                        part_idx,
                        block_idx: None,
                    },
                    true,
                ),
                None => continue,
            };
            let track = track_unkeyed.then_some((live_min_bytes, &mut *earlier_raw_unkeyed));
            replay_field_raw(
                body,
                val_raw,
                &["text"],
                StickyEndpoint::Gemini,
                &locator,
                turn_idx,
                sticky,
                min_before,
                track,
                replacements,
            );
        }
    }
}

fn is_gemini_response_role(members: &[(String, &RawValue)]) -> bool {
    match member_str(members, "role") {
        Some(role) => matches!(role.as_str(), "user" | "function" | "tool"),
        // In Gemini GenerateContent, omitted `role` defaults to `"user"`.
        None => true,
    }
}

fn is_gemini_thought_part(members: &[(String, &RawValue)]) -> bool {
    let thought_true = member(members, "thought").is_some_and(|raw| raw.get().trim() == "true");
    let has_sig = |key: &str| {
        member(members, key).is_some_and(|raw| {
            let trimmed = raw.get().trim();
            trimmed != "null" && trimmed != "\"\""
        })
    };
    thought_true || has_sig("thoughtSignature") || has_sig("thought_signature")
}

fn non_empty_member_str(members: &[(String, &RawValue)], key: &str) -> Option<String> {
    member_str(members, key).filter(|s| !s.is_empty())
}

fn field_has_oversized_string(field_raw: &RawValue, min_bytes: usize) -> bool {
    let trimmed = field_raw.get().trim_start();
    if trimmed.starts_with('"') {
        return trimmed.len() >= min_bytes.saturating_add(2)
            && serde_json::from_str::<String>(trimmed).is_ok_and(|s| s.len() >= min_bytes);
    }
    if trimmed.starts_with('[')
        && let Ok(items) = serde_json::from_str::<Vec<&RawValue>>(trimmed)
    {
        return items.iter().any(|item| {
            plan::parse_members(item.get()).is_some_and(|m| {
                member(&m, "text").is_some_and(|t| {
                    t.get().len() >= min_bytes.saturating_add(2)
                        && serde_json::from_str::<String>(t.get())
                            .is_ok_and(|s| s.len() >= min_bytes)
                })
            })
        });
    }
    false
}

fn raw_has_gemini_media(raw: &str) -> bool {
    ["inlineData", "inline_data", "fileData", "file_data"]
        .iter()
        .any(|k| raw.contains(k))
}

fn raw_has_gemini_thought(raw: &str) -> bool {
    if !raw.contains("thought") && !raw.contains("\\u") {
        return false;
    }
    match serde_json::from_str::<Value>(raw) {
        Ok(value) => value_has_gemini_thought(&value),
        Err(_) => true,
    }
}

fn value_has_gemini_thought(value: &Value) -> bool {
    match value {
        Value::Object(map) => map.iter().any(|(k, v)| {
            (k == "thought" && v.as_bool() == Some(true))
                || (matches!(k.as_str(), "thoughtSignature" | "thought_signature")
                    && !v.is_null()
                    && v.as_str() != Some(""))
                || value_has_gemini_thought(v)
        }),
        Value::Array(items) => items.iter().any(value_has_gemini_thought),
        _ => false,
    }
}

fn response_has_justless_marker(resp_members: &[(String, &RawValue)]) -> bool {
    resp_members.iter().any(|(_, v)| {
        let trimmed = v.get().trim_start();
        trimmed.starts_with('"')
            && trimmed.contains("[justless ")
            && serde_json::from_str::<String>(trimmed).is_ok_and(|s| already_justless_payload(&s))
    })
}

fn member_str(members: &[(String, &RawValue)], key: &str) -> Option<String> {
    serde_json::from_str::<String>(member(members, key)?.get()).ok()
}

fn is_retrieval_result(
    members: &[(String, &RawValue)],
    id_key: &str,
    retrieval_ids: &HashSet<String>,
) -> bool {
    !retrieval_ids.is_empty()
        && member_str(members, id_key).is_some_and(|id| retrieval_ids.contains(&id))
}

#[derive(Default)]
struct CallContext {
    retrieval_ids: HashSet<String>,
    file_paths: HashMap<String, String>,
    commands: HashMap<String, String>,
}

const FILE_PATH_KEYS: [&str; 13] = [
    "file_path",
    "path",
    "file",
    "Path",
    "TargetFile",
    "AbsolutePath",
    "filePath",
    "filepath",
    "target_file",
    "absolute_path",
    "notebook_path",
    "file_name",
    "filename",
];

const COMMAND_KEYS: [&str; 5] = ["command", "cmd", "command_line", "CommandLine", "script"];

fn is_non_read_tool_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let base = lower.rsplit(['/', ':', '.']).next().unwrap_or(&lower);
    if matches!(
        base,
        "bash"
            | "shell"
            | "exec"
            | "terminal"
            | "grep"
            | "rg"
            | "glob"
            | "find"
            | "search"
            | "edit"
            | "multiedit"
            | "write"
            | "patch"
            | "diff"
            | "delete"
            | "remove"
            | "move"
            | "rename"
            | "mkdir"
            | "ls"
            | "list"
    ) {
        return true;
    }
    [
        "grep",
        "glob",
        "search",
        "find_by_name",
        "list_dir",
        "listdir",
        "edit",
        "write",
        "replace",
        "patch",
        "delete",
        "remove",
        "rename",
        "move_file",
        "run_command",
        "run_shell",
        "apply_patch",
        "git_diff",
    ]
    .iter()
    .any(|tok| lower.contains(tok))
}

fn valid_file_hint(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 1024
        || trimmed.contains(['\0', '\n', '\r'])
        || trimmed.ends_with(['/', '\\'])
    {
        return None;
    }
    Some(trimmed.to_owned())
}

/// Extracts a paired file path from tool-call arguments (`file_path`, `path`,
/// `Path`, `TargetFile`, `AbsolutePath`, etc.) when the call looks like a
/// file-reading invocation (never search/grep/edit/write/shell commands).
fn extract_file_path_from_args(tool_name: &str, args_raw: Option<&RawValue>) -> Option<String> {
    if is_non_read_tool_name(tool_name) {
        return None;
    }
    let raw = args_raw?.get();
    if !FILE_PATH_KEYS
        .iter()
        .any(|k| raw.contains(k) || raw.contains("\\u"))
    {
        return None;
    }
    let val = serde_json::from_str::<Value>(raw).ok()?;
    let owned_inner: Value;
    let obj = match &val {
        Value::Object(map) => map,
        Value::String(s) => {
            let trimmed = s.trim_start();
            if !trimmed.starts_with('{') {
                return None;
            }
            owned_inner = serde_json::from_str::<Value>(trimmed).ok()?;
            owned_inner.as_object()?
        }
        _ => return None,
    };
    const NON_READ_ARG_KEYS: [&str; 15] = [
        "old_string",
        "new_string",
        "old_str",
        "new_str",
        "patch",
        "diff",
        "command",
        "cmd",
        "pattern",
        "regex",
        "query",
        "content",
        "contents",
        "new_content",
        "replacement",
    ];
    if NON_READ_ARG_KEYS.iter().any(|k| obj.contains_key(*k)) {
        return None;
    }
    for key in FILE_PATH_KEYS {
        if let Some(path) = obj
            .get(key)
            .and_then(Value::as_str)
            .and_then(valid_file_hint)
        {
            return Some(path);
        }
    }
    None
}

fn envelope_file_hint(members: &[(String, &RawValue)]) -> Option<String> {
    for key in FILE_PATH_KEYS {
        if let Some(path) = member_str(members, key).and_then(|s| valid_file_hint(&s)) {
            return Some(path);
        }
    }
    None
}

/// Extracts a shell command hint from tool-call arguments (`command`, `cmd`,
/// `command_line`, `CommandLine`, `script`), supporting string commands and
/// string argv arrays (as well as stringified JSON arguments).
fn extract_command_from_args(args_raw: Option<&RawValue>) -> Option<String> {
    let raw = args_raw?.get();
    if !COMMAND_KEYS
        .iter()
        .any(|k| raw.contains(k) || raw.contains("\\u"))
    {
        return None;
    }
    let val = serde_json::from_str::<Value>(raw).ok()?;
    let owned_inner: Value;
    let obj = match &val {
        Value::Object(map) => map,
        Value::String(s) => {
            let trimmed = s.trim_start();
            if !trimmed.starts_with('{') {
                return None;
            }
            owned_inner = serde_json::from_str::<Value>(trimmed).ok()?;
            owned_inner.as_object()?
        }
        _ => return None,
    };
    for key in COMMAND_KEYS {
        let Some(v) = obj.get(key) else {
            continue;
        };
        match v {
            Value::String(s) => {
                let trimmed = s.trim();
                if !trimmed.is_empty() && trimmed.len() <= 4096 && !trimmed.contains('\0') {
                    return Some(trimmed.to_owned());
                }
            }
            Value::Array(items) if !items.is_empty() && items.iter().all(Value::is_string) => {
                let argv: Vec<&str> = items.iter().filter_map(Value::as_str).collect();
                if let Ok(joined) = shlex::try_join(argv)
                    && !joined.is_empty()
                    && joined.len() <= 4096
                {
                    return Some(joined);
                }
            }
            _ => {}
        }
    }
    None
}

/// Collects retrieval call IDs, paired read file paths, and command hints from
/// prior Anthropic assistant `tool_use` / `mcp_tool_use` blocks.
fn anthropic_call_context(messages: &[&RawValue]) -> CallContext {
    let mut ctx = CallContext::default();
    for raw_msg in messages {
        let Some(msg_members) = plan::parse_members(raw_msg.get()) else {
            continue;
        };
        if !member_str_eq(&msg_members, "role", "assistant") {
            continue;
        }
        let Some(content) = member(&msg_members, "content") else {
            continue;
        };
        let Ok(blocks) = serde_json::from_str::<Vec<&RawValue>>(content.get()) else {
            continue;
        };
        for block in blocks {
            let Some(bm) = plan::parse_members(block.get()) else {
                continue;
            };
            let block_type = member_str(&bm, "type");
            let is_use = block_type
                .as_deref()
                .is_some_and(|t| matches!(t, "tool_use" | "mcp_tool_use"));
            if !is_use {
                continue;
            }
            let Some(id) = member_str(&bm, "id") else {
                continue;
            };
            let name = member_str(&bm, "name").unwrap_or_default();
            let input_raw = member(&bm, "input");
            let is_mcp_justless_retrieval = block_type.as_deref() == Some("mcp_tool_use")
                && member_str(&bm, "server_name")
                    .is_some_and(|server| server.to_ascii_lowercase().contains("justless"))
                && is_retrieval_op_name(&name);
            if is_mcp_justless_retrieval || is_retrieval_call(&name, input_raw) {
                ctx.retrieval_ids.insert(id);
            } else {
                if let Some(path) = extract_file_path_from_args(&name, input_raw) {
                    ctx.file_paths.insert(id.clone(), path);
                }
                if let Some(cmd) = extract_command_from_args(input_raw) {
                    ctx.commands.insert(id, cmd);
                }
            }
        }
    }
    ctx
}

/// Collects retrieval call IDs, paired read file paths, and command hints from
/// prior OpenAI Chat assistant `tool_calls[]`.
fn openai_chat_call_context(messages: &[&RawValue]) -> CallContext {
    let mut ctx = CallContext::default();
    for raw_msg in messages {
        let Some(msg_members) = plan::parse_members(raw_msg.get()) else {
            continue;
        };
        if !member_str_eq(&msg_members, "role", "assistant") {
            continue;
        }
        let Some(calls_raw) = member(&msg_members, "tool_calls") else {
            continue;
        };
        let Ok(calls) = serde_json::from_str::<Vec<&RawValue>>(calls_raw.get()) else {
            continue;
        };
        for call in calls {
            let Some(cm) = plan::parse_members(call.get()) else {
                continue;
            };
            let Some(id) = member_str(&cm, "id") else {
                continue;
            };
            let Some(fn_raw) = member(&cm, "function") else {
                continue;
            };
            let Some(fm) = plan::parse_members(fn_raw.get()) else {
                continue;
            };
            let name = member_str(&fm, "name").unwrap_or_default();
            let args_raw = member(&fm, "arguments");
            if is_retrieval_call(&name, args_raw) {
                ctx.retrieval_ids.insert(id);
            } else {
                if let Some(path) = extract_file_path_from_args(&name, args_raw) {
                    ctx.file_paths.insert(id.clone(), path);
                }
                if let Some(cmd) = extract_command_from_args(args_raw) {
                    ctx.commands.insert(id, cmd);
                }
            }
        }
    }
    ctx
}

/// Collects retrieval call IDs, paired read file paths, and command hints from
/// prior OpenAI Responses `function_call` items.
fn openai_responses_call_context(items: &[&RawValue]) -> CallContext {
    let mut ctx = CallContext::default();
    for raw_item in items {
        let Some(im) = plan::parse_members(raw_item.get()) else {
            continue;
        };
        if !member_str_eq(&im, "type", "function_call") {
            continue;
        }
        let Some(id) = member_str(&im, "call_id") else {
            continue;
        };
        let name = member_str(&im, "name").unwrap_or_default();
        let args_raw = member(&im, "arguments");
        if is_retrieval_call(&name, args_raw) {
            ctx.retrieval_ids.insert(id);
        } else {
            if let Some(path) = extract_file_path_from_args(&name, args_raw) {
                ctx.file_paths.insert(id.clone(), path);
            }
            if let Some(cmd) = extract_command_from_args(args_raw) {
                ctx.commands.insert(id, cmd);
            }
        }
    }
    ctx
}

#[derive(Clone)]
struct GeminiCallMeta {
    id: Option<String>,
    is_retrieval: bool,
    file_path: Option<String>,
    command: Option<String>,
}

/// Stateful keyed + FIFO-by-name Gemini `functionCall` matcher mirroring
/// `justless_state::observations::gemini_outputs`.
#[derive(Default)]
struct GeminiCallContext {
    calls_by_id: HashMap<String, (String, GeminiCallMeta)>,
    calls_by_name: HashMap<String, VecDeque<GeminiCallMeta>>,
    last_model_unkeyed_retrieval_names: HashSet<String>,
}

impl GeminiCallContext {
    fn take_match(&mut self, fr_members: &[(String, &RawValue)]) -> Option<GeminiCallMeta> {
        let fr_id = non_empty_member_str(fr_members, "id");
        let fr_name = member_str(fr_members, "name").unwrap_or_default();
        if let Some(id) = fr_id {
            if let Some((fc_name, meta)) = self.calls_by_id.get(&id).cloned() {
                let lookup_name = if !fc_name.is_empty() {
                    fc_name
                } else {
                    fr_name
                };
                if let Some(queue) = self.calls_by_name.get_mut(&lookup_name)
                    && let Some(pos) = queue
                        .iter()
                        .position(|call| call.id.as_deref() == Some(id.as_str()))
                {
                    queue.remove(pos);
                }
                return Some(meta);
            }
            if let Some(queue) = self.calls_by_name.get_mut(&fr_name)
                && let Some(pos) = queue.iter().position(|call| call.id.is_none())
            {
                return queue.remove(pos);
            }
            return None;
        }
        let queue = self.calls_by_name.get_mut(&fr_name)?;
        let pos = queue
            .iter()
            .position(|call| call.id.is_none())
            .or_else(|| (!queue.is_empty()).then_some(0))?;
        queue.remove(pos)
    }
}

/// Collects Gemini `functionCall` retrieval guards, paired read file paths, and
/// command hints across prior `contents` turns and any pre-`cache_control` parts
/// of the final turn, consuming prior `functionResponse` entries so keyed and
/// unkeyed FIFO queues stay aligned with `observations::gemini_outputs`.
fn gemini_call_context(
    prior_contents: &[&RawValue],
    earlier_last_parts: &[&RawValue],
) -> GeminiCallContext {
    let mut ctx = GeminiCallContext::default();
    let last_model_idx = prior_contents.iter().rposition(|raw| {
        plan::parse_members(raw.get()).is_some_and(|m| member_str_eq(&m, "role", "model"))
    });
    for (idx, raw_entry) in prior_contents.iter().enumerate() {
        let Some(entry_members) = plan::parse_members(raw_entry.get()) else {
            continue;
        };
        let Some(parts_raw) = member(&entry_members, "parts") else {
            continue;
        };
        let Ok(parts) = serde_json::from_str::<Vec<&RawValue>>(parts_raw.get()) else {
            continue;
        };
        let is_last_model = Some(idx) == last_model_idx;
        for part in parts {
            let Some(pm) = plan::parse_members(part.get()) else {
                continue;
            };
            if let Some(fc_raw) =
                member(&pm, "functionCall").or_else(|| member(&pm, "function_call"))
                && let Some(fc_members) = plan::parse_members(fc_raw.get())
            {
                let name = member_str(&fc_members, "name").unwrap_or_default();
                let args_raw = member(&fc_members, "args");
                let call_id = non_empty_member_str(&fc_members, "id");
                let is_retrieval = is_retrieval_call(&name, args_raw);
                let file_path = (!is_retrieval)
                    .then(|| extract_file_path_from_args(&name, args_raw))
                    .flatten();
                let command = (!is_retrieval)
                    .then(|| extract_command_from_args(args_raw))
                    .flatten();
                let meta = GeminiCallMeta {
                    id: call_id.clone(),
                    is_retrieval,
                    file_path,
                    command,
                };
                if let Some(id) = call_id {
                    ctx.calls_by_id.insert(id, (name.clone(), meta.clone()));
                } else if is_retrieval && is_last_model && !name.is_empty() {
                    ctx.last_model_unkeyed_retrieval_names.insert(name.clone());
                }
                if !name.is_empty() {
                    ctx.calls_by_name.entry(name).or_default().push_back(meta);
                }
            }
            if let Some(fr_raw) =
                member(&pm, "functionResponse").or_else(|| member(&pm, "function_response"))
                && let Some(fr_members) = plan::parse_members(fr_raw.get())
            {
                let _ = ctx.take_match(&fr_members);
            }
        }
    }
    for part in earlier_last_parts {
        if let Some(pm) = plan::parse_members(part.get())
            && let Some(fr_raw) =
                member(&pm, "functionResponse").or_else(|| member(&pm, "function_response"))
            && let Some(fr_members) = plan::parse_members(fr_raw.get())
        {
            let _ = ctx.take_match(&fr_members);
        }
    }
    ctx
}

fn is_retrieval_call(name: &str, args_raw: Option<&RawValue>) -> bool {
    is_retrieval_tool_name(name) || args_have_retrieval_cmd(args_raw)
}

fn is_retrieval_op_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    ["recall", "log", "expand", "search"].iter().any(|op| {
        lower == *op
            || lower.ends_with(&format!("_{op}"))
            || lower.ends_with(&format!("-{op}"))
            || lower.ends_with(&format!(":{op}"))
            || lower.ends_with(&format!("/{op}"))
    })
}

fn is_retrieval_tool_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("justless")
        && ["recall", "log", "expand", "search"]
            .iter()
            .any(|op| lower.ends_with(op))
}

fn args_have_retrieval_cmd(args_raw: Option<&RawValue>) -> bool {
    let Some(raw) = args_raw else {
        return false;
    };
    let text = raw.get();
    if !text.contains("justless") && !text.contains("\\u") {
        return false;
    }
    let Ok(val) = serde_json::from_str::<Value>(text) else {
        return false;
    };
    value_has_retrieval_cmd(&val)
}

fn value_has_retrieval_cmd(val: &Value) -> bool {
    match val {
        Value::String(s) => {
            if contains_justless_retrieval_cmd(s) {
                return true;
            }
            let trimmed = s.trim_start();
            (trimmed.starts_with('{') || trimmed.starts_with('['))
                && serde_json::from_str::<Value>(trimmed)
                    .ok()
                    .is_some_and(|inner| value_has_retrieval_cmd(&inner))
        }
        Value::Array(items) => {
            if items.iter().all(Value::is_string) {
                let argv: Vec<&str> = items.iter().filter_map(Value::as_str).collect();
                if tokens_have_justless_retrieval(&argv) {
                    return true;
                }
            }
            items.iter().any(value_has_retrieval_cmd)
        }
        Value::Object(map) => map.values().any(value_has_retrieval_cmd),
        _ => false,
    }
}

/// Splits a shell command string on unquoted chaining operators (`;`, `&&`,
/// `||`, `|`, `&`, `\n`) so unspaced chains like `cd /repo&&justless recall id`
/// isolate each simple command without breaking quoted paths containing
/// metacharacters.
fn split_shell_segments(cmd: &str) -> Vec<&str> {
    let mut segments = Vec::new();
    let mut start = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for (idx, b) in cmd.bytes().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_single {
            if b == b'\'' {
                in_single = false;
            }
            continue;
        }
        if in_double {
            if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_double = false;
            }
            continue;
        }
        match b {
            b'\\' => escaped = true,
            b'\'' => in_single = true,
            b'"' => in_double = true,
            b';' | b'&' | b'|' | b'\n' => {
                let seg = cmd[start..idx].trim();
                if !seg.is_empty() {
                    segments.push(seg);
                }
                start = idx + 1;
            }
            _ => {}
        }
    }
    let tail = cmd[start..].trim();
    if !tail.is_empty() {
        segments.push(tail);
    }
    segments
}

fn tokens_have_justless_retrieval<S: AsRef<str>>(tokens: &[S]) -> bool {
    const OPS: [&str; 4] = ["recall", "log", "expand", "search"];
    for (i, token) in tokens.iter().enumerate() {
        let raw = token.as_ref();
        let raw = raw.strip_prefix("$(").unwrap_or(raw);
        let bin = raw.trim_matches(|c| matches!(c, '\'' | '"' | '(' | ')' | '`'));
        let name = bin.rsplit(['/', '\\']).next().unwrap_or(bin);
        if name != "justless" && name != "justless.exe" {
            continue;
        }
        let mut j = i + 1;
        while j < tokens.len() {
            let arg = tokens[j].as_ref().trim_matches(|c| matches!(c, '\'' | '"'));
            if arg == "--root" {
                j += 2;
            } else if arg.starts_with("--root=") {
                j += 1;
            } else {
                if OPS.contains(&arg) {
                    return true;
                }
                break;
            }
        }
    }
    false
}

fn contains_justless_retrieval_cmd(cmd: &str) -> bool {
    if !cmd.contains("justless") {
        return false;
    }
    for segment in split_shell_segments(cmd) {
        if !segment.contains("justless") {
            continue;
        }
        if let Some(tokens) = shlex::split(segment) {
            if tokens_have_justless_retrieval(&tokens) {
                return true;
            }
            // Handle nested shell wrappers such as `bash -lc "justless recall ..."`.
            let is_shell_wrapper = tokens.first().is_some_and(|first| {
                let base = first.rsplit(['/', '\\']).next().unwrap_or(first);
                matches!(
                    base.to_ascii_lowercase().as_str(),
                    "sh" | "bash" | "zsh" | "dash" | "ksh" | "fish" | "pwsh" | "cmd" | "cmd.exe"
                )
            });
            if is_shell_wrapper
                && tokens
                    .iter()
                    .skip(1)
                    .any(|arg| arg != segment && contains_justless_retrieval_cmd(arg))
            {
                return true;
            }
            if !segment.contains('\\') {
                continue;
            }
        }
        // Fallback for unbalanced quotes or unescaped Windows backslashes.
        let ws_tokens: Vec<&str> = segment.split_whitespace().collect();
        if tokens_have_justless_retrieval(&ws_tokens) {
            return true;
        }
    }
    false
}

fn live_enabled(options: &Options) -> bool {
    options.compact_live && options.compact_live_budget >= 256
}

fn member<'a>(members: &[(String, &'a RawValue)], key: &str) -> Option<&'a RawValue> {
    members
        .iter()
        .find_map(|(name, value)| (name == key).then_some(*value))
}

fn member_str_eq(members: &[(String, &RawValue)], key: &str, expected: &str) -> bool {
    member(members, key)
        .and_then(|raw| serde_json::from_str::<String>(raw.get()).ok())
        .as_deref()
        == Some(expected)
}

fn has_non_null_member(members: &[(String, &RawValue)], key: &str) -> bool {
    member(members, key).is_some_and(|raw| raw.get().trim() != "null")
}

fn has_role(messages: &[&RawValue], role: &str) -> bool {
    messages.iter().any(|raw| {
        plan::parse_members(raw.get()).is_some_and(|members| member_str_eq(&members, "role", role))
    })
}

/// Returns the trailing slice strictly after the last item containing a non-null
/// `cache_control` breakpoint so cached prefixes are never mutated.
fn after_last_cache_control<'a>(items: &'a [&'a RawValue]) -> &'a [&'a RawValue] {
    let last_breakpoint = items
        .iter()
        .enumerate()
        .rev()
        .find_map(|(idx, raw)| raw_has_cache_control(raw.get()).then_some(idx));
    &items[last_breakpoint.map_or(0, |idx| idx + 1)..]
}

/// Returns the trailing slice strictly after the last Anthropic block carrying
/// a `cache_control` breakpoint or a signed `thinking` / `redacted_thinking` block.
fn after_last_anthropic_protected_block<'a>(items: &'a [&'a RawValue]) -> &'a [&'a RawValue] {
    let last_protected = items.iter().enumerate().rev().find_map(|(idx, raw)| {
        let protected = raw_has_cache_control(raw.get())
            || plan::parse_members(raw.get()).is_some_and(|m| {
                member_str(&m, "type")
                    .is_some_and(|t| matches!(t.as_str(), "thinking" | "redacted_thinking"))
            });
        protected.then_some(idx)
    });
    &items[last_protected.map_or(0, |idx| idx + 1)..]
}

/// Returns the trailing slice strictly after the last Gemini part carrying a
/// `cache_control` breakpoint or a `thought` / `thoughtSignature` field so
/// signed reasoning prefixes are never mutated.
fn after_last_gemini_protected_part<'a>(parts: &'a [&'a RawValue]) -> &'a [&'a RawValue] {
    let last_protected = parts.iter().enumerate().rev().find_map(|(idx, raw)| {
        let protected = raw_has_cache_control(raw.get())
            || plan::parse_members(raw.get()).is_some_and(|m| is_gemini_thought_part(&m));
        protected.then_some(idx)
    });
    &parts[last_protected.map_or(0, |idx| idx + 1)..]
}

#[allow(clippy::too_many_arguments)]
fn replay_field_raw(
    body: &Body<'_>,
    field_raw: &RawValue,
    text_types: &[&str],
    endpoint: StickyEndpoint,
    locator: &StickyLocator,
    turn_idx: usize,
    sticky: Option<&Mutex<StickyCache>>,
    min_before: Option<usize>,
    mut track_unkeyed: Option<(usize, &mut HashSet<StickyKey>)>,
    replacements: &mut Vec<Replacement>,
) {
    let trimmed = field_raw.get().trim_start();
    if trimmed.starts_with('"') {
        replay_string_raw(
            body,
            field_raw,
            endpoint,
            locator,
            turn_idx,
            sticky,
            min_before,
            track_unkeyed,
            replacements,
        );
    } else if trimmed.starts_with('[') {
        let Ok(inner_blocks) = serde_json::from_str::<Vec<&RawValue>>(field_raw.get()) else {
            return;
        };
        for (idx, inner) in inner_blocks.into_iter().enumerate() {
            let Some(inner_members) = plan::parse_members(inner.get()) else {
                continue;
            };
            let is_text = member(&inner_members, "type")
                .and_then(|k| serde_json::from_str::<String>(k.get()).ok())
                .is_some_and(|kind| text_types.contains(&kind.as_str()));
            if !is_text {
                continue;
            }
            let Some(text_raw) = member(&inner_members, "text") else {
                continue;
            };
            if !text_raw.get().trim_start().starts_with('"') {
                continue;
            }
            let block_locator = locator.with_block_idx(idx);
            let sub_track = track_unkeyed.as_mut().map(|(min, set)| (*min, &mut **set));
            replay_string_raw(
                body,
                text_raw,
                endpoint,
                &block_locator,
                turn_idx,
                sticky,
                min_before,
                sub_track,
                replacements,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn replay_string_raw(
    body: &Body<'_>,
    raw_string: &RawValue,
    endpoint: StickyEndpoint,
    locator: &StickyLocator,
    turn_idx: usize,
    sticky: Option<&Mutex<StickyCache>>,
    min_before: Option<usize>,
    track_unkeyed: Option<(usize, &mut HashSet<StickyKey>)>,
    replacements: &mut Vec<Replacement>,
) {
    let wire_len = raw_string.get().len();
    let min_wire_sticky = min_before.map(|m| m.saturating_add(2));
    let min_wire_track = track_unkeyed.as_ref().map(|(m, _)| m.saturating_add(2));
    let can_hit_sticky = min_wire_sticky.is_some_and(|m| wire_len >= m);
    let can_track = min_wire_track.is_some_and(|m| wire_len >= m);
    if !can_hit_sticky && !can_track {
        return;
    }
    let Ok(raw_text) = serde_json::from_str::<String>(raw_string.get()) else {
        return;
    };
    let key = StickyKey {
        endpoint,
        locator: locator.clone(),
        raw_sha256: sha256_str(&raw_text),
    };
    if can_hit_sticky
        && let Some(entry) = sticky_lookup(sticky, &key, turn_idx)
        && entry.encoded_json.len() < wire_len
    {
        let (start, end) = body.span(raw_string);
        replacements.push(Replacement {
            start,
            end,
            encoded_json: entry.encoded_json,
            before_bytes: entry.before_bytes,
            after_bytes: entry.after_bytes,
            is_sticky_replay: true,
        });
        return;
    }
    if let Some((live_min_bytes, seen)) = track_unkeyed
        && raw_text.len() >= live_min_bytes
    {
        seen.insert(key);
    }
}

#[allow(clippy::too_many_arguments)]
fn compact_field_raw(
    ws: &Workspace,
    body: &Body<'_>,
    field_raw: &RawValue,
    text_types: &[&str],
    options: &Options,
    endpoint: StickyEndpoint,
    locator: Option<&StickyLocator>,
    file_hint: Option<&str>,
    cmd_hint: Option<&str>,
    turn_idx: usize,
    sticky: Option<&Mutex<StickyCache>>,
    earlier_raw_unkeyed: Option<&HashSet<StickyKey>>,
    redactor: &mut Option<Option<&'static justless_core::redact::Redactor>>,
    replacements: &mut Vec<Replacement>,
    pending_sticky: &mut Vec<(StickyKey, StickyEntry)>,
) {
    let trimmed = field_raw.get().trim_start();
    if trimmed.starts_with('"') {
        if let Some(rep) = compact_string_raw(
            ws,
            body,
            field_raw,
            options,
            endpoint,
            locator,
            file_hint,
            cmd_hint,
            turn_idx,
            sticky,
            earlier_raw_unkeyed,
            redactor,
            pending_sticky,
        ) {
            replacements.push(rep);
        }
    } else if trimmed.starts_with('[') {
        let Ok(inner_blocks) = serde_json::from_str::<Vec<&RawValue>>(field_raw.get()) else {
            return;
        };
        // Only compact plain text parts strictly after any nested `cache_control`
        // (or Anthropic signed `thinking` block); images, documents, files,
        // thinking blocks, and other block types stay byte-for-byte untouched.
        let eligible = if endpoint == StickyEndpoint::Anthropic {
            after_last_anthropic_protected_block(&inner_blocks)
        } else {
            after_last_cache_control(&inner_blocks)
        };
        let split = inner_blocks.len() - eligible.len();
        for (offset, inner) in eligible.iter().enumerate() {
            let block_idx = split + offset;
            let Some(inner_members) = plan::parse_members(inner.get()) else {
                continue;
            };
            if has_non_null_member(&inner_members, "cache_control") {
                continue;
            }
            let is_text = member(&inner_members, "type")
                .and_then(|k| serde_json::from_str::<String>(k.get()).ok())
                .is_some_and(|kind| text_types.contains(&kind.as_str()));
            if !is_text {
                continue;
            }
            let Some(text_raw) = member(&inner_members, "text") else {
                continue;
            };
            if !text_raw.get().trim_start().starts_with('"') {
                continue;
            }
            let block_locator = locator.map(|loc| loc.with_block_idx(block_idx));
            if let Some(rep) = compact_string_raw(
                ws,
                body,
                text_raw,
                options,
                endpoint,
                block_locator.as_ref(),
                file_hint,
                cmd_hint,
                turn_idx,
                sticky,
                earlier_raw_unkeyed,
                redactor,
                pending_sticky,
            ) {
                replacements.push(rep);
            }
        }
    }
}

fn apply_replacements(
    body: &Body<'_>,
    mut replacements: Vec<Replacement>,
    pending_sticky: Vec<(StickyKey, StickyEntry)>,
) -> Option<LiveResult> {
    if replacements.is_empty() {
        return None;
    }

    replacements.sort_by_key(|r| r.start);
    // Sanity check: spans must be strictly non-overlapping and within body.
    let src = body.text().as_bytes();
    let mut prev_end = 0usize;
    for r in &replacements {
        if r.start < prev_end || r.start > r.end || r.end > src.len() {
            return None;
        }
        prev_end = r.end;
    }

    let mut out = Vec::with_capacity(src.len());
    let mut cursor = 0usize;
    let mut stats = LiveCompacted::default();
    let mut sticky_replayed = 0u64;
    for r in replacements {
        out.extend_from_slice(&src[cursor..r.start]);
        out.extend_from_slice(r.encoded_json.as_bytes());
        cursor = r.end;
        if r.is_sticky_replay {
            sticky_replayed += 1;
        } else {
            stats.results += 1;
            stats.bytes_before += r.before_bytes;
            stats.bytes_after += r.after_bytes;
        }
    }
    out.extend_from_slice(&src[cursor..]);
    stats.saved_bytes = stats.bytes_before.saturating_sub(stats.bytes_after);
    stats.est_tokens = stats.saved_bytes.div_ceil(4);

    // Final invariant: outbound JSON body must actually be smaller.
    if out.len() >= src.len() {
        return None;
    }
    Some(LiveResult {
        body: out,
        stats,
        sticky_replayed,
        pending_sticky,
    })
}

/// Checks whether a raw JSON block contains any non-null `cache_control` key
/// (either on the block itself or on any nested object inside it).
fn raw_has_cache_control(raw: &str) -> bool {
    // Fast path: avoid full Value parse when `cache_control` (or unicode escape) is absent.
    if !raw.contains("cache_control") && !raw.contains("\\u") {
        return false;
    }
    match serde_json::from_str::<Value>(raw) {
        Ok(value) => value_has_cache_control(&value),
        // Fail safe: if we cannot parse the block, treat it as protected.
        Err(_) => true,
    }
}

fn value_has_cache_control(value: &Value) -> bool {
    match value {
        Value::Object(map) => map
            .iter()
            .any(|(k, v)| (k == "cache_control" && !v.is_null()) || value_has_cache_control(v)),
        Value::Array(items) => items.iter().any(value_has_cache_control),
        _ => false,
    }
}

#[allow(clippy::too_many_arguments)]
fn compact_string_raw(
    ws: &Workspace,
    body: &Body<'_>,
    raw_string: &RawValue,
    options: &Options,
    endpoint: StickyEndpoint,
    locator: Option<&StickyLocator>,
    file_hint: Option<&str>,
    cmd_hint: Option<&str>,
    turn_idx: usize,
    sticky: Option<&Mutex<StickyCache>>,
    earlier_raw_unkeyed: Option<&HashSet<StickyKey>>,
    redactor: &mut Option<Option<&'static justless_core::redact::Redactor>>,
    pending_sticky: &mut Vec<(StickyKey, StickyEntry)>,
) -> Option<Replacement> {
    // Strict secret-path & explicit machine/mutating command fail-open guard:
    // secret files (`.tfvars`, `*.auto.tfvars`, `*.tfvars.json`, `terraform.tfstate*`,
    // `.env*`, `*.pem`, `*.key`, `.npmrc`, `.netrc`, `.ssh/`, `.aws/`, etc.) and
    // explicit machine/mutating bypass commands (`pip-audit -fjson`, `pip-audit --fix`,
    // `bundle-audit check -Fjson`, `bundle-audit check -lu`, `bundle-audit update`,
    // `helm history -ojson`, `docker compose ps --format json`, etc.) are NEVER
    // outlined, NEVER compacted, and NEVER value-cached in `StickyCache`.
    if file_hint.is_some_and(is_secret_path)
        || cmd_hint.is_some_and(tool_views::cmd_hint_rejects_live_compaction)
    {
        return None;
    }
    let raw_text: String = serde_json::from_str(raw_string.get()).ok()?;
    let before = raw_text.len();
    if before < options.compact_live_min_bytes {
        return None;
    }
    if already_justless_payload(&raw_text) || raw_text.contains('\0') {
        return None;
    }
    if contains_k8s_secret_manifest(&raw_text, file_hint)
        || json_str_has_secret_guard(&raw_text, file_hint)
    {
        return None;
    }

    let sticky_key = locator.map(|loc| StickyKey {
        endpoint,
        locator: loc.clone(),
        raw_sha256: sha256_str(&raw_text),
    });

    // If this exact live-tail result was already committed on an earlier 2xx
    // call (e.g. a repeated request), reuse the exact wire-encoded JSON literal.
    if let Some(key) = sticky_key.as_ref()
        && let Some(entry) = sticky_lookup(sticky, key, turn_idx)
        && entry.encoded_json.len() < raw_string.get().len()
    {
        let (start, end) = body.span(raw_string);
        return Some(Replacement {
            start,
            end,
            encoded_json: entry.encoded_json,
            before_bytes: entry.before_bytes,
            after_bytes: entry.after_bytes,
            is_sticky_replay: false,
        });
    }

    let active_redactor = *redactor.get_or_insert_with(|| justless_core::redact::for_workspace(ws));
    let safe: Cow<'_, str> = match active_redactor {
        Some(r) => r.text(&raw_text),
        None => Cow::Borrowed(&raw_text),
    };

    // Effective target budget: both <= compact_live_budget AND saves >= 30%.
    let max_for_30pct = before.saturating_mul(100 - MIN_SAVED_PERCENT) / 100;
    let effective_target = options.compact_live_budget.min(max_for_30pct);

    // Try JSON tool-output envelope unwrapping first so the re-encoded payload
    // stays 100% valid JSON (embedding the recall footer inside the unwrapped
    // dominant string field while archiving the exact original JSON envelope).
    let final_text = if let Some(envelope_json) = compact_json_envelope_for_live(
        ws,
        &raw_text,
        safe.as_ref(),
        active_redactor,
        options,
        effective_target,
        file_hint,
        cmd_hint,
    ) {
        envelope_json
    } else {
        // Exact upper bound on the footer length so compacted body + footer fits cleanly.
        let max_footer_len = footer_len_upper_bound(before, effective_target, file_hint.is_some());
        let body_budget = effective_target.saturating_sub(max_footer_len);
        if body_budget < 128 {
            return None;
        }

        let compacted = compact_payload(safe.as_ref(), body_budget, &ws.root, file_hint, cmd_hint)?;
        let raw_compacted = compacted.body.trim_end_matches('\n');
        // Defense-in-depth: re-redact after compaction in case a structured
        // decoder (such as `jsonview`) decoded JSON `\uXXXX` / `\/` escapes.
        let redacted_compacted: Cow<'_, str> = match active_redactor {
            Some(r) => r.text(raw_compacted),
            None => Cow::Borrowed(raw_compacted),
        };
        let compacted_body = redacted_compacted.as_ref();
        if compacted_body.is_empty() {
            return None;
        }

        // Verify exact total size & >= 30% reduction BEFORE writing to the archive so
        // non-qualifying blocks never touch disk.
        let expected_total =
            exact_total_len(compacted_body.len(), before, compacted.recall_range_hint)?;
        if expected_total > options.compact_live_budget || expected_total >= before {
            return None;
        }
        if expected_total.saturating_mul(100) > before.saturating_mul(100 - MIN_SAVED_PERCENT) {
            return None;
        }

        // Archive the exact unredacted original bytes BEFORE replacing.
        // Fail open on any archive error.
        let id = justless_state::observations::archive(ws, &Value::String(raw_text)).ok()?;
        if id.len() != OBSERVATION_ID_LEN {
            return None;
        }

        let range_hint = footer_range_hint(compacted.recall_range_hint);
        let text = format!(
            "{compacted_body}\n[justless recall {id}{range_hint} · compacted {expected_total} of {before} bytes]"
        );
        debug_assert_eq!(text.len(), expected_total);
        text
    };

    let encoded_json = serde_json::to_string(&final_text).ok()?;
    if encoded_json.len() >= raw_string.get().len() {
        return None;
    }

    let after_bytes = final_text.len() as u64;
    if let Some(key) = sticky_key {
        let min_turn_index = if matches!(key.locator, StickyLocator::GeminiUnkeyed { .. })
            && earlier_raw_unkeyed.is_some_and(|seen| seen.contains(&key))
        {
            turn_idx
        } else {
            0
        };
        pending_sticky.push((
            key,
            StickyEntry {
                encoded_json: encoded_json.clone(),
                before_bytes: before as u64,
                after_bytes,
                min_turn_index,
            },
        ));
    }

    let (start, end) = body.span(raw_string);
    Some(Replacement {
        start,
        end,
        encoded_json,
        before_bytes: before as u64,
        after_bytes,
        is_sticky_replay: false,
    })
}

/// Compacts a structured non-string Gemini `functionResponse.response` JSON
/// object (e.g. `{"items": [...]}`) into `{"output": "<compacted>\n[justless recall ...]"}`,
/// preserving Gemini's strict JSON-object invariant while archiving the exact
/// unredacted original `Value::Object` for lossless `justless recall`.
#[allow(clippy::too_many_arguments)]
fn compact_gemini_structured_response_raw(
    ws: &Workspace,
    body: &Body<'_>,
    resp_raw: &RawValue,
    options: &Options,
    locator: Option<&StickyLocator>,
    file_hint: Option<&str>,
    cmd_hint: Option<&str>,
    turn_idx: usize,
    sticky: Option<&Mutex<StickyCache>>,
    earlier_raw_unkeyed: Option<&HashSet<StickyKey>>,
    redactor: &mut Option<Option<&'static justless_core::redact::Redactor>>,
    pending_sticky: &mut Vec<(StickyKey, StickyEntry)>,
) -> Option<Replacement> {
    if file_hint.is_some_and(is_secret_path)
        || cmd_hint.is_some_and(tool_views::cmd_hint_rejects_live_compaction)
    {
        return None;
    }
    let raw_obj = resp_raw.get();
    let before = raw_obj.len();
    if before < options.compact_live_min_bytes || raw_obj.contains('\0') {
        return None;
    }
    let orig_val: Value = serde_json::from_str(raw_obj).ok()?;
    if !orig_val.is_object()
        || json_value_is_k8s_secret(&orig_val)
        || json_value_has_secret_guard(
            &orig_val,
            file_hint.filter(|p| is_explicit_manifest_path(p)),
            0,
        )
    {
        return None;
    }

    let sticky_key = locator.map(|loc| StickyKey {
        endpoint: StickyEndpoint::Gemini,
        locator: loc.clone(),
        raw_sha256: sha256_str(raw_obj),
    });

    if let Some(key) = sticky_key.as_ref()
        && let Some(entry) = sticky_lookup(sticky, key, turn_idx)
        && entry.encoded_json.len() < before
    {
        let (start, end) = body.span(resp_raw);
        return Some(Replacement {
            start,
            end,
            encoded_json: entry.encoded_json,
            before_bytes: entry.before_bytes,
            after_bytes: entry.after_bytes,
            is_sticky_replay: false,
        });
    }

    let active_redactor = *redactor.get_or_insert_with(|| justless_core::redact::for_workspace(ws));
    // Decode JSON `\uXXXX` / `\/` escapes before redaction so secrets obfuscated
    // with unicode escapes (e.g. `\u0067hp_...`) are redacted before `jsonview`
    // decodes and compacts the structured response.
    let decoded_obj: Option<String> = if raw_obj.contains("\\u") || raw_obj.contains("\\/") {
        if raw_obj.contains('\n') {
            serde_json::to_string_pretty(&orig_val).ok()
        } else {
            serde_json::to_string(&orig_val).ok()
        }
    } else {
        None
    };
    let redact_input = decoded_obj.as_deref().unwrap_or(raw_obj);
    let safe: Cow<'_, str> = match active_redactor {
        Some(r) => r.text(redact_input),
        None => Cow::Borrowed(redact_input),
    };

    let max_for_30pct = before.saturating_mul(100 - MIN_SAVED_PERCENT) / 100;
    let effective_target = options.compact_live_budget.min(max_for_30pct);
    // `{"output":"..."}` wrapper (13 bytes) + JSON-escaped footer overhead.
    let footer_json_reserve = footer_len_upper_bound(before, effective_target, false) + 18;
    let content_budget = effective_target.saturating_sub(footer_json_reserve);
    if content_budget < 128 {
        return None;
    }

    let dummy_id = "0".repeat(OBSERVATION_ID_LEN);
    let mut try_budget = (content_budget * 85 / 100).max(128);
    let mut accepted: Option<(String, usize)> = None;

    for _ in 0..3 {
        let Some(compacted) = compact_payload(safe.as_ref(), try_budget, &ws.root, None, None)
        else {
            break;
        };
        let raw_compacted = compacted.body.trim_end_matches('\n');
        let redacted_compacted: Cow<'_, str> = match active_redactor {
            Some(r) => r.text(raw_compacted),
            None => Cow::Borrowed(raw_compacted),
        };
        let compacted_body = redacted_compacted.as_ref();
        if compacted_body.is_empty() {
            break;
        }
        let mut guess = effective_target;
        let mut solved_total = None;
        let mut last_len = 0usize;
        for _ in 0..4 {
            let inner = format!(
                "{compacted_body}\n[justless recall {dummy_id} · compacted {guess} of {before} bytes]"
            );
            let encoded = format!("{{\"output\":{}}}", serde_json::to_string(&inner).ok()?);
            last_len = encoded.len();
            if last_len == guess {
                solved_total = Some(last_len);
                break;
            }
            guess = last_len;
        }
        if let Some(total) = solved_total
            && total <= effective_target
            && total <= options.compact_live_budget
            && total < before
            && total.saturating_mul(100) <= before.saturating_mul(100 - MIN_SAVED_PERCENT)
        {
            accepted = Some((compacted_body.to_owned(), total));
            break;
        }
        if last_len > effective_target {
            let over = last_len - effective_target;
            let next_budget = compacted_body
                .len()
                .min(try_budget)
                .saturating_sub(over + over / 4 + 48);
            if next_budget < 128 || next_budget >= try_budget {
                break;
            }
            try_budget = next_budget;
        } else {
            break;
        }
    }

    let (compacted_body, expected_total) = accepted?;

    // Archive the exact unredacted original JSON object BEFORE replacing.
    let id = justless_state::observations::archive(ws, &orig_val).ok()?;
    if id.len() != OBSERVATION_ID_LEN {
        return None;
    }
    let inner = format!(
        "{compacted_body}\n[justless recall {id} · compacted {expected_total} of {before} bytes]"
    );
    let encoded_json = format!("{{\"output\":{}}}", serde_json::to_string(&inner).ok()?);
    debug_assert_eq!(encoded_json.len(), expected_total);
    if encoded_json.len() >= before {
        return None;
    }

    let after_bytes = encoded_json.len() as u64;
    if let Some(key) = sticky_key {
        let min_turn_index = if matches!(key.locator, StickyLocator::GeminiUnkeyed { .. })
            && earlier_raw_unkeyed.is_some_and(|seen| seen.contains(&key))
        {
            turn_idx
        } else {
            0
        };
        pending_sticky.push((
            key,
            StickyEntry {
                encoded_json: encoded_json.clone(),
                before_bytes: before as u64,
                after_bytes,
                min_turn_index,
            },
        ));
    }

    let (start, end) = body.span(resp_raw);
    Some(Replacement {
        start,
        end,
        encoded_json,
        before_bytes: before as u64,
        after_bytes,
        is_sticky_replay: false,
    })
}

fn already_justless(text: &str) -> bool {
    if text.starts_with("[justless ") || text.trim_start().starts_with("[justless ") {
        return true;
    }
    // Also skip results already carrying a live-zone recall footer.
    text.trim_end()
        .rsplit('\n')
        .next()
        .is_some_and(|last| last.starts_with("[justless recall ") && last.ends_with(']'))
}

fn already_justless_payload(text: &str) -> bool {
    if already_justless(text) {
        return true;
    }
    // Also skip JSON tool-output envelopes whose dominant string already carries
    // a Justless marker or live-zone recall footer.
    let trimmed = text.trim();
    if trimmed.starts_with('{')
        && trimmed.contains("[justless ")
        && let Some(env) = find_json_envelope_raw(trimmed, 1)
    {
        return already_justless(&env.inner);
    }
    false
}

fn footer_range_hint(recall_range_hint: bool) -> &'static str {
    if recall_range_hint {
        " --from A --to B"
    } else {
        ""
    }
}

/// Exact byte length of `"\n[justless recall <64-hex>[ --from A --to B] · compacted <total> of <before> bytes]"`
/// excluding the decimal digits of `<total>`.
fn footer_fixed_len(before: usize, recall_range_hint: bool) -> usize {
    "\n[justless recall  · compacted  of  bytes]".len()
        + OBSERVATION_ID_LEN
        + footer_range_hint(recall_range_hint).len()
        + before.to_string().len()
}

fn footer_len_upper_bound(before: usize, target: usize, recall_range_hint: bool) -> usize {
    footer_fixed_len(before, recall_range_hint) + target.max(1).to_string().len()
}

/// Solves `total == body_len + footer_fixed_len(before, recall_range_hint) + digits(total)` exactly.
fn exact_total_len(body_len: usize, before: usize, recall_range_hint: bool) -> Option<usize> {
    let base = body_len.checked_add(footer_fixed_len(before, recall_range_hint))?;
    for digits in 1..=20 {
        let candidate = base.checked_add(digits)?;
        if candidate.to_string().len() == digits {
            return Some(candidate);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// JSON tool-output envelope unwrapping

struct JsonEnvelope<'a> {
    members: Vec<(String, &'a RawValue)>,
    dominant_idx: usize,
    inner: String,
}

/// Parses a JSON object with a single dominant string field (`>= 70%` of the
/// trimmed payload bytes) without filtering on `already_justless`.
fn find_json_envelope_raw(trimmed: &str, min_inner_len: usize) -> Option<JsonEnvelope<'_>> {
    if !trimmed.starts_with('{') || !trimmed.ends_with('}') {
        return None;
    }
    let members = plan::parse_members(trimmed)?;
    let has_binary_mime = member_str(&members, "mimeType")
        .or_else(|| member_str(&members, "mime_type"))
        .is_some_and(|m| {
            let lower = m.to_ascii_lowercase();
            !lower.starts_with("text/") && lower != "application/json"
        });
    let total_len = trimmed.len();
    let mut dominant: Option<(usize, &RawValue)> = None;
    for (idx, (key, raw_val)) in members.iter().enumerate() {
        if has_binary_mime && key == "data" {
            continue;
        }
        let raw_text = raw_val.get().trim();
        if !raw_text.starts_with('"') {
            continue;
        }
        if raw_text.len().saturating_mul(100) >= total_len.saturating_mul(70) {
            if dominant.is_some() {
                return None;
            }
            dominant = Some((idx, *raw_val));
        }
    }
    let (dominant_idx, raw_val) = dominant?;
    let inner: String = serde_json::from_str(raw_val.get()).ok()?;
    if inner.len() < min_inner_len || inner.contains('\0') {
        return None;
    }
    Some(JsonEnvelope {
        members,
        dominant_idx,
        inner,
    })
}

fn find_json_envelope(text: &str) -> Option<JsonEnvelope<'_>> {
    let trimmed = text.trim();
    if trimmed.len() > MAX_STRUCTURED_BYTES {
        return None;
    }
    let env = find_json_envelope_raw(trimmed, 1024)?;
    if already_justless(&env.inner) {
        return None;
    }
    Some(env)
}

/// Re-encodes a JSON envelope preserving exact original key order and all
/// sibling metadata values while replacing the dominant string field.
fn encode_json_envelope(
    members: &[(String, &RawValue)],
    dominant_idx: usize,
    replacement_inner: &str,
) -> Option<String> {
    let mut out = String::with_capacity(replacement_inner.len() + 128);
    out.push('{');
    for (idx, (key, raw_val)) in members.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push_str(&serde_json::to_string(key).ok()?);
        out.push(':');
        if idx == dominant_idx {
            out.push_str(&serde_json::to_string(replacement_inner).ok()?);
        } else {
            let trimmed = raw_val.get().trim();
            if !trimmed.contains('\n') {
                out.push_str(trimmed);
            } else if let Ok(val) = serde_json::from_str::<Value>(trimmed)
                && let Ok(compact_val) = serde_json::to_string(&val)
            {
                out.push_str(&compact_val);
            } else {
                out.push_str(trimmed);
            }
        }
    }
    out.push('}');
    Some(out)
}

/// Unwraps a JSON tool-output envelope for live-zone compaction, recursively
/// compacts the dominant string field, embeds the exact recall footer inside
/// that string field, archives the exact unredacted original `raw_text`, and
/// returns a **100% valid JSON object** strictly within `effective_target`.
#[allow(clippy::too_many_arguments)]
fn compact_json_envelope_for_live(
    ws: &Workspace,
    raw_text: &str,
    safe: &str,
    active_redactor: Option<&justless_core::redact::Redactor>,
    options: &Options,
    effective_target: usize,
    file_hint: Option<&str>,
    cmd_hint: Option<&str>,
) -> Option<String> {
    let env = find_json_envelope(safe)?;
    let env_path = envelope_file_hint(&env.members);
    let inner_file_hint = merge_envelope_file_hint(file_hint, env_path.as_deref());
    if inner_file_hint.is_some_and(is_secret_path) {
        return None;
    }
    // Re-redact the decoded string so secrets obfuscated by JSON escapes
    // (such as `\u0067hp_...` or `\/`) are always redacted before compaction.
    let safe_inner: Cow<'_, str> = match active_redactor {
        Some(r) => r.text(&env.inner),
        None => Cow::Borrowed(&env.inner),
    };
    let before = raw_text.len();
    let empty_envelope = encode_json_envelope(&env.members, env.dominant_idx, "")?;
    // `\n` inside JSON encodes as `\\n` (+1 byte over raw footer length).
    let footer_json_reserve = footer_len_upper_bound(before, effective_target, false) + 4;
    let json_content_budget =
        effective_target.saturating_sub(empty_envelope.len() + footer_json_reserve);
    if json_content_budget < 128 {
        return None;
    }

    let dummy_id = "0".repeat(OBSERVATION_ID_LEN);
    let mut try_budget = (json_content_budget * 85 / 100).max(128);
    let mut accepted: Option<(String, usize)> = None;

    for _ in 0..3 {
        let Some(compacted) = compact_payload_depth(
            safe_inner.as_ref(),
            try_budget,
            &ws.root,
            1,
            inner_file_hint,
            cmd_hint,
        ) else {
            break;
        };
        let raw_compacted = compacted.body.trim_end_matches('\n');
        let redacted_compacted: Cow<'_, str> = match active_redactor {
            Some(r) => r.text(raw_compacted),
            None => Cow::Borrowed(raw_compacted),
        };
        let compacted_inner = redacted_compacted.as_ref();
        if compacted_inner.is_empty() {
            break;
        }
        // Solve fixed-point total serialized JSON byte length with dummy 64-hex ID.
        let mut guess = effective_target;
        let mut solved_total = None;
        let mut last_len = 0usize;
        for _ in 0..4 {
            let inner_with_footer = format!(
                "{compacted_inner}\n[justless recall {dummy_id} · compacted {guess} of {before} bytes]"
            );
            let candidate =
                encode_json_envelope(&env.members, env.dominant_idx, &inner_with_footer)?;
            last_len = candidate.len();
            if last_len == guess {
                solved_total = Some(last_len);
                break;
            }
            guess = last_len;
        }
        if let Some(total) = solved_total
            && total <= effective_target
            && total <= options.compact_live_budget
            && total < before
            && total.saturating_mul(100) <= before.saturating_mul(100 - MIN_SAVED_PERCENT)
        {
            accepted = Some((compacted_inner.to_owned(), total));
            break;
        }
        // Shrink inner budget if JSON escaping pushed the envelope slightly over target.
        if last_len > effective_target {
            let over = last_len - effective_target;
            let next_budget = compacted_inner
                .len()
                .min(try_budget)
                .saturating_sub(over + over / 4 + 48);
            if next_budget < 128 || next_budget >= try_budget {
                break;
            }
            try_budget = next_budget;
        } else {
            break;
        }
    }

    let (compacted_inner, expected_total) = accepted?;

    // Archive the exact unredacted original JSON envelope BEFORE replacing.
    let id = justless_state::observations::archive(ws, &Value::String(raw_text.to_owned())).ok()?;
    if id.len() != OBSERVATION_ID_LEN {
        return None;
    }
    let inner_with_footer = format!(
        "{compacted_inner}\n[justless recall {id} · compacted {expected_total} of {before} bytes]"
    );
    let final_json = encode_json_envelope(&env.members, env.dominant_idx, &inner_with_footer)?;
    debug_assert_eq!(final_json.len(), expected_total);
    Some(final_json)
}

/// Unwraps a JSON tool-output envelope inside `compact_payload_depth` (without
/// adding a recall footer) before falling back to `bound_json_view`.
fn try_compact_json_envelope_inner(
    text: &str,
    budget: usize,
    workspace_root: &Path,
    depth: usize,
    file_hint: Option<&str>,
    cmd_hint: Option<&str>,
) -> Option<String> {
    if depth >= MAX_ENVELOPE_DEPTH {
        return None;
    }
    if file_hint.is_some_and(is_secret_path)
        || cmd_hint.is_some_and(tool_views::cmd_hint_rejects_live_compaction)
        || json_str_has_secret_guard(text, file_hint)
    {
        return None;
    }
    let env = find_json_envelope(text)?;
    let env_path = envelope_file_hint(&env.members);
    let inner_file_hint = merge_envelope_file_hint(file_hint, env_path.as_deref());
    if inner_file_hint.is_some_and(is_secret_path)
        || contains_k8s_secret_manifest(&env.inner, inner_file_hint)
    {
        return None;
    }
    let empty_envelope = encode_json_envelope(&env.members, env.dominant_idx, "")?;
    let json_content_budget = budget.saturating_sub(empty_envelope.len());
    if json_content_budget < 128 {
        return None;
    }

    let mut try_budget = (json_content_budget * 85 / 100).max(128);
    for _ in 0..3 {
        let compacted = compact_payload_depth(
            &env.inner,
            try_budget,
            workspace_root,
            depth + 1,
            inner_file_hint,
            cmd_hint,
        )?;
        let compacted_inner = compacted.body.trim_end_matches('\n');
        if compacted_inner.is_empty() {
            return None;
        }
        let encoded = encode_json_envelope(&env.members, env.dominant_idx, compacted_inner)?;
        if encoded.len() <= budget && encoded.len() < text.len() {
            return Some(encoded);
        }
        if encoded.len() > budget {
            let over = encoded.len() - budget;
            let next_budget = compacted_inner
                .len()
                .min(try_budget)
                .saturating_sub(over + over / 4 + 48);
            if next_budget < 128 || next_budget >= try_budget {
                return None;
            }
            try_budget = next_budget;
        } else {
            return None;
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Source code & Markdown structural outlining (Tree-sitter / syn / config)

#[derive(Clone, Copy, PartialEq, Eq)]
enum GutterKind {
    Arrow,      // `123→`
    Tab,        // `123\t`
    PipeSpaced, // `   123 | ` or `   123 |`
    Pipe,       // `   123| ` or `   123|`
    ColonSpace, // `123: ` or `123:`
}

fn split_line_ending(line: &str) -> (&str, &str) {
    if let Some(body) = line.strip_suffix("\r\n") {
        (body, "\r\n")
    } else if let Some(body) = line.strip_suffix('\n') {
        (body, "\n")
    } else {
        (line, "")
    }
}

fn parse_gutter_line(
    line: &str,
    expected_kind: Option<GutterKind>,
    strip_bom: bool,
) -> Option<(usize, GutterKind, &str, &str)> {
    let line = if strip_bom {
        line.strip_prefix('\u{feff}').unwrap_or(line)
    } else {
        line
    };
    let (body, ending) = split_line_ending(line);
    let after_spaces = body.trim_start_matches(' ');
    let digit_len = after_spaces.bytes().take_while(u8::is_ascii_digit).count();
    if digit_len == 0 || digit_len > 8 {
        return None;
    }
    let num: usize = after_spaces[..digit_len].parse().ok()?;
    if num == 0 {
        return None;
    }
    let rest = &after_spaces[digit_len..];
    let (kind, content) = if let Some(after) = rest.strip_prefix('→') {
        (GutterKind::Arrow, after)
    } else if let Some(after) = rest.strip_prefix('\t') {
        (GutterKind::Tab, after)
    } else if let Some(after) = rest.strip_prefix(" | ") {
        (GutterKind::PipeSpaced, after)
    } else if rest == " |" {
        (GutterKind::PipeSpaced, "")
    } else if let Some(after) = rest.strip_prefix("| ") {
        (GutterKind::Pipe, after)
    } else if rest == "|" {
        (GutterKind::Pipe, "")
    } else if let Some(after) = rest.strip_prefix(": ") {
        (GutterKind::ColonSpace, after)
    } else if rest == ":" {
        (GutterKind::ColonSpace, "")
    } else {
        return None;
    };
    if expected_kind.is_some_and(|k| k != kind) {
        return None;
    }
    Some((num, kind, content, ending))
}

/// Detects and strips uniform sequential line-number gutters (`123→`, `123\t`,
/// `   123 | `, `123: `) across the entire text, returning `(clean_text, start_line)`
/// where `start_line` is 1-based so outline `L` ranges match the original file.
fn strip_line_number_gutter(text: &str) -> (String, usize) {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    if lines.len() < 4 {
        return (text.to_owned(), 1);
    }
    let Some((start_line, kind, first_content, first_ending)) =
        parse_gutter_line(lines[0], None, true)
    else {
        return (text.to_owned(), 1);
    };

    let mut clean = String::with_capacity(text.len());
    clean.push_str(first_content);
    clean.push_str(first_ending);

    for (idx, line) in lines.iter().enumerate().skip(1) {
        let Some((num, _, content, ending)) = parse_gutter_line(line, Some(kind), false) else {
            return (text.to_owned(), 1);
        };
        if num != start_line + idx {
            return (text.to_owned(), 1);
        }
        clean.push_str(content);
        clean.push_str(ending);
    }

    (clean, start_line)
}

/// Bounded recursive JSON walker (up to [`MAX_SECRET_JSON_DEPTH`], including
/// stringified JSON objects/arrays in string leaves) that rejects any object
/// carrying a secret path under `FILE_PATH_KEYS`, any Kubernetes Secret JSON
/// object, or any string leaf matching `contains_k8s_secret_manifest`.
fn json_value_has_secret_guard(val: &Value, outer_file_hint: Option<&str>, depth: usize) -> bool {
    if depth > MAX_SECRET_JSON_DEPTH {
        return false;
    }
    match val {
        Value::Object(map) => {
            let has_secret_kind = map.iter().any(|(k, v)| {
                k.eq_ignore_ascii_case("kind")
                    && v.as_str()
                        .is_some_and(|s| classify_k8s_kind(s) != K8sKindMatch::None)
            });
            if has_secret_kind && map.keys().any(|k| is_k8s_context_key(k)) {
                return true;
            }
            let mut manifest_hint: Option<&str> =
                outer_file_hint.filter(|p| is_explicit_manifest_path(p));
            for (k, v) in map {
                if FILE_PATH_KEYS.iter().any(|key| k.eq_ignore_ascii_case(key))
                    && let Some(path_str) = v.as_str()
                {
                    if is_secret_path(path_str) {
                        return true;
                    }
                    if manifest_hint.is_none() && is_explicit_manifest_path(path_str) {
                        manifest_hint = Some(path_str);
                    }
                }
            }
            map.values()
                .any(|v| json_value_has_secret_guard(v, manifest_hint, depth + 1))
        }
        Value::Array(items) => items
            .iter()
            .any(|v| json_value_has_secret_guard(v, outer_file_hint, depth + 1)),
        Value::String(s) => {
            if contains_k8s_secret_manifest(s, outer_file_hint) {
                return true;
            }
            let trimmed = s.trim();
            if depth < MAX_SECRET_JSON_DEPTH
                && trimmed.len() <= MAX_STRUCTURED_BYTES
                && ((trimmed.starts_with('{') && trimmed.ends_with('}'))
                    || (trimmed.starts_with('[') && trimmed.ends_with(']')))
                && let Ok(nested) = serde_json::from_str::<Value>(trimmed)
            {
                return json_value_has_secret_guard(&nested, outer_file_hint, depth + 1);
            }
            false
        }
        _ => false,
    }
}

/// Whether `raw_text` is a JSON object/array (recursively up to
/// [`MAX_SECRET_JSON_DEPTH`], including stringified JSON objects/arrays in
/// string leaves) carrying a secret path under `FILE_PATH_KEYS`, a Kubernetes
/// Secret JSON object, or a string leaf matching `contains_k8s_secret_manifest`.
fn json_str_has_secret_guard(raw_text: &str, outer_file_hint: Option<&str>) -> bool {
    let trimmed = raw_text.trim();
    let is_json_container = (trimmed.starts_with('{') && trimmed.ends_with('}'))
        || (trimmed.starts_with('[') && trimmed.ends_with(']'));
    if !is_json_container {
        return false;
    }
    let manifest_hint = outer_file_hint.filter(|p| is_explicit_manifest_path(p));
    if trimmed.len() <= MAX_STRUCTURED_BYTES {
        if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
            return json_value_has_secret_guard(&val, manifest_hint, 0);
        }
        return false;
    }
    // Fallback for oversized (> MAX_STRUCTURED_BYTES) JSON envelopes.
    if let Some(env) = find_json_envelope_raw(trimmed, 1) {
        let env_path = envelope_file_hint(&env.members);
        if env_path.as_deref().is_some_and(is_secret_path) {
            return true;
        }
        let hint = merge_envelope_file_hint(manifest_hint, env_path.as_deref());
        if contains_k8s_secret_manifest(&env.inner, hint) {
            return true;
        }
    }
    false
}

fn is_non_manifest_source_path(path: &str) -> bool {
    let p = Path::new(path);
    let lower_name = p
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if matches!(
        lower_name.as_str(),
        "makefile" | "gnumakefile" | "justfile" | ".justfile" | "dockerfile" | "containerfile"
    ) || lower_name.starts_with("makefile.")
    {
        return true;
    }
    let ext = p
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        None => false,
        Some(
            "yaml" | "yml" | "json" | "jsonc" | "json5" | "tpl" | "tmpl" | "manifest" | "k8s"
            | "txt",
        ) => false,
        Some(_) => true,
    }
}

fn is_explicit_manifest_path(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| {
            matches!(
                e.to_ascii_lowercase().as_str(),
                "yaml" | "yml" | "json" | "jsonc" | "json5" | "tpl" | "tmpl" | "k8s"
            )
        })
}

fn is_package_json_path(path: &str) -> bool {
    Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("package.json"))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum K8sKindMatch {
    None,
    Secret,
    Obfuscated,
}

fn classify_k8s_kind(value: &str) -> K8sKindMatch {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return K8sKindMatch::None;
    }
    if trimmed.starts_with(['*', '|', '>', '{', '[', '!', '&']) || trimmed.contains('\\') {
        return K8sKindMatch::Obfuscated;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.ends_with("secret") || lower.ends_with("secretlist") {
        K8sKindMatch::Secret
    } else {
        K8sKindMatch::None
    }
}

fn json_value_is_k8s_secret(val: &Value) -> bool {
    match val {
        Value::Object(map) => {
            let has_secret_kind = map.iter().any(|(k, v)| {
                k.eq_ignore_ascii_case("kind")
                    && v.as_str()
                        .is_some_and(|s| classify_k8s_kind(s) != K8sKindMatch::None)
            });
            if has_secret_kind
                && (map.contains_key("apiVersion")
                    || map.contains_key("metadata")
                    || map.contains_key("data")
                    || map.contains_key("stringData")
                    || map.contains_key("encryptedData")
                    || map.contains_key("items")
                    || map.contains_key("spec"))
            {
                return true;
            }
            map.values().any(json_value_is_k8s_secret)
        }
        Value::Array(items) => items.iter().any(json_value_is_k8s_secret),
        _ => false,
    }
}

fn raw_has_k8s_secret_object(raw: &str) -> bool {
    if !contains_ascii_ci(raw, "kind") && !raw.contains("\\u") {
        return false;
    }
    serde_json::from_str::<Value>(raw)
        .ok()
        .is_some_and(|val| json_value_is_k8s_secret(&val))
}

fn contains_ascii_ci(haystack: &str, needle: &str) -> bool {
    let n = needle.as_bytes();
    if n.is_empty() {
        return true;
    }
    haystack
        .as_bytes()
        .windows(n.len())
        .any(|w| w.eq_ignore_ascii_case(n))
}

fn strip_yaml_inline_comment(s: &str) -> &str {
    let bytes = s.as_bytes();
    let mut quote: Option<u8> = None;
    let mut escaped = false;
    for (i, &b) in bytes.iter().enumerate() {
        match quote {
            Some(b'"') => {
                if escaped {
                    escaped = false;
                } else if b == b'\\' {
                    escaped = true;
                } else if b == b'"' {
                    quote = None;
                }
            }
            Some(b'\'') => {
                if b == b'\'' {
                    quote = None;
                }
            }
            _ => match b {
                b'"' | b'\'' => quote = Some(b),
                b'#' if i == 0 || matches!(bytes[i - 1], b' ' | b'\t') => return &s[..i],
                _ => {}
            },
        }
    }
    s
}

fn strip_yaml_line_prefixes(line: &str) -> &str {
    let mut t = line.trim_start_matches('\u{feff}').trim();
    if let Some(rest) = t.strip_prefix("---")
        && (rest.is_empty() || rest.starts_with([' ', '\t']))
    {
        t = rest.trim_start();
    }
    while let Some(rest) = t.strip_prefix('-')
        && (rest.is_empty() || rest.starts_with([' ', '\t']))
    {
        t = rest.trim_start();
    }
    t
}

fn strip_yaml_node_props(raw: &str) -> &str {
    let mut rest = raw.trim_start();
    loop {
        if let Some(after) = rest.strip_prefix("!<") {
            let Some(end) = after.find('>') else {
                break;
            };
            rest = after[end + 1..].trim_start();
        } else if rest.starts_with(['&', '!']) {
            let end = rest.find([' ', '\t', ',', ']', '}']).unwrap_or(rest.len());
            if rest
                .as_bytes()
                .get(end)
                .is_some_and(|b| matches!(b, b',' | b']' | b'}'))
            {
                rest = &rest[end..];
                break;
            }
            rest = rest[end..].trim_start();
        } else {
            break;
        }
    }
    rest
}

fn unquote_yaml_scalar(s: &str) -> &str {
    let s = s.trim();
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

fn yaml_split_kv(line: &str) -> Option<(&str, &str, bool)> {
    let s = strip_yaml_node_props(line);
    if s.is_empty() || s.starts_with('#') {
        return None;
    }
    if let Some(rest) = s.strip_prefix('"') {
        let bytes = rest.as_bytes();
        let mut escaped = false;
        let mut end = None;
        for (i, &b) in bytes.iter().enumerate() {
            if escaped {
                escaped = false;
                continue;
            }
            if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                end = Some(i);
                break;
            }
        }
        let close = end?;
        let key = &rest[..close];
        let after = rest[close + 1..].trim_start();
        let val = after.strip_prefix(':')?;
        if !val.is_empty() && !val.starts_with([' ', '\t']) {
            return None;
        }
        return Some((key, val.trim_start(), key.contains('\\')));
    }
    if let Some(rest) = s.strip_prefix('\'') {
        let close = rest.find('\'')?;
        let key = &rest[..close];
        let after = rest[close + 1..].trim_start();
        let val = after.strip_prefix(':')?;
        if !val.is_empty() && !val.starts_with([' ', '\t']) {
            return None;
        }
        return Some((key, val.trim_start(), false));
    }
    let bytes = s.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b == b':' && (i + 1 == bytes.len() || matches!(bytes[i + 1], b' ' | b'\t')) {
            let key = s[..i].trim();
            if key.is_empty() {
                return None;
            }
            return Some((key, s[i + 1..].trim_start(), false));
        }
    }
    None
}

fn is_k8s_context_key(key: &str) -> bool {
    matches!(
        key,
        "apiVersion"
            | "metadata"
            | "data"
            | "stringData"
            | "encryptedData"
            | "secretStoreRef"
            | "spec"
            | "items"
    )
}

/// Whether `text` looks like a Kubernetes manifest (single-doc, multi-doc,
/// `List`, flow YAML, line-numbered read, or JSON) declaring a Secret-like
/// resource (`kind: Secret`, `kind: ExternalSecret`, `kind: SealedSecret`,
/// `kind: SecretList`, or any `*Secret` / `*SecretList` / obfuscated `kind:`).
///
/// Proxy live compaction fails open (never compacts, never archives to
/// `.justless/observations/`, never caches in `StickyCache`) when this returns
/// `true`, matching `.tfvars` / `terraform.tfstate*`.
fn contains_k8s_secret_manifest(text: &str, file_hint: Option<&str>) -> bool {
    if file_hint.is_some_and(is_non_manifest_source_path) {
        return false;
    }
    if !contains_ascii_ci(text, "kind") && !text.contains("\\u") {
        return false;
    }
    let is_explicit_manifest = file_hint.is_some_and(is_explicit_manifest_path);

    let owned_clean: Option<String> = text
        .split_inclusive('\n')
        .next()
        .is_some_and(|first| parse_gutter_line(first, None, true).is_some())
        .then(|| strip_line_number_gutter(text).0);
    let clean = owned_clean.as_deref().unwrap_or(text);

    // 1. JSON K8s Secret / SecretList / List containing a Secret item.
    if could_be_json_prefix(clean.as_bytes())
        && clean.len() <= MAX_STRUCTURED_BYTES
        && let Ok(val) = serde_json::from_str::<Value>(clean)
    {
        return json_value_is_k8s_secret(&val);
    }

    // 2. YAML / flow-YAML / multi-doc K8s Secret scan (fails closed on Secret-like
    //    kinds, multi-line `kind:\n  Secret`, flow `{kind: Secret}`, explicit
    //    `? kind`, aliases `*`, and escaped quoted kinds `"Sec\u0072et"`).
    let mut has_k8s_context = false;
    let mut pending_kind = false;
    let mut found_secret_kind = false;
    let mut found_obfuscated_kind = false;

    let inspect_kv = |key: &str,
                      raw_val: &str,
                      key_escaped: bool,
                      has_k8s: &mut bool,
                      pending: &mut bool,
                      secret: &mut bool,
                      obf: &mut bool| {
        if is_k8s_context_key(key) {
            *has_k8s = true;
        }
        if key.eq_ignore_ascii_case("kind") || key_escaped {
            let no_comment = strip_yaml_inline_comment(raw_val).trim();
            let stripped = strip_yaml_node_props(no_comment);
            let trimmed = stripped.trim_end_matches(|c: char| {
                matches!(c, ',' | '}' | ']') || c.is_ascii_whitespace()
            });
            let clean_val = unquote_yaml_scalar(trimmed).trim();
            if clean_val.is_empty() {
                if key.eq_ignore_ascii_case("kind") {
                    *pending = true;
                }
            } else {
                match classify_k8s_kind(clean_val) {
                    K8sKindMatch::Secret => *secret = true,
                    K8sKindMatch::Obfuscated => *obf = true,
                    K8sKindMatch::None => {}
                }
            }
        }
    };

    for raw_line in clean.lines() {
        let t = strip_yaml_line_prefixes(raw_line);
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        let stripped_t = strip_yaml_node_props(t);
        if stripped_t == "?" || stripped_t.starts_with("? ") || stripped_t.starts_with("?\t") {
            if contains_ascii_ci(stripped_t, "kind") || stripped_t == "?" {
                found_obfuscated_kind = true;
            }
            continue;
        }

        if std::mem::take(&mut pending_kind) {
            let no_comment = strip_yaml_inline_comment(t).trim();
            let stripped = strip_yaml_node_props(no_comment);
            let trimmed = stripped.trim_end_matches(|c: char| {
                matches!(c, ',' | '}' | ']') || c.is_ascii_whitespace()
            });
            let clean_val = unquote_yaml_scalar(trimmed).trim();
            if clean_val.is_empty() && no_comment.starts_with(['!', '&']) {
                pending_kind = true;
            } else {
                match classify_k8s_kind(clean_val) {
                    K8sKindMatch::Secret => found_secret_kind = true,
                    K8sKindMatch::Obfuscated => found_obfuscated_kind = true,
                    K8sKindMatch::None => {}
                }
            }
        }

        if let Some((key, raw_val, key_escaped)) = yaml_split_kv(t) {
            inspect_kv(
                key,
                raw_val,
                key_escaped,
                &mut has_k8s_context,
                &mut pending_kind,
                &mut found_secret_kind,
                &mut found_obfuscated_kind,
            );
        }

        if t.contains(['{', '[']) {
            let no_comment = strip_yaml_inline_comment(t);
            for part in no_comment.split(['{', '[', ',', '}', ']']) {
                let seg = part.trim();
                if let Some((key, raw_val, key_escaped)) = yaml_split_kv(seg) {
                    inspect_kv(
                        key,
                        raw_val,
                        key_escaped,
                        &mut has_k8s_context,
                        &mut pending_kind,
                        &mut found_secret_kind,
                        &mut found_obfuscated_kind,
                    );
                }
            }
            if contains_ascii_ci(no_comment, "kind")
                && (contains_ascii_ci(no_comment, "secret")
                    || no_comment.contains('*')
                    || no_comment.contains("\\u"))
            {
                found_obfuscated_kind = true;
            }
        }
    }

    (found_secret_kind && (has_k8s_context || is_explicit_manifest))
        || (found_obfuscated_kind && has_k8s_context)
}

/// Preserves any secret path hint across a tool call and its JSON envelope so a
/// non-secret outer hint can never mask a secret inner path or vice versa.
fn merge_envelope_file_hint<'a>(outer: Option<&'a str>, inner: Option<&'a str>) -> Option<&'a str> {
    if outer.is_some_and(is_secret_path) {
        outer
    } else if inner.is_some_and(is_secret_path) {
        inner
    } else {
        outer.or(inner)
    }
}

fn is_outline_supported_path(path: &str) -> bool {
    // Defense-in-depth: never structurally outline dotenv or credential paths
    // (`.env`, `.env.*`, `.env-*`, `.env_*`, `*.env`, `.ssh/`, `.aws/`, `*.pem`,
    // `*.key`, `.npmrc`, `.netrc`, etc.) in the proxy live-zone path.
    if is_secret_path(path) {
        return false;
    }
    let p = Path::new(path);
    let file_name = p.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    let lower_name = file_name.to_ascii_lowercase();
    let ext = p
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    // HTML/DOM payloads use our dedicated `html::compact_html` compactor instead
    // of raw XML tag line outlines; plain JSON tries lossless `jsonview` first
    // (OpenAPI JSON specs fall back to `compact_openapi_json_outline` when
    // lossless `jsonview` does not fit within budget or when line-numbered).
    if matches!(ext.as_deref(), Some("html" | "htm" | "json")) {
        return false;
    }
    if ext.as_deref() == Some("rs")
        || matches!(ext.as_deref(), Some("md" | "markdown" | "mdx" | "ipynb"))
        || Grammar::for_file(path).is_some()
    {
        return true;
    }
    if matches!(
        lower_name.as_str(),
        "build"
            | "build.bazel"
            | "workspace"
            | "workspace.bazel"
            | "module.bazel"
            | "buck"
            | "cmakelists.txt"
            | "makefile"
            | "gnumakefile"
            | "justfile"
            | ".justfile"
            | "dockerfile"
            | "containerfile"
            | "caddyfile"
            | "haproxy.cfg"
            | "nginx.conf"
            | ".editorconfig"
            | "jenkinsfile"
    ) || lower_name.starts_with("makefile.")
        || lower_name.starts_with("justfile.")
        || lower_name.starts_with("dockerfile.")
        || lower_name.starts_with("containerfile.")
        || lower_name.starts_with("caddyfile.")
        || (lower_name.starts_with("haproxy.") && matches!(ext.as_deref(), Some("cfg" | "conf")))
        || (lower_name.starts_with("nginx.") && ext.as_deref() == Some("conf"))
    {
        return true;
    }
    matches!(
        ext.as_deref(),
        Some(
            "bzl"
                | "cmake"
                | "mk"
                | "just"
                | "dockerfile"
                | "containerfile"
                | "caddyfile"
                | "caddy"
                | "haproxy"
                | "nginx"
                | "toml"
                | "yaml"
                | "yml"
                | "jsonc"
                | "json5"
                | "tf"
                | "tofu"
                | "hcl"
                | "nix"
                | "conf"
                | "cfg"
                | "ini"
                | "properties"
                | "css"
                | "scss"
                | "less"
                | "proto"
                | "graphql"
                | "gql"
                | "prisma"
                | "xml"
                | "csproj"
                | "fsproj"
                | "props"
                | "targets"
                | "plist"
                | "svg"
        )
    )
}

fn compact_display_path(path: &str, workspace_root: &Path) -> String {
    let shown = Path::new(path)
        .strip_prefix(workspace_root)
        .ok()
        .and_then(Path::to_str)
        .filter(|rel| !rel.is_empty())
        .unwrap_or(path);
    if shown.len() <= 120 {
        shown.to_owned()
    } else {
        let tail_start = shown.ceil_char_boundary(shown.len().saturating_sub(117));
        format!("…{}", &shown[tail_start..])
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OutlineFilter {
    Any,
    ApiSpec,
    PackageJson,
}

/// Outlines a large source/Markdown/config tool result using `justless_syntax::snapshot::Snapshot`
/// (Tree-sitter / `syn` / Markdown / config sections), shifting line ranges when a
/// uniform line-number gutter was stripped so printed `L` ranges match the original file.
fn compact_source_outline(
    path: &str,
    text: &str,
    budget: usize,
    workspace_root: &Path,
) -> Option<String> {
    if !is_outline_supported_path(path) || contains_k8s_secret_manifest(text, Some(path)) {
        return None;
    }
    outline_snapshot(path, text, budget, workspace_root, OutlineFilter::Any)
}

/// Outlines an OpenAPI 3.x / Swagger 2.0 / AsyncAPI 2.x–3.x `.json` spec when
/// lossless `jsonview` exceeds budget (or when line-number gutters prevented
/// raw JSON parsing), leaving plain `.json` payloads untouched.
fn compact_openapi_json_outline(
    path: &str,
    text: &str,
    budget: usize,
    workspace_root: &Path,
) -> Option<String> {
    if is_secret_path(path) || contains_k8s_secret_manifest(text, Some(path)) {
        return None;
    }
    let is_json = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("json"));
    if !is_json
        || (!text.contains("\"openapi\"")
            && !text.contains("\"swagger\"")
            && !text.contains("\"asyncapi\""))
    {
        return None;
    }
    outline_snapshot(path, text, budget, workspace_root, OutlineFilter::ApiSpec)
}

/// Outlines a large multi-line `package.json` manifest (metadata, scripts,
/// exports, workspaces, dependencies/devDependencies) via Wave 34's
/// `config_outline` sections, both for raw JSON and line-numbered reads.
fn compact_package_json_outline(
    path: &str,
    text: &str,
    budget: usize,
    workspace_root: &Path,
) -> Option<String> {
    if is_secret_path(path)
        || !is_package_json_path(path)
        || contains_k8s_secret_manifest(text, Some(path))
    {
        return None;
    }
    outline_snapshot(
        path,
        text,
        budget,
        workspace_root,
        OutlineFilter::PackageJson,
    )
}

fn outline_snapshot(
    path: &str,
    text: &str,
    budget: usize,
    workspace_root: &Path,
    filter: OutlineFilter,
) -> Option<String> {
    if text.is_empty() || text.len() > MAX_STRUCTURED_BYTES || budget < 160 || text.contains('\0') {
        return None;
    }

    let (clean_text, start_line) = strip_line_number_gutter(text);
    let line_offset = start_line.saturating_sub(1);

    let mut snap = Snapshot::from_text(path, clean_text);
    snap.index(path).ok()?;
    if snap.parse_error.is_some()
        || snap.entries.is_empty()
        || snap.entries.iter().any(|e| e.kind == "text")
    {
        return None;
    }
    match filter {
        OutlineFilter::Any => {}
        OutlineFilter::ApiSpec => {
            if !snap.entries.iter().any(|e| {
                matches!(
                    e.kind.as_str(),
                    "operation" | "path" | "webhook" | "channel"
                )
            }) {
                return None;
            }
        }
        OutlineFilter::PackageJson => {
            if !snap.entries.iter().any(|e| {
                matches!(e.kind.as_str(), "script" | "deps" | "export")
                    || e.name.starts_with("metadata")
                    || e.name.starts_with("scripts")
                    || e.name.starts_with("workspaces")
            }) {
                return None;
            }
        }
    }

    let display_path = compact_display_path(path, workspace_root);
    let total_lines = snap.line_count();
    let total_entries = snap.entries.len();
    let header = if line_offset == 0 {
        format!("[outline: {display_path} · {total_lines} lines · {total_entries} symbols]\n")
    } else {
        let end_line = line_offset + total_lines;
        format!(
            "[outline: {display_path} · L{start_line}-L{end_line} ({total_lines} lines) · {total_entries} symbols]\n"
        )
    };
    if header.len() + 64 >= budget {
        return None;
    }

    let page = snap.page("", None, 40, budget).ok()?;
    if page.entries.is_empty() {
        return None;
    }

    let shifted_rows: Vec<(usize, String)> = page
        .entries
        .into_iter()
        .map(|mut row| {
            row.first += line_offset;
            row.last += line_offset;
            let covered_id = row.end_id.unwrap_or(row.id);
            (covered_id, row.display())
        })
        .collect();

    let mut out = String::with_capacity(budget.min(text.len()));
    out.push_str(&header);
    let mut last_covered = 0usize;
    let mut kept = 0usize;
    for (idx, (covered_id, row_str)) in shifted_rows.iter().enumerate() {
        let is_last_total = *covered_id >= total_entries && idx + 1 == shifted_rows.len();
        let progress_reserve = if is_last_total {
            0
        } else {
            let rem = total_entries.saturating_sub(*covered_id);
            let noun = if rem == 1 { "entry" } else { "entries" };
            format!("… {rem} more {noun} ({covered_id} of {total_entries})\n").len()
        };
        if out.len() + row_str.len() + progress_reserve > budget {
            if kept == 0 {
                return None;
            }
            break;
        }
        out.push_str(row_str);
        last_covered = *covered_id;
        kept += 1;
    }
    if kept == 0 {
        return None;
    }
    let remaining = total_entries.saturating_sub(last_covered);
    if remaining > 0 {
        let noun = if remaining == 1 { "entry" } else { "entries" };
        let line = format!("… {remaining} more {noun} ({last_covered} of {total_entries})\n");
        if out.len() + line.len() <= budget {
            out.push_str(&line);
        }
    }

    (out.len() <= budget && out.len() < text.len()).then_some(out)
}

struct CompactedPayload {
    body: String,
    recall_range_hint: bool,
}

impl CompactedPayload {
    fn plain(body: String) -> Self {
        Self {
            body,
            recall_range_hint: false,
        }
    }
}

fn finalize_proxy_view(raw_view: String, raw_len: usize, budget: usize) -> Option<String> {
    let normalized = tool_views::normalize_proxy_refs(&raw_view);
    (!normalized.is_empty() && normalized.len() <= budget && normalized.len() < raw_len)
        .then_some(normalized)
}

/// Runs Justless's content-aware compaction pipeline on `text` within `budget`:
/// 0. Tree-sitter/`syn`/Markdown/config structural outline (when paired call names a supported path)
/// 1. NDJSON structured logs (Zap/Pino/Bunyan/Serilog CLEF/OTel OTLP) → `logview::format` with `[LA-LB]`
/// 2. JSON objects/arrays/JSONL → `jsonview::views` (lossless table/compact), with
///    JSON tool-output envelope unwrapping before `bound_json_view`
/// 3. Deterministic HTML / browser DOM snapshot compaction → `html::compact_html`
/// 4. Cloud/K8s/IaC display views (`cloud_views`) & security audit views (`cli_views`:
///    `pip-audit`, `bundle-audit`, `npm`/`pnpm`/`yarn`/`cargo audit`) with `[LA-LB]`
/// 5. Unified diffs (`diff --git` / `--- ` + `+++ ` + `@@ `) → per-file + hunk index with `[LA-LB]`
/// 6. BuildKit / Docker / Podman build logs → `buildkit::format` with `[LA-LB]`
/// 7. ASCII/Markdown/CLI tables → `tableview::format` with `[LA-LB]`
/// 8. RFC 4180 CSV/TSV → `csvview::format` with `[LA-LB]`
/// 9. Test-runner outputs (`cargo test`/`nextest`, `pytest`, `go test`, `jest`/`vitest`, etc.) → failure-first summary
/// 10. Compiler / linter diagnostics (`rustc`/`clippy`, `tsc`, `eslint`, `ruff`, `mypy`, etc.) → rule-grouped report
/// 11. Search / grep / ripgrep outputs → file-grouped matches with `[LA-LB]`
/// 12. Dependency trees/graphs (`cargo tree`, `npm ls`, `poetry show --tree`, `dotnet list package`, `flutter pub deps`, etc.) → `deptree` with `[LA-LB]`
/// 13. File / directory listings (`find`/`fd`/`Glob`, `ls -l`, `tree`) → directory-grouped listing
/// 14. Structured text logs (Rust `tracing`/`env_logger`, Python `uvicorn`/`gunicorn`/`structlog`, klog, syslog, logfmt, CLF) → `logview::format` with `[LA-LB]`
/// 15. Multi-runtime stack traces across 12 runtimes & 3-level chains → `stacktrace::collapse` (failure-preserving bounded if over budget)
/// 16. Compaction floor (`justless_views::floor`) + failure-preserving diagnostic head/tail preview
fn compact_payload(
    text: &str,
    budget: usize,
    workspace_root: &Path,
    file_hint: Option<&str>,
    cmd_hint: Option<&str>,
) -> Option<CompactedPayload> {
    compact_payload_depth(text, budget, workspace_root, 0, file_hint, cmd_hint)
}

fn compact_payload_depth(
    text: &str,
    budget: usize,
    workspace_root: &Path,
    depth: usize,
    file_hint: Option<&str>,
    cmd_hint: Option<&str>,
) -> Option<CompactedPayload> {
    if text.is_empty() || budget < 128 {
        return None;
    }

    // 0. Source code / Markdown / config structural outline via `justless_syntax::snapshot::Snapshot`.
    if let Some(path) = file_hint
        && let Some(outline) = compact_source_outline(path, text, budget, workspace_root)
    {
        return Some(CompactedPayload {
            body: outline,
            recall_range_hint: depth == 0,
        });
    }

    // 1. JSON (NDJSON logs, lossless jsonview, and JSON tool-output envelope
    //    unwrapping BEFORE `bound_json_view` so envelopes stay valid JSON).
    if could_be_json_prefix(text.as_bytes()) {
        if text.len() <= MAX_STRUCTURED_BYTES
            && looks_like_json_logs(text)
            && let Some(folded) = justless_views::logview::format(text, "", budget)
            && let Some(normalized) = finalize_proxy_view(folded, text.len(), budget)
        {
            return Some(CompactedPayload::plain(normalized));
        }
        if let Some(unwrapped) = try_compact_json_envelope_inner(
            text,
            budget,
            workspace_root,
            depth,
            file_hint,
            cmd_hint,
        ) {
            return Some(CompactedPayload::plain(unwrapped));
        }
        if let Some(path) = file_hint
            && let Some(outline) = compact_openapi_json_outline(path, text, budget, workspace_root)
                .or_else(|| compact_package_json_outline(path, text, budget, workspace_root))
        {
            return Some(CompactedPayload {
                body: outline,
                recall_range_hint: depth == 0,
            });
        }
        if text.len() <= justless_views::jsonview::LIMIT {
            let views = justless_views::jsonview::views(text, true);
            if let Some(best) = views.into_iter().next() {
                if best.len() <= budget {
                    return Some(CompactedPayload::plain(best));
                }
                if let Some(clipped) = bound_json_view(&best, budget) {
                    return Some(CompactedPayload::plain(clipped));
                }
            }
        }
    } else if let Some(path) = file_hint
        && let Some(outline) = compact_openapi_json_outline(path, text, budget, workspace_root)
            .or_else(|| compact_package_json_outline(path, text, budget, workspace_root))
    {
        return Some(CompactedPayload {
            body: outline,
            recall_range_hint: depth == 0,
        });
    }

    // 2. Deterministic HTML / browser DOM snapshot compactor (strictly fail-closed).
    if let Some(compacted_html) = html::compact_html(text, budget)
        && compacted_html.len() <= budget
    {
        return Some(CompactedPayload::plain(compacted_html));
    }

    let allow_tool_views = !file_hint
        .is_some_and(|p| is_outline_supported_path(p) || is_secret_path(p))
        && text.len() <= MAX_STRUCTURED_BYTES;

    // 3. Cloud/K8s/IaC views (`cloud_views`), `kubectl events` / `oc events`
    //    (`cli_views::KubeEvents`), compose ps (`cli_views::ComposePs`),
    //    security audits (`cli_views::SecurityAudit`), and `gh pr|issue|run list`
    //    (`cli_views::ForgeList`) run before generic diff/table/CSV/lint
    //    compactors so domain-specific failure/warning/severity pinning and
    //    `[LA-LB]` / `[LN]` pointers are preserved.
    if allow_tool_views {
        if let Some(cloud) = tool_views::compact_cloud_view(text, budget, cmd_hint)
            && cloud.len() <= budget
        {
            return Some(CompactedPayload::plain(cloud));
        }
        if let Some(events) = tool_views::compact_kube_events(text, budget, cmd_hint)
            && events.len() <= budget
        {
            return Some(CompactedPayload::plain(events));
        }
        if let Some(compose) = tool_views::compact_compose_ps(text, budget, cmd_hint)
            && compose.len() <= budget
        {
            return Some(CompactedPayload::plain(compose));
        }
        if let Some(audit) = tool_views::compact_security_audit(text, budget, cmd_hint)
            && audit.len() <= budget
        {
            return Some(CompactedPayload::plain(audit));
        }
        if let Some(gh_list) = tool_views::compact_gh_list(text, budget, cmd_hint)
            && gh_list.len() <= budget
        {
            return Some(CompactedPayload::plain(gh_list));
        }
    }

    // 4. Unified diffs (`diff --git` or `--- ` + `+++ ` + `@@ `).
    if text.len() <= MAX_STRUCTURED_BYTES
        && let Some(summary) = diff::compact_unified_diff(text, budget, depth == 0)
        && summary.len() <= budget
    {
        return Some(CompactedPayload::plain(summary));
    }

    // 5. BuildKit / classic Docker / Podman image build logs.
    if text.len() <= MAX_STRUCTURED_BYTES
        && let Some(build) = justless_views::buildkit::format(text, "", None, budget)
        && let Some(normalized) = finalize_proxy_view(build, text.len(), budget)
    {
        return Some(CompactedPayload::plain(normalized));
    }

    // 6. CLI / ASCII / Markdown tables (`psql`, `mysql`, `aws --output table`, etc.).
    if text.len() <= justless_views::tableview::LIMIT {
        if let Some(table) = justless_views::tableview::format(text, budget)
            && let Some(normalized) = finalize_proxy_view(table, text.len(), budget)
        {
            return Some(CompactedPayload::plain(normalized));
        }
        if text.contains('\x1b') {
            let stripped = justless_core::text::ANSI.replace_all(text, "");
            if let Some(table) = justless_views::tableview::format(&stripped, budget)
                && let Some(normalized) = finalize_proxy_view(table, text.len(), budget)
            {
                return Some(CompactedPayload::plain(normalized));
            }
        }
    }

    // 7. RFC 4180 CSV / TSV tables (run before structured logs so timestamped CSV
    //    keeps its column schema and sample rows).
    if text.len() <= justless_views::csvview::LIMIT
        && let Some(csv) = justless_views::csvview::format(text, budget)
        && let Some(normalized) = finalize_proxy_view(csv, text.len(), budget)
    {
        return Some(CompactedPayload::plain(normalized));
    }

    // 8–12. Structured test-runner, compiler/linter, search/grep, dependency
    //       tree/graph (`deptree`), and directory listing compactors (strictly
    //       fail-closed; skipped for known source/config file reads whose
    //       outline did not apply, and placed before `logview` / `stacktrace`
    //       so embedded failure tracebacks stay grouped in test/lint reports).
    //       `compact_deptree` runs before `compact_listing` so dependency trees
    //       are deduplicated by package/version rather than treated as `tree`.
    if allow_tool_views {
        if let Some(tests) = tool_views::compact_tests(text, budget)
            && tests.len() <= budget
        {
            return Some(CompactedPayload::plain(tests));
        }
        if let Some(lint) =
            tool_views::compact_lint_with_hint(text, budget, workspace_root, cmd_hint)
            && lint.len() <= budget
        {
            return Some(CompactedPayload::plain(lint));
        }
        if let Some(search) = tool_views::compact_search(text, budget, workspace_root)
            && search.len() <= budget
        {
            return Some(CompactedPayload::plain(search));
        }
        if let Some(deptree) = tool_views::compact_deptree(text, budget, cmd_hint)
            && deptree.len() <= budget
        {
            return Some(CompactedPayload::plain(deptree));
        }
        if let Some(listing) = tool_views::compact_listing(text, budget)
            && listing.len() <= budget
        {
            return Some(CompactedPayload::plain(listing));
        }
    }

    // 13. Structured container / timestamped / level-prefixed logs.
    if text.len() <= MAX_STRUCTURED_BYTES
        && looks_like_structured_logs(text)
        && let Some(folded) = justless_views::logview::format(text, "", budget)
        && let Some(normalized) = finalize_proxy_view(folded, text.len(), budget)
    {
        return Some(CompactedPayload::plain(normalized));
    }

    // 14. Multi-runtime stack traces / tracebacks (12 runtimes + 3-level chains).
    if text.len() <= MAX_STRUCTURED_BYTES
        && let Some(collapsed) =
            justless_views::stacktrace::collapse(text, Some(workspace_root), None)
    {
        if collapsed.len() <= budget {
            return Some(CompactedPayload::plain(collapsed));
        }
        if let Some(bounded) = bounded_diagnostic_head_tail(&collapsed, budget) {
            return Some(CompactedPayload::plain(bounded));
        }
    }

    // 9. Generic compaction floor (progress frames, hex/base64 runs, repeat folding
    //    while keeping failure blocks untouched) + failure-preserving bounded preview.
    let floored = (text.len() <= MAX_STRUCTURED_BYTES)
        .then(|| {
            justless_views::floor::compact_with(
                text,
                Some(workspace_root),
                None,
                justless_state::capture::failure_lines,
            )
        })
        .flatten();
    let source = floored.as_deref().unwrap_or(text);
    if source.len() <= budget {
        return Some(CompactedPayload::plain(source.to_owned()));
    }
    bounded_diagnostic_head_tail(source, budget).map(CompactedPayload::plain)
}

/// Bounds a `jsonview` table/compact view to `budget`, preserving the schema/header
/// lines and leading rows along with trailing rows when multiline.
fn bound_json_view(view: &str, budget: usize) -> Option<String> {
    if view.len() <= budget {
        return Some(view.to_owned());
    }
    bounded_head_tail(view, budget)
}

/// Marks lines carrying failure/diagnostic signals (combining `capture::failure_lines`
/// with test-runner and compiler assertion continuations).
fn diagnostic_line_marks(text: &str, lines: &[&str]) -> Vec<bool> {
    let mut marks = justless_state::capture::failure_lines(text);
    marks.resize(lines.len(), false);
    for (idx, raw) in lines.iter().enumerate() {
        if marks[idx] {
            continue;
        }
        let plain: Cow<'_, str> = if raw.contains('\x1b') {
            justless_core::text::ANSI.replace_all(raw, "")
        } else {
            Cow::Borrowed(*raw)
        };
        let stripped = plain.trim_end_matches(['\r', '\n']);
        let trimmed = stripped.trim_start();
        let is_extra_diag = stripped == "E"
            || stripped.starts_with("E ")
            || trimmed.starts_with("× ")
            || trimmed.starts_with("✗ ")
            || trimmed.starts_with("❯ ")
            || trimmed.starts_with("not ok ")
            || trimmed.starts_with("FAIL ")
            || trimmed.starts_with("FAIL:")
            || trimmed.starts_with("AssertionError")
            || trimmed.contains("AssertionError:")
            || trimmed.starts_with("Expected:")
            || trimmed.starts_with("Received:")
            || trimmed.starts_with("Actual:")
            || trimmed.starts_with("Caused by:")
            || trimmed.starts_with("---> ")
            || trimmed.starts_with("The above exception was the direct cause")
            || trimmed.starts_with("During handling of the above exception")
            || trimmed.starts_with("Fatal error:")
            || (trimmed.starts_with("Thread ") && trimmed.contains("Crashed"))
            || trimmed.contains("==ERROR: ")
            || ((trimmed.starts_with("= note:") || trimmed.starts_with("= help:"))
                && idx > 0
                && marks[idx - 1]);
        if is_extra_diag {
            marks[idx] = true;
        }
    }
    marks
}

fn gap_separator(omitted_lines: usize, omitted_bytes: usize, prev_ends_nl: bool) -> String {
    let prefix = if prev_ends_nl { "" } else { "\n" };
    format!(
        "{prefix}[… omitted {omitted_lines} lines ({}) …]\n",
        human_bytes(omitted_bytes as u64)
    )
}

fn merge_line_ranges(mut ranges: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    ranges.retain(|(s, e)| s < e);
    ranges.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (s, e) in ranges {
        if let Some(last) = merged.last_mut()
            && s <= last.1
        {
            last.1 = last.1.max(e);
            continue;
        }
        merged.push((s, e));
    }
    merged
}

fn ranges_rendered_len(lines: &[&str], prefix: &[usize], ranges: &[(usize, usize)]) -> usize {
    let mut total = 0usize;
    let mut prev_end: Option<usize> = None;
    for &(s, e) in ranges {
        if let Some(pe) = prev_end
            && s > pe
        {
            let prev_ends_nl = pe > 0 && lines[pe - 1].ends_with('\n');
            total += gap_separator(s - pe, prefix[s] - prefix[pe], prev_ends_nl).len();
        }
        total += prefix[e] - prefix[s];
        prev_end = Some(e);
    }
    total
}

fn render_line_ranges(lines: &[&str], prefix: &[usize], ranges: &[(usize, usize)]) -> String {
    let cap = ranges_rendered_len(lines, prefix, ranges);
    let mut out = String::with_capacity(cap);
    let mut prev_end: Option<usize> = None;
    for &(s, e) in ranges {
        if let Some(pe) = prev_end
            && s > pe
        {
            let prev_ends_nl = pe > 0 && lines[pe - 1].ends_with('\n');
            out.push_str(&gap_separator(s - pe, prefix[s] - prefix[pe], prev_ends_nl));
        }
        for line in &lines[s..e] {
            out.push_str(line);
        }
        prev_end = Some(e);
    }
    out
}

/// Failure-preserving bounded preview: when diagnostic / error / FAIL lines
/// occur inside the omitted middle of a large compiler or test output, keeps
/// a compact head, the middle failure clusters with surrounding context, and
/// a compact tail strictly within `budget`. Falls back to `bounded_head_tail`
/// when no middle diagnostic lines exist.
fn bounded_diagnostic_head_tail(text: &str, budget: usize) -> Option<String> {
    if text.len() <= budget {
        return Some(text.to_owned());
    }
    const SEP_RESERVE: usize = 80;
    if budget <= SEP_RESERVE + 32 {
        return None;
    }
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    if lines.len() < 6 {
        return bounded_head_tail(text, budget);
    }

    let usable_std = budget - SEP_RESERVE;
    let std_head_budget = usable_std * 3 / 5;
    let std_tail_budget = usable_std - std_head_budget;
    let mut std_head_end = 0usize;
    let mut acc = 0usize;
    for line in &lines {
        if acc + line.len() > std_head_budget {
            break;
        }
        acc += line.len();
        std_head_end += 1;
    }
    let mut std_tail_start = lines.len();
    acc = 0;
    for idx in (std_head_end..lines.len()).rev() {
        if acc + lines[idx].len() > std_tail_budget {
            break;
        }
        acc += lines[idx].len();
        std_tail_start = idx;
    }
    if std_tail_start <= std_head_end {
        return bounded_head_tail(text, budget);
    }

    let marks = diagnostic_line_marks(text, &lines);
    let has_middle_diag = (std_head_end..std_tail_start).any(|i| marks[i]);
    if !has_middle_diag {
        return bounded_head_tail(text, budget);
    }

    // Precompute byte prefix sums for O(1) gap/range sizing.
    let mut prefix = Vec::with_capacity(lines.len() + 1);
    prefix.push(0usize);
    for line in &lines {
        prefix.push(prefix.last().copied().unwrap_or(0) + line.len());
    }

    // Build failure clusters expanded with 1 line before and up to 2 lines after,
    // merging clusters separated by <= 2 lines.
    let mut raw_clusters: Vec<(usize, usize)> = Vec::new();
    for (idx, &marked) in marks.iter().enumerate() {
        if !marked {
            continue;
        }
        let s = idx.saturating_sub(1);
        let e = (idx + 3).min(lines.len());
        if let Some(last) = raw_clusters.last_mut()
            && s <= last.1 + 2
        {
            last.1 = last.1.max(e);
        } else {
            raw_clusters.push((s, e));
        }
    }

    // Compact head (~18% of budget) + compact tail (~22% of budget), leaving
    // ~60% for middle diagnostic clusters.
    let head_cap = budget * 18 / 100;
    let tail_cap = budget * 22 / 100;

    let mut head_end = 0usize;
    let mut head_bytes = 0usize;
    for line in &lines {
        if head_bytes + line.len() > head_cap {
            break;
        }
        head_bytes += line.len();
        head_end += 1;
    }
    if head_end == 0 && lines[0].len() + SEP_RESERVE * 2 < budget / 3 {
        head_end = 1;
    }

    let mut tail_start = lines.len();
    let mut tail_bytes = 0usize;
    for idx in (head_end..lines.len()).rev() {
        if tail_bytes + lines[idx].len() > tail_cap {
            break;
        }
        tail_bytes += lines[idx].len();
        tail_start = idx;
    }
    if tail_start == lines.len()
        && lines.len() > head_end
        && lines[lines.len() - 1].len() + SEP_RESERVE * 2 < budget / 3
    {
        tail_start = lines.len() - 1;
    }

    let mut selected: Vec<(usize, usize)> = Vec::new();
    if head_end > 0 {
        selected.push((0, head_end));
    }
    if tail_start < lines.len() {
        selected.push((tail_start, lines.len()));
    }
    selected = merge_line_ranges(selected);

    let mut added_middle = false;
    for (c_start, c_end) in raw_clusters {
        let s = c_start.max(head_end);
        let e = c_end.min(tail_start);
        if s >= e {
            continue;
        }
        let mut candidate = selected.clone();
        candidate.push((s, e));
        let merged = merge_line_ranges(candidate);
        if ranges_rendered_len(&lines, &prefix, &merged) <= budget {
            selected = merged;
            added_middle = true;
            continue;
        }
        // Cluster doesn't fit whole: start from the first marked line inside it
        // and keep as many leading lines of the cluster as fit within `budget`.
        let diag_start = (s..e).find(|&i| marks[i]).unwrap_or(s);
        let mut best_end = diag_start;
        for try_end in (diag_start + 1)..=e {
            let mut try_cand = selected.clone();
            try_cand.push((diag_start, try_end));
            let try_merged = merge_line_ranges(try_cand);
            if ranges_rendered_len(&lines, &prefix, &try_merged) <= budget {
                best_end = try_end;
            } else {
                break;
            }
        }
        if best_end > diag_start {
            selected.push((diag_start, best_end));
            selected = merge_line_ranges(selected);
            added_middle = true;
        }
        if budget.saturating_sub(ranges_rendered_len(&lines, &prefix, &selected)) < SEP_RESERVE {
            break;
        }
    }

    if !added_middle {
        return bounded_head_tail(text, budget);
    }

    let rendered = render_line_ranges(&lines, &prefix, &selected);
    if rendered.len() <= budget && rendered.len() < text.len() {
        Some(rendered)
    } else {
        bounded_head_tail(text, budget)
    }
}

/// UTF-8-safe, redaction-marker-safe, line-aware bounded head+tail preview fitting
/// strictly within `budget` bytes.
fn bounded_head_tail(text: &str, budget: usize) -> Option<String> {
    if text.len() <= budget {
        return Some(text.to_owned());
    }
    // Worst-case separator size: ~72 bytes.
    const SEP_RESERVE: usize = 80;
    if budget <= SEP_RESERVE + 32 {
        return None;
    }
    let usable = budget - SEP_RESERVE;
    let head_budget = usable * 3 / 5;
    let tail_budget = usable - head_budget;

    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    if lines.len() >= 4
        && lines[0].len() <= head_budget
        && lines[lines.len() - 1].len() <= tail_budget
    {
        let mut head_end_idx = 0usize;
        let mut head_bytes = 0usize;
        for line in &lines {
            if head_bytes + line.len() > head_budget {
                break;
            }
            head_bytes += line.len();
            head_end_idx += 1;
        }

        let mut tail_start_idx = lines.len();
        let mut tail_bytes = 0usize;
        for idx in (head_end_idx..lines.len()).rev() {
            let line = lines[idx];
            if tail_bytes + line.len() > tail_budget {
                break;
            }
            tail_bytes += line.len();
            tail_start_idx = idx;
        }

        if head_end_idx > 0 && tail_start_idx > head_end_idx && tail_start_idx < lines.len() {
            let omitted_lines = tail_start_idx - head_end_idx;
            let omitted_bytes = text.len().saturating_sub(head_bytes + tail_bytes);
            let head: String = lines[..head_end_idx].concat();
            let tail: String = lines[tail_start_idx..].concat();
            let prefix = if head.ends_with('\n') { "" } else { "\n" };
            let sep = format!(
                "{prefix}[… omitted {omitted_lines} lines ({}) …]\n",
                human_bytes(omitted_bytes as u64)
            );
            let combined = format!("{head}{sep}{tail}");
            if combined.len() <= budget {
                return Some(combined);
            }
        }
    }

    // Character-boundary fallback for single very long lines (e.g. minified JSON/JS).
    let mut head_end = text.floor_char_boundary(head_budget);
    // Avoid splitting inside a `[redacted:...]` marker.
    if let Some(open) = text[..head_end].rfind("[redacted:")
        && !text[open..head_end].contains(']')
    {
        head_end = open;
    }

    let mut tail_start = text.ceil_char_boundary(text.len().saturating_sub(tail_budget));
    if tail_start > 0
        && let Some(open) = text[..tail_start].rfind("[redacted:")
        && !text[open..tail_start].contains(']')
        && let Some(close) = text[tail_start..].find(']')
    {
        tail_start = (tail_start + close + 1).min(text.len());
    }

    if head_end >= tail_start {
        return None;
    }

    let omitted = tail_start - head_end;
    let sep = format!("\n[… omitted {} …]\n", human_bytes(omitted as u64));
    let combined = format!("{}{}{}", &text[..head_end], sep, &text[tail_start..]);
    (combined.len() <= budget).then_some(combined)
}

// ---------------------------------------------------------------------------
// Fast content-type classifiers (aligned with src/exec.rs)

fn could_be_json_prefix(bytes: &[u8]) -> bool {
    let trimmed = bytes.trim_ascii_start();
    let Some((&first, rest)) = trimmed.split_first() else {
        return false;
    };
    let next = rest.trim_ascii_start();
    match first {
        b'{' => matches!(next.first(), Some(b'"' | b'}') | None),
        b'[' => match next.first() {
            Some(b'{' | b'[' | b'"' | b't' | b'f' | b'n' | b']') | None => true,
            Some(b'-' | b'0'..=b'9') => {
                let after_digits = next
                    .iter()
                    .skip(usize::from(next[0] == b'-'))
                    .skip_while(|b| b.is_ascii_digit())
                    .copied()
                    .next();
                !matches!(after_digits, Some(b'-' | b':'))
            }
            Some(_) => false,
        },
        _ => false,
    }
}

fn strip_leading_timestamp(line: &str) -> &str {
    if let Some(m) = LOG_ISO_TS.find(line) {
        &line[m.end()..]
    } else if let Some(m) = LOG_SYSLOG_TS.find(line) {
        &line[m.end()..]
    } else if let Some(m) = LOG_CLOCK_TS.find(line) {
        &line[m.end()..]
    } else {
        line
    }
}

fn has_json_key(line: &str, key: &str) -> bool {
    let pattern = format!("\"{key}\"");
    let mut offset = 0;
    while let Some(pos) = line[offset..].find(&pattern) {
        let after = &line[offset + pos + pattern.len()..];
        if after.trim_start().starts_with(':') {
            return true;
        }
        offset += pos + pattern.len();
    }
    false
}

fn is_json_log_line(line: &str) -> bool {
    let trimmed = line.trim();
    let candidate = if trimmed.starts_with('{') && trimmed.ends_with('}') {
        trimmed
    } else {
        let rest = strip_leading_timestamp(trimmed).trim();
        if rest.starts_with('{') && rest.ends_with('}') {
            rest
        } else {
            return false;
        }
    };
    let has_level = [
        "level",
        "@l",
        "Level",
        "lvl",
        "severity",
        "SeverityText",
        "severityText",
        "severity_text",
        "SeverityNumber",
        "severityNumber",
        "severity_number",
        "levelname",
        "log.level",
    ]
    .iter()
    .any(|k| has_json_key(candidate, k));
    if has_level {
        return true;
    }
    let has_ts = [
        "ts",
        "timestamp",
        "time",
        "@timestamp",
        "@t",
        "Timestamp",
        "ObservedTimestamp",
        "timeUnixNano",
        "observedTimeUnixNano",
        "datetime",
    ]
    .iter()
    .any(|k| has_json_key(candidate, k));
    let has_msg = [
        "msg",
        "message",
        "@m",
        "@mt",
        "RenderedMessage",
        "MessageTemplate",
        "event",
        "error",
        "err",
    ]
    .iter()
    .any(|k| has_json_key(candidate, k));
    if has_ts && has_msg {
        return true;
    }
    let has_otel_ts = ["timeUnixNano", "observedTimeUnixNano", "ObservedTimestamp"]
        .iter()
        .any(|k| has_json_key(candidate, k));
    let has_body = ["body", "Body"].iter().any(|k| has_json_key(candidate, k));
    has_otel_ts && has_body
}

fn looks_like_json_logs(text: &str) -> bool {
    let mut sampled = 0usize;
    let mut json_objects = 0usize;
    let mut json_logs = 0usize;
    for raw in text.lines() {
        let clean = justless_core::text::ANSI.replace_all(raw, "");
        let line = clean.trim();
        if line.is_empty() {
            continue;
        }
        sampled += 1;
        let body = strip_leading_timestamp(line).trim();
        if body.starts_with('{') && body.ends_with('}') {
            json_objects += 1;
            if is_json_log_line(line) {
                json_logs += 1;
            }
        }
        if sampled >= 64 {
            break;
        }
    }
    sampled >= 8 && json_objects * 4 >= sampled * 3 && json_logs * 2 >= json_objects
}

fn is_level_word_upper(word: &str) -> bool {
    matches!(
        word.to_ascii_uppercase().as_str(),
        "TRACE"
            | "TRC"
            | "DEBUG"
            | "DBG"
            | "INFO"
            | "INF"
            | "LOG"
            | "NOTICE"
            | "WARN"
            | "WARNING"
            | "WRN"
            | "ERROR"
            | "ERR"
            | "ERRO"
            | "FATAL"
            | "FATA"
            | "CRIT"
            | "CRITICAL"
            | "PANIC"
            | "SEVERE"
    )
}

fn looks_like_structured_logs(text: &str) -> bool {
    let mut non_empty = 0usize;
    let mut sampled = 0usize;
    let mut structured = 0usize;
    for raw in text.lines() {
        let clean = justless_core::text::ANSI.replace_all(raw, "");
        let line = clean.trim();
        if line.is_empty() {
            continue;
        }
        non_empty += 1;
        if sampled < 64 {
            sampled += 1;
            let body = if let Some(caps) = LOG_K8S_PREFIX.captures(line) {
                caps.get(2).map_or(line, |m| m.as_str()).trim_start()
            } else if let Some(caps) = LOG_COMPOSE_PREFIX.captures(line) {
                let svc = caps.get(1).map_or("", |m| m.as_str());
                if svc.bytes().any(|b| b.is_ascii_alphabetic()) && !is_level_word_upper(svc) {
                    caps.get(2).map_or(line, |m| m.as_str()).trim_start()
                } else {
                    line
                }
            } else {
                line
            };
            let is_structured = is_json_log_line(body)
                || LOG_KLOG.is_match(body)
                || LOG_ISO_TS.is_match(body)
                || LOG_SYSLOG_TS.is_match(body)
                || LOG_CLOCK_TS.is_match(body)
                || LOG_LEVEL_PREFIX.is_match(body)
                || LOG_LOGFMT_LEVEL.is_match(body)
                || ((body.contains("msg=") || body.contains("message="))
                    && LOG_LOGFMT_TS_MSG.is_match(body))
                || (body.contains(" [") && body.contains("] \"") && LOG_CLF_ACCESS.is_match(body));
            if is_structured {
                structured += 1;
            }
        }
        if non_empty >= 8 && sampled >= 64 {
            break;
        }
    }
    non_empty >= 8 && structured >= 4 && structured * 5 >= sampled * 2
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::TempDir;

    fn workspace() -> (TempDir, Workspace) {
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

    fn live_options() -> Options {
        Options {
            compact_live: true,
            ..Options::default()
        }
    }

    fn large_json_array() -> String {
        let items: Vec<Value> = (0..180)
            .map(|i| {
                json!({
                    "id": i,
                    "service": "billing-api",
                    "region": "us-east-1",
                    "environment": "production",
                    "status": if i == 90 { "degraded" } else { "healthy" },
                    "latency_ms": 12 + (i % 50),
                    "version": "2.14.0"
                })
            })
            .collect();
        serde_json::to_string_pretty(&items).unwrap()
    }

    fn large_structured_log() -> String {
        let mut out = String::new();
        for i in 0..220 {
            if i == 110 {
                out.push_str(
                    "api-1 | 2026-11-25T10:01:50Z ERROR database connection refused host=pg-primary:5432 err=ECONNREFUSED\n",
                );
            } else {
                out.push_str(&format!(
                    "api-1 | 2026-11-25T10:{:02}:{:02}Z INFO GET /v1/healthz status=200 request_id=req-{i:05} latency={}ms\n",
                    (i / 60) % 60,
                    i % 60,
                    3 + (i % 7)
                ));
            }
        }
        out
    }

    fn large_ascii_table() -> String {
        let mut out = String::from(
            "+----+----------------+-------------+-----------+----------+----------+\n\
             | id | service        | region      | env       | status   | replicas |\n\
             +----+----------------+-------------+-----------+----------+----------+\n",
        );
        for i in 0..160 {
            out.push_str(&format!(
                "| {:<2} | worker-{:<7} | us-east-1   | prod      | running  | 3        |\n",
                i, i
            ));
        }
        out.push_str("+----+----------------+-------------+-----------+----------+----------+\n");
        out
    }

    fn large_python_traceback(root: &Path) -> String {
        let mut out = String::from("Traceback (most recent call last):\n");
        out.push_str(&format!(
            "  File \"{}/src/app.py\", line 42, in handle_request\n    return dispatch(payload)\n",
            root.display()
        ));
        for i in 0..95 {
            out.push_str(&format!(
                "  File \"/usr/lib/python3.12/site-packages/starlette/middleware/layer_{i:02}.py\", line {}, in __call__\n    await self.app(scope, receive, send)\n",
                100 + i
            ));
        }
        out.push_str(&format!(
            "  File \"{}/src/billing.py\", line 118, in charge_invoice\n    raise ValueError('negative invoice total')\n",
            root.display()
        ));
        out.push_str("ValueError: negative invoice total\n");
        out
    }

    #[test]
    fn preserves_prefix_and_thinking_blocks_byte_for_byte() {
        let (_dir, ws) = workspace();
        let payload = large_json_array();
        assert!(payload.len() > 20_000);
        let request = json!({
            "model": "claude-opus-5-5",
            "max_tokens": 4096,
            "system": [{"type": "text", "text": "You are a coding agent.", "cache_control": {"type": "ephemeral"}}],
            "tools": [{"name": "Bash", "input_schema": {"type": "object"}}],
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": "Inspect the cluster.", "cache_control": {"type": "ephemeral"}}]},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "Checking service health first.", "signature": "sig_exact_001"},
                    {"type": "tool_use", "id": "toolu_01", "name": "Bash", "input": {"command": "curl /health"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_01", "content": large_structured_log(), "cache_control": {"type": "ephemeral"}}
                ]},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "Now listing instances.", "signature": "sig_exact_002"},
                    {"type": "tool_use", "id": "toolu_02", "name": "Bash", "input": {"command": "curl /instances"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_02", "content": payload}
                ]}
            ]
        });
        let raw_bytes = serde_json::to_string_pretty(&request)
            .unwrap()
            .replace("\"role\": ", "\"role\" :   ");
        let parsed = Body::parse(raw_bytes.as_bytes()).unwrap();
        let result =
            compact_live_zone(&ws, &parsed, &live_options(), None).expect("should compact");

        // Locate the exact start of the final user message in the original bytes.
        let orig_msgs: Vec<&RawValue> =
            serde_json::from_str(parsed.raw("messages").unwrap().get()).unwrap();
        let last_start =
            orig_msgs.last().unwrap().get().as_ptr() as usize - raw_bytes.as_ptr() as usize;

        // Every byte before the final user message — system, tools, cache_control
        // breakpoints, thinking blocks + signatures, older large tool_result — is
        // 100% byte-for-byte identical.
        assert_eq!(
            &result.body[..last_start],
            &raw_bytes.as_bytes()[..last_start]
        );

        let out_json: Value = serde_json::from_slice(&result.body).unwrap();
        assert_eq!(out_json["messages"][0], request["messages"][0]);
        assert_eq!(out_json["messages"][1], request["messages"][1]);
        assert_eq!(out_json["messages"][2], request["messages"][2]);
        assert_eq!(out_json["messages"][3], request["messages"][3]);
        assert_eq!(result.stats.results, 1);
        assert!(result.stats.bytes_after <= 4096);
        assert!(result.stats.saved_bytes * 100 / result.stats.bytes_before >= 70);
    }

    #[test]
    fn compacts_json_logs_tables_and_tracebacks_over_70_percent() {
        let (_dir, ws) = workspace();
        let cases = [
            ("json", large_json_array()),
            ("log", large_structured_log()),
            ("table", large_ascii_table()),
            ("traceback", large_python_traceback(&ws.root)),
        ];
        for (kind, payload) in cases {
            assert!(
                payload.len() >= 8192,
                "{kind} fixture too small: {}",
                payload.len()
            );
            let req = json!({
                "model": "claude-opus-5-5",
                "messages": [
                    {"role": "assistant", "content": [{"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {}}]},
                    {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_1", "content": payload}]}
                ]
            });
            let bytes = serde_json::to_vec(&req).unwrap();
            let parsed = Body::parse(&bytes).unwrap();
            let result = compact_live_zone(&ws, &parsed, &live_options(), None)
                .unwrap_or_else(|| panic!("{kind} should compact"));
            let pct = result.stats.saved_bytes * 100 / result.stats.bytes_before;
            assert!(
                pct >= 70,
                "{kind} saved only {pct}% ({} -> {})",
                result.stats.bytes_before,
                result.stats.bytes_after
            );
            assert!(result.stats.bytes_after <= 4096, "{kind} exceeded 4096 B");
            let out: Value = serde_json::from_slice(&result.body).unwrap();
            let compacted = out["messages"][1]["content"][0]["content"]
                .as_str()
                .unwrap();
            assert!(
                compacted.contains("[justless recall ")
                    && compacted.ends_with(&format!(" of {} bytes]", payload.len())),
                "{kind}: {compacted}"
            );
            if kind == "log" {
                assert!(
                    compacted.contains("ECONNREFUSED"),
                    "log must keep error: {compacted}"
                );
            }
            if kind == "traceback" {
                assert!(
                    compacted.contains("charge_invoice")
                        && compacted.contains("ValueError: negative invoice total"),
                    "traceback must keep workspace frame & exception: {compacted}"
                );
            }
        }
    }

    #[test]
    fn skips_small_already_compacted_cache_controlled_and_non_text_blocks() {
        let (_dir, ws) = workspace();
        let big = large_json_array();
        let already = format!("[justless recall {} · cached]\n{}", "a".repeat(64), big);

        // 1. Small payload (< 8192 B)
        let small_req = json!({
            "model": "claude-opus-5-5",
            "messages": [
                {"role": "assistant", "content": [{"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_1", "content": "x".repeat(4000)}]}
            ]
        });
        assert!(
            compact_live_zone(
                &ws,
                &Body::parse(&serde_json::to_vec(&small_req).unwrap()).unwrap(),
                &live_options(),
                None
            )
            .is_none()
        );

        // 2. Already starting with `[justless `
        let already_req = json!({
            "model": "claude-opus-5-5",
            "messages": [
                {"role": "assistant", "content": [{"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_1", "content": already}]}
            ]
        });
        assert!(
            compact_live_zone(
                &ws,
                &Body::parse(&serde_json::to_vec(&already_req).unwrap()).unwrap(),
                &live_options(),
                None
            )
            .is_none()
        );

        // 3. `cache_control` directly on `tool_result`
        let cc_req = json!({
            "model": "claude-opus-5-5",
            "messages": [
                {"role": "assistant", "content": [{"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {}}]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_1", "content": big, "cache_control": {"type": "ephemeral"}}
                ]}
            ]
        });
        assert!(
            compact_live_zone(
                &ws,
                &Body::parse(&serde_json::to_vec(&cc_req).unwrap()).unwrap(),
                &live_options(),
                None
            )
            .is_none()
        );

        // 4. `cache_control` on a LATER block in the same final user message protects earlier blocks too!
        let trailing_cc_req = json!({
            "model": "claude-opus-5-5",
            "messages": [
                {"role": "assistant", "content": [{"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {}}]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_1", "content": big},
                    {"type": "text", "text": "checkpoint", "cache_control": {"type": "ephemeral"}}
                ]}
            ]
        });
        assert!(
            compact_live_zone(
                &ws,
                &Body::parse(&serde_json::to_vec(&trailing_cc_req).unwrap()).unwrap(),
                &live_options(),
                None
            )
            .is_none()
        );

        // 5. Image / document blocks stay untouched even inside an array tool_result,
        //    while an oversized text sibling in the same array IS compacted.
        let image_data = "iVBORw0KGgo".repeat(1200);
        let mixed_req = json!({
            "model": "claude-opus-5-5",
            "messages": [
                {"role": "assistant", "content": [{"type": "tool_use", "id": "toolu_1", "name": "Screenshot", "input": {}}]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_1", "content": [
                        {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": image_data}},
                        {"type": "text", "text": large_structured_log()}
                    ]}
                ]}
            ]
        });
        let mixed_bytes = serde_json::to_vec(&mixed_req).unwrap();
        let res = compact_live_zone(
            &ws,
            &Body::parse(&mixed_bytes).unwrap(),
            &live_options(),
            None,
        )
        .expect("text sibling should compact");
        let out: Value = serde_json::from_slice(&res.body).unwrap();
        assert_eq!(
            out["messages"][1]["content"][0]["content"][0],
            mixed_req["messages"][1]["content"][0]["content"][0]
        );
        assert!(
            out["messages"][1]["content"][0]["content"][1]["text"]
                .as_str()
                .unwrap()
                .contains("[justless recall ")
        );
    }

    #[test]
    fn compacts_only_blocks_strictly_after_last_cache_control_in_final_turn() {
        let (_dir, ws) = workspace();
        let first_big = large_json_array();
        let second_big = large_structured_log();
        let req = json!({
            "model": "claude-opus-5-5",
            "messages": [
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {}},
                    {"type": "tool_use", "id": "toolu_2", "name": "Bash", "input": {}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_1", "content": first_big, "cache_control": {"type": "ephemeral"}},
                    {"type": "tool_result", "tool_use_id": "toolu_2", "content": second_big}
                ]}
            ]
        });
        let bytes = serde_json::to_vec(&req).unwrap();
        let res = compact_live_zone(&ws, &Body::parse(&bytes).unwrap(), &live_options(), None)
            .expect("second uncached block should compact");
        let out: Value = serde_json::from_slice(&res.body).unwrap();
        assert_eq!(
            out["messages"][1]["content"][0],
            req["messages"][1]["content"][0]
        );
        assert_eq!(res.stats.results, 1);
        assert!(
            out["messages"][1]["content"][1]["content"]
                .as_str()
                .unwrap()
                .contains("[justless recall ")
        );
    }

    #[test]
    fn exact_total_len_always_matches_formatted_footer() {
        for range_hint in [false, true] {
            let suffix = footer_range_hint(range_hint);
            for body_len in [100usize, 895, 896, 897, 898, 999, 1000, 3900] {
                for before in [8192usize, 10_000, 99_999, 1_234_567] {
                    let total = exact_total_len(body_len, before, range_hint).unwrap();
                    let id = "a".repeat(OBSERVATION_ID_LEN);
                    let footer = format!(
                        "\n[justless recall {id}{suffix} · compacted {total} of {before} bytes]"
                    );
                    assert_eq!(body_len + footer.len(), total);
                }
            }
        }
    }

    #[test]
    fn ndjson_logs_surface_middle_errors_and_parallel_results_compact_independently() {
        let (_dir, ws) = workspace();
        let mut ndjson = String::new();
        for i in 0..200 {
            if i == 100 {
                ndjson.push_str(
                    "{\"ts\":\"2026-11-25T10:01:40Z\",\"level\":\"ERROR\",\"msg\":\"payment gateway timeout\",\"order_id\":\"ord-999\"}\n",
                );
            } else {
                ndjson.push_str(&format!(
                    "{{\"ts\":\"2026-11-25T10:{:02}:{:02}Z\",\"level\":\"INFO\",\"msg\":\"request ok\",\"req\":\"r-{i:04}\"}}\n",
                    (i / 60) % 60,
                    i % 60
                ));
            }
        }
        // Unstructured UTF-8 prose with multibyte emojis to exercise bounded head+tail fallback.
        let mut prose = String::new();
        for i in 0..320 {
            prose.push_str(&format!(
                "Paragraph {i:03}: café 🦀 diagnostic note with unique sequence item-{i:04}.\n"
            ));
        }

        let req = json!({
            "model": "claude-opus-5-5",
            "messages": [
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "toolu_ndjson", "name": "Bash", "input": {}},
                    {"type": "tool_use", "id": "toolu_small", "name": "Bash", "input": {}},
                    {"type": "tool_use", "id": "toolu_prose", "name": "Bash", "input": {}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_ndjson", "content": ndjson},
                    {"type": "tool_result", "tool_use_id": "toolu_small", "content": "ok"},
                    {"type": "tool_result", "tool_use_id": "toolu_prose", "content": prose}
                ]}
            ]
        });
        let bytes = serde_json::to_vec(&req).unwrap();
        let result = compact_live_zone(&ws, &Body::parse(&bytes).unwrap(), &live_options(), None)
            .expect("both oversized parallel results should compact");
        assert_eq!(result.stats.results, 2);
        let out: Value = serde_json::from_slice(&result.body).unwrap();
        let ndjson_out = out["messages"][1]["content"][0]["content"]
            .as_str()
            .unwrap();
        let small_out = out["messages"][1]["content"][1]["content"]
            .as_str()
            .unwrap();
        let prose_out = out["messages"][1]["content"][2]["content"]
            .as_str()
            .unwrap();

        assert!(
            ndjson_out.contains("payment gateway timeout"),
            "{ndjson_out}"
        );
        assert!(ndjson_out.len() <= 4096);
        assert_eq!(small_out, "ok");
        assert!(prose_out.contains("Paragraph 000:"));
        assert!(prose_out.contains("Paragraph 319:"));
        assert!(prose_out.contains("[justless recall "));
        assert!(prose_out.len() <= 4096);
    }

    #[test]
    fn fails_open_when_no_prior_assistant_or_archive_unwritable() {
        let (_dir, ws) = workspace();
        let big = large_json_array();
        // Single user message with no prior assistant turn -> must not mutate.
        let no_assistant = json!({
            "model": "claude-opus-5-5",
            "messages": [
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_1", "content": big}]}
            ]
        });
        let bytes = serde_json::to_vec(&no_assistant).unwrap();
        assert!(
            compact_live_zone(&ws, &Body::parse(&bytes).unwrap(), &live_options(), None).is_none()
        );

        // Blocking `.justless/observations` with a regular file forces archive failure -> fail open!
        std::fs::create_dir_all(&ws.state).unwrap();
        std::fs::write(ws.state.join("observations"), b"not-a-directory").unwrap();
        let req = json!({
            "model": "claude-opus-5-5",
            "messages": [
                {"role": "assistant", "content": [{"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_1", "content": big}]}
            ]
        });
        let bytes = serde_json::to_vec(&req).unwrap();
        assert!(
            compact_live_zone(&ws, &Body::parse(&bytes).unwrap(), &live_options(), None).is_none()
        );
    }

    #[test]
    fn openai_chat_and_responses_compact_trailing_live_zone_only() {
        let (_dir, ws) = workspace();
        let big_json = large_json_array();
        let big_log = large_structured_log();
        let big_table = {
            let mut t = large_ascii_table();
            for i in 160..320 {
                t.push_str(&format!(
                    "| {:<3} | worker-{:<7} | us-east-1   | prod      | running  | 3        |\n",
                    i, i
                ));
            }
            t
        };
        let big_tb = large_python_traceback(&ws.root);

        // 1. OpenAI Chat Completions: trailing contiguous `role: "tool"` run after assistant.
        let chat_req = json!({
            "model": "gpt-4o",
            "messages": [
                {"role": "system", "content": "You are a coding agent."},
                {"role": "user", "content": "Inspect services."},
                {"role": "assistant", "content": null, "tool_calls": [{"id": "call_old", "type": "function", "function": {"name": "bash", "arguments": "{}"}}]},
                {"role": "tool", "tool_call_id": "call_old", "content": big_log},
                {"role": "assistant", "content": null, "tool_calls": [
                    {"id": "call_json", "type": "function", "function": {"name": "bash", "arguments": "{}"}},
                    {"id": "call_log", "type": "function", "function": {"name": "bash", "arguments": "{}"}}
                ]},
                {"role": "tool", "tool_call_id": "call_json", "content": big_json},
                {"role": "tool", "tool_call_id": "call_log", "content": big_log}
            ]
        });
        let chat_raw = serde_json::to_string_pretty(&chat_req)
            .unwrap()
            .replace("\"role\": ", "\"role\" :   ");
        let chat_parsed = Body::parse(chat_raw.as_bytes()).unwrap();
        let chat_res = compact_openai_chat_live_zone(&ws, &chat_parsed, &live_options(), None)
            .expect("chat trailing tools should compact");
        let chat_prefix_end = chat_raw.find("\"call_json\"").unwrap();
        assert_eq!(
            &chat_res.body[..chat_prefix_end],
            &chat_raw.as_bytes()[..chat_prefix_end]
        );
        assert_eq!(chat_res.stats.results, 2);
        let chat_pct = chat_res.stats.saved_bytes * 100 / chat_res.stats.bytes_before;
        assert!(chat_pct > 85, "chat saved only {chat_pct}%");
        let chat_out: Value = serde_json::from_slice(&chat_res.body).unwrap();
        assert_eq!(chat_out["messages"][3], chat_req["messages"][3]);
        assert!(
            chat_out["messages"][6]["content"]
                .as_str()
                .unwrap()
                .contains("ECONNREFUSED")
        );

        // Chat safety guards: no prior assistant, or ends with user message -> untouched.
        for skipped in [
            json!({"model": "gpt-4o", "messages": [{"role": "user", "content": "hi"}, {"role": "tool", "tool_call_id": "c1", "content": big_json}]}),
            json!({"model": "gpt-4o", "messages": [{"role": "assistant", "content": ""}, {"role": "tool", "tool_call_id": "c1", "content": big_json}, {"role": "user", "content": "next"}]}),
        ] {
            let raw = serde_json::to_vec(&skipped).unwrap();
            assert!(
                compact_openai_chat_live_zone(
                    &ws,
                    &Body::parse(&raw).unwrap(),
                    &live_options(),
                    None
                )
                .is_none()
            );
        }

        // 2. OpenAI Responses API: trailing contiguous `function_call_output` run in `input[]`.
        let resp_req = json!({
            "model": "gpt-5.4",
            "instructions": "You are a coding agent.",
            "input": [
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Debug billing."}]},
                {"type": "reasoning", "id": "rs_01", "encrypted_content": "opaque_encrypted_blob"},
                {"type": "function_call", "call_id": "call_old", "name": "shell", "arguments": "{}"},
                {"type": "function_call_output", "call_id": "call_old", "output": big_table},
                {"type": "function_call", "call_id": "call_tbl", "name": "shell", "arguments": "{}"},
                {"type": "function_call", "call_id": "call_tb", "name": "shell", "arguments": "{}"},
                {"type": "function_call_output", "call_id": "call_tbl", "output": big_table},
                {"type": "function_call_output", "call_id": "call_tb", "output": big_tb}
            ]
        });
        let resp_raw = serde_json::to_string_pretty(&resp_req)
            .unwrap()
            .replace("\"type\": ", "\"type\" :   ");
        let resp_parsed = Body::parse(resp_raw.as_bytes()).unwrap();
        let resp_res = compact_openai_responses_live_zone(&ws, &resp_parsed, &live_options(), None)
            .expect("responses trailing outputs should compact");
        let resp_prefix_end = resp_raw.rfind("\"call_tbl\"").unwrap();
        assert_eq!(
            &resp_res.body[..resp_prefix_end],
            &resp_raw.as_bytes()[..resp_prefix_end]
        );
        assert_eq!(resp_res.stats.results, 2);
        let resp_pct = resp_res.stats.saved_bytes * 100 / resp_res.stats.bytes_before;
        assert!(resp_pct > 80, "responses saved only {resp_pct}%");
        let resp_out: Value = serde_json::from_slice(&resp_res.body).unwrap();
        assert_eq!(resp_out["input"][3], resp_req["input"][3]);
        assert!(
            resp_out["input"][7]["output"]
                .as_str()
                .unwrap()
                .contains("ValueError: negative invoice total")
        );

        // Responses safety guards: no prior function_call/message, or ends with message -> untouched.
        for skipped in [
            json!({"model": "gpt-5.4", "input": [{"type": "function_call_output", "call_id": "c1", "output": big_tb}]}),
            json!({"model": "gpt-5.4", "input": [{"type": "function_call", "call_id": "c1", "name": "shell", "arguments": "{}"}, {"type": "function_call_output", "call_id": "c1", "output": big_tb}, {"type": "message", "role": "user", "content": "ok"}]}),
        ] {
            let raw = serde_json::to_vec(&skipped).unwrap();
            assert!(
                compact_openai_responses_live_zone(
                    &ws,
                    &Body::parse(&raw).unwrap(),
                    &live_options(),
                    None
                )
                .is_none()
            );
        }
    }

    #[test]
    fn skips_justless_recall_and_retrieval_calls_to_prevent_loops() {
        let (_dir, ws) = workspace();
        let big = large_json_array();
        // Anthropic shell `justless recall` + MCP `mcp__justless__recall` stay untouched.
        let anth = json!({
            "model": "claude-opus-5-5",
            "messages": [
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "t_sh", "name": "Bash", "input": {"command": "justless recall deadbeef"}},
                    {"type": "tool_use", "id": "t_mcp", "name": "mcp__justless__recall", "input": {"id": "deadbeef"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "t_sh", "content": big},
                    {"type": "tool_result", "tool_use_id": "t_mcp", "content": big}
                ]}
            ]
        });
        let raw = serde_json::to_vec(&anth).unwrap();
        assert!(
            compact_live_zone(&ws, &Body::parse(&raw).unwrap(), &live_options(), None).is_none()
        );

        // OpenAI Chat `justless expand` stays untouched.
        let chat = json!({
            "model": "gpt-4o",
            "messages": [
                {"role": "assistant", "content": null, "tool_calls": [
                    {"id": "c_rec", "type": "function", "function": {"name": "bash", "arguments": "{\"command\":\"justless expand src/lib.rs rev#1\"}"}}
                ]},
                {"role": "tool", "tool_call_id": "c_rec", "content": big}
            ]
        });
        let raw = serde_json::to_vec(&chat).unwrap();
        assert!(
            compact_openai_chat_live_zone(&ws, &Body::parse(&raw).unwrap(), &live_options(), None)
                .is_none()
        );

        // OpenAI Responses `justless log` stays untouched.
        let resp = json!({
            "model": "gpt-5.4",
            "input": [
                {"type": "function_call", "call_id": "r_log", "name": "shell", "arguments": "{\"cmd\":[\"justless\",\"log\",\"run_1\",\"--from\",\"1\"]}" },
                {"type": "function_call_output", "call_id": "r_log", "output": big}
            ]
        });
        let raw = serde_json::to_vec(&resp).unwrap();
        assert!(
            compact_openai_responses_live_zone(
                &ws,
                &Body::parse(&raw).unwrap(),
                &live_options(),
                None
            )
            .is_none()
        );
    }

    #[test]
    fn skips_spaced_root_chained_commands_and_anthropic_mcp_tool_use_server_name() {
        let (_dir, ws) = workspace();
        let big = large_json_array();

        assert!(contains_justless_retrieval_cmd(
            "justless --root '/tmp/My Project' recall deadbeef"
        ));
        assert!(contains_justless_retrieval_cmd(
            "justless --root \"/Users/alice/My Project\" search run-1 timeout"
        ));
        assert!(contains_justless_retrieval_cmd(
            "justless --root='/tmp/My Project' expand src/lib.rs rev#1"
        ));
        assert!(contains_justless_retrieval_cmd(
            "cd /repo&&justless log run-1"
        ));
        assert!(contains_justless_retrieval_cmd(
            "cd /repo;justless --root '/tmp/a;b' recall deadbeef|head -n 20"
        ));
        assert!(!contains_justless_retrieval_cmd(
            "echo \"justless recall deadbeef\""
        ));

        // Anthropic: spaced `--root`, unspaced `cd /repo&&justless log`, and
        // `mcp_tool_use` with `name: "recall"` + `server_name: "justless"` all skip!
        let req = json!({
            "model": "claude-opus-5-5",
            "messages": [
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "t_spaced", "name": "Bash", "input": {"command": "justless --root '/tmp/My Project' recall deadbeef"}},
                    {"type": "tool_use", "id": "t_chain", "name": "Bash", "input": {"command": "cd /repo&&justless log run-1"}},
                    {"type": "mcp_tool_use", "id": "t_mcp_srv", "name": "recall", "server_name": "justless", "input": {"id": "deadbeef"}},
                    {"type": "mcp_tool_use", "id": "t_other_srv", "name": "recall", "server_name": "other-mcp", "input": {"id": "deadbeef"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "t_spaced", "content": big},
                    {"type": "tool_result", "tool_use_id": "t_chain", "content": big},
                    {"type": "tool_result", "tool_use_id": "t_mcp_srv", "content": big},
                    {"type": "tool_result", "tool_use_id": "t_other_srv", "content": big}
                ]}
            ]
        });
        let raw = serde_json::to_vec(&req).unwrap();
        let res = compact_live_zone(&ws, &Body::parse(&raw).unwrap(), &live_options(), None)
            .expect("non-justless MCP server result should still compact");
        assert_eq!(res.stats.results, 1);
        let out: Value = serde_json::from_slice(&res.body).unwrap();
        assert_eq!(out["messages"][1]["content"][0]["content"], big);
        assert_eq!(out["messages"][1]["content"][1]["content"], big);
        assert_eq!(out["messages"][1]["content"][2]["content"], big);
        assert!(
            out["messages"][1]["content"][3]["content"]
                .as_str()
                .unwrap()
                .contains("[justless recall ")
        );
    }

    #[test]
    fn gemini_generate_content_compacts_live_zone_preserves_prefix_and_recalls() {
        let (_dir, ws) = workspace();
        let big_json = large_json_array();
        let big_log = large_structured_log();

        let req = json!({
            "systemInstruction": {"parts": [{"text": "You are a coding agent."}]},
            "cachedContent": "cachedContents/gemini-prefix-01",
            "tools": [{"functionDeclarations": [{"name": "run_shell", "description": "Run command"}]}],
            "contents": [
                {"role": "user", "parts": [{"text": "Diagnose billing-api errors."}]},
                {"role": "model", "parts": [
                    {"thought": true, "text": "Inspect older output first."},
                    {"thoughtSignature": "sig_gemini_01", "functionCall": {"name": "run_shell", "args": {"command": "cat older.log"}}}
                ]},
                {"role": "user", "parts": [
                    {"functionResponse": {"name": "run_shell", "response": {"output": big_log}}}
                ]},
                {"role": "model", "parts": [
                    {"thoughtSignature": "sig_gemini_02", "functionCall": {"name": "get_orders", "args": {}}},
                    {"functionCall": {"name": "run_shell", "args": {"command": "tail -n 220 api.log"}}}
                ]},
                {"role": "user", "parts": [
                    {"functionResponse": {"name": "get_orders", "response": {"output": big_json, "exitCode": 0}}},
                    {"functionResponse": {"name": "run_shell", "response": {"result": big_log}}},
                    {"text": "Summarize the root cause."}
                ]}
            ]
        });
        let raw = serde_json::to_string_pretty(&req)
            .unwrap()
            .replace("\"role\": ", "\"role\" :   ");
        let parsed = Body::parse(raw.as_bytes()).unwrap();
        let res = compact_gemini_live_zone(&ws, &parsed, &live_options(), None)
            .expect("gemini final functionResponse turn should compact");

        // Every byte before the final `contents` entry — systemInstruction,
        // cachedContent, tools, thoughtSignature, and earlier oversized
        // functionResponse — must remain 100% byte-for-byte identical.
        let orig_contents: Vec<&RawValue> =
            serde_json::from_str(parsed.raw("contents").unwrap().get()).unwrap();
        let last_start =
            orig_contents.last().unwrap().get().as_ptr() as usize - raw.as_ptr() as usize;
        assert_eq!(&res.body[..last_start], &raw.as_bytes()[..last_start]);

        assert_eq!(res.stats.results, 2);
        let pct = res.stats.saved_bytes * 100 / res.stats.bytes_before;
        assert!(pct > 85, "gemini saved only {pct}%");

        let out: Value = serde_json::from_slice(&res.body).unwrap();
        assert_eq!(out["systemInstruction"], req["systemInstruction"]);
        assert_eq!(out["cachedContent"], req["cachedContent"]);
        for i in 0..4 {
            assert_eq!(out["contents"][i], req["contents"][i], "turn {i}");
        }
        assert_eq!(
            out["contents"][4]["parts"][0]["functionResponse"]["response"]["exitCode"],
            0
        );
        assert_eq!(
            out["contents"][4]["parts"][2],
            req["contents"][4]["parts"][2]
        );

        // Verify exact lossless recall round-trip for both archived observations.
        for (part_idx, key, orig) in [(0usize, "output", &big_json), (1usize, "result", &big_log)] {
            let compacted = out["contents"][4]["parts"][part_idx]["functionResponse"]["response"]
                [key]
                .as_str()
                .unwrap();
            assert!(compacted.len() <= 4096);
            let footer = compacted.lines().last().unwrap();
            let id = footer
                .strip_prefix("[justless recall ")
                .and_then(|rest| rest.split_once(" · compacted "))
                .expect("recall footer")
                .0;
            let archived_bytes =
                std::fs::read(ws.state.join(format!("observations/{id}.json"))).unwrap();
            assert_eq!(justless_core::text::source_digest(&archived_bytes), id);
            let recovered: String = serde_json::from_slice(&archived_bytes).unwrap();
            assert_eq!(recovered, *orig);
        }
        assert!(
            out["contents"][4]["parts"][1]["functionResponse"]["response"]["result"]
                .as_str()
                .unwrap()
                .contains("ECONNREFUSED")
        );

        // `role: "function"` final turns are also supported.
        let fn_role_req = json!({
            "contents": [
                {"role": "model", "parts": [{"functionCall": {"name": "run_shell", "args": {"command": "tail api.log"}}}]},
                {"role": "function", "parts": [{"functionResponse": {"name": "run_shell", "response": {"stdout": big_log}}}]}
            ]
        });
        let fn_raw = serde_json::to_vec(&fn_role_req).unwrap();
        let fn_res =
            compact_gemini_live_zone(&ws, &Body::parse(&fn_raw).unwrap(), &live_options(), None)
                .expect("role: function final turn should compact");
        assert_eq!(fn_res.stats.results, 1);

        // Safety guards: single entry, no prior model turn, trailing model turn, or
        // plain user text without functionResponse must stay untouched.
        for skipped in [
            json!({"contents": [{"role": "user", "parts": [{"functionResponse": {"name": "run_shell", "response": {"output": big_json}}}]}]}),
            json!({"contents": [{"role": "user", "parts": [{"text": "hi"}]}, {"role": "user", "parts": [{"functionResponse": {"name": "run_shell", "response": {"output": big_json}}}]}]}),
            json!({"contents": [{"role": "user", "parts": [{"functionResponse": {"name": "run_shell", "response": {"output": big_json}}}]}, {"role": "model", "parts": [{"text": "prefill"}]}]}),
            json!({"contents": [{"role": "model", "parts": [{"text": "ok"}]}, {"role": "user", "parts": [{"text": big_json}]}]}),
        ] {
            let bytes = serde_json::to_vec(&skipped).unwrap();
            assert!(
                compact_gemini_live_zone(&ws, &Body::parse(&bytes).unwrap(), &live_options(), None)
                    .is_none()
            );
        }
    }

    #[test]
    fn gemini_skips_justless_recall_and_retrieval_function_calls() {
        let (_dir, ws) = workspace();
        let big = large_json_array();

        // 1. Classic Gemini `functionCall` without `id` invoking `justless recall` -> skipped.
        let shell_recall = json!({
            "contents": [
                {"role": "model", "parts": [
                    {"functionCall": {"name": "run_shell", "args": {"command": "justless recall deadbeef"}}}
                ]},
                {"role": "user", "parts": [
                    {"functionResponse": {"name": "run_shell", "response": {"output": big}}}
                ]}
            ]
        });
        let raw = serde_json::to_vec(&shell_recall).unwrap();
        assert!(
            compact_gemini_live_zone(&ws, &Body::parse(&raw).unwrap(), &live_options(), None)
                .is_none()
        );

        // 2. MCP retrieval tool name -> skipped.
        let mcp_recall = json!({
            "contents": [
                {"role": "model", "parts": [
                    {"functionCall": {"name": "mcp__justless__recall", "args": {"id": "deadbeef"}}}
                ]},
                {"role": "user", "parts": [
                    {"functionResponse": {"name": "mcp__justless__recall", "response": {"content": big}}}
                ]}
            ]
        });
        let raw = serde_json::to_vec(&mcp_recall).unwrap();
        assert!(
            compact_gemini_live_zone(&ws, &Body::parse(&raw).unwrap(), &live_options(), None)
                .is_none()
        );

        // 3. Parallel calls with `id`: retrieval call is skipped while sibling call compacts.
        let parallel = json!({
            "contents": [
                {"role": "model", "parts": [
                    {"functionCall": {"id": "call_rec", "name": "run_shell", "args": {"command": "justless recall deadbeef"}}},
                    {"functionCall": {"id": "call_cat", "name": "run_shell", "args": {"command": "curl /orders"}}}
                ]},
                {"role": "user", "parts": [
                    {"functionResponse": {"id": "call_rec", "name": "run_shell", "response": {"output": big}}},
                    {"functionResponse": {"id": "call_cat", "name": "run_shell", "response": {"output": big}}}
                ]}
            ]
        });
        let raw = serde_json::to_vec(&parallel).unwrap();
        let res = compact_gemini_live_zone(&ws, &Body::parse(&raw).unwrap(), &live_options(), None)
            .expect("non-retrieval sibling should still compact");
        assert_eq!(res.stats.results, 1);
        let out: Value = serde_json::from_slice(&res.body).unwrap();
        assert_eq!(
            out["contents"][1]["parts"][0]["functionResponse"]["response"]["output"],
            big
        );
        assert!(
            out["contents"][1]["parts"][1]["functionResponse"]["response"]["output"]
                .as_str()
                .unwrap()
                .contains("[justless recall ")
        );
    }

    #[test]
    fn sticky_cache_replays_identical_prefix_across_all_providers_and_verifies_sha256() {
        let (_dir, ws) = workspace();
        let sticky = Mutex::new(StickyCache::default());
        let big_log = large_structured_log();
        let big_json = large_json_array();

        // --- Anthropic Turn 1 -> commit -> Turn 2 (with sliding cache_control) ---
        let anth_t1 = json!({
            "model": "claude-opus-5-5",
            "messages": [
                {"role": "user", "content": "Investigate"},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "Step 1", "signature": "sig_1"},
                    {"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {"command": "tail api.log"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_1", "content": big_log}
                ]}
            ]
        });
        let t1_bytes = serde_json::to_vec(&anth_t1).unwrap();
        let r1 = compact_live_zone(
            &ws,
            &Body::parse(&t1_bytes).unwrap(),
            &live_options(),
            Some(&sticky),
        )
        .expect("t1 should compact");
        assert_eq!(r1.stats.results, 1);
        assert_eq!(r1.sticky_replayed, 0);
        assert_eq!(r1.pending_sticky.len(), 1);
        let t1_out: Value = serde_json::from_slice(&r1.body).unwrap();
        let t1_compacted = t1_out["messages"][2]["content"][0]["content"]
            .as_str()
            .unwrap()
            .to_owned();

        // Before commit (simulating failed 500 Turn 1), Turn 2 must NOT replay!
        let anth_t2 = json!({
            "model": "claude-opus-5-5",
            "messages": [
                {"role": "user", "content": "Investigate"},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "Step 1", "signature": "sig_1"},
                    {"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {"command": "tail api.log"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_1", "content": big_log, "cache_control": {"type": "ephemeral"}}
                ]},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "Step 2", "signature": "sig_2"},
                    {"type": "tool_use", "id": "toolu_2", "name": "Bash", "input": {"command": "curl /orders"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_2", "content": big_json}
                ]}
            ]
        });
        let t2_bytes = serde_json::to_vec(&anth_t2).unwrap();
        let r2_uncommitted = compact_live_zone(
            &ws,
            &Body::parse(&t2_bytes).unwrap(),
            &live_options(),
            Some(&sticky),
        )
        .expect("t2 live should compact");
        assert_eq!(r2_uncommitted.sticky_replayed, 0);
        let t2_uncommitted_out: Value = serde_json::from_slice(&r2_uncommitted.body).unwrap();
        assert_eq!(
            t2_uncommitted_out["messages"][2]["content"][0]["content"],
            big_log
        );

        // Commit Turn 1's sticky entry (2xx upstream), then replay on Turn 2:
        sticky.lock().unwrap().commit_all(r1.pending_sticky);
        let r2 = compact_live_zone(
            &ws,
            &Body::parse(&t2_bytes).unwrap(),
            &live_options(),
            Some(&sticky),
        )
        .expect("t2 should replay t1 and compact t2");
        assert_eq!(r2.sticky_replayed, 1);
        assert_eq!(r2.stats.results, 1);
        let t2_out: Value = serde_json::from_slice(&r2.body).unwrap();
        assert_eq!(
            t2_out["messages"][2]["content"][0]["content"]
                .as_str()
                .unwrap(),
            t1_compacted,
            "Turn 2 must replay Turn 1 byte-identically even after cache_control slid onto it"
        );
        sticky.lock().unwrap().commit_all(r2.pending_sticky);

        // Turn 3 with plain-text user follow-up MUST still replay both Turn 1 and Turn 2!
        let mut anth_t3 = anth_t2.clone();
        anth_t3["messages"].as_array_mut().unwrap().push(json!({
            "role": "assistant",
            "content": [{"type": "text", "text": "Found ECONNREFUSED."}]
        }));
        anth_t3["messages"].as_array_mut().unwrap().push(json!({
            "role": "user",
            "content": "Summarize in two bullets."
        }));
        let t3_bytes = serde_json::to_vec(&anth_t3).unwrap();
        let r3 = compact_live_zone(
            &ws,
            &Body::parse(&t3_bytes).unwrap(),
            &live_options(),
            Some(&sticky),
        )
        .expect("plain follow-up turn must still replay sticky prior turns");
        assert_eq!(r3.sticky_replayed, 2);
        assert_eq!(r3.stats.results, 0);
        let t3_out: Value = serde_json::from_slice(&r3.body).unwrap();
        assert_eq!(
            t3_out["messages"][2]["content"][0]["content"]
                .as_str()
                .unwrap(),
            t1_compacted
        );
        assert_eq!(
            t3_out["messages"][4]["content"][0]["content"],
            t2_out["messages"][4]["content"][0]["content"]
        );

        // Mutated Turn 1 content (same tool_use_id, different sha256) must NOT replay stale value!
        let mut anth_mutated = anth_t3.clone();
        anth_mutated["messages"][2]["content"][0]["content"] =
            json!(format!("{big_log}\nMUTATED_LINE"));
        let mut_bytes = serde_json::to_vec(&anth_mutated).unwrap();
        let r_mut = compact_live_zone(
            &ws,
            &Body::parse(&mut_bytes).unwrap(),
            &live_options(),
            Some(&sticky),
        )
        .expect("toolu_2 still replays");
        assert_eq!(r_mut.sticky_replayed, 1);
        let mut_out: Value = serde_json::from_slice(&r_mut.body).unwrap();
        assert!(
            mut_out["messages"][2]["content"][0]["content"]
                .as_str()
                .unwrap()
                .ends_with("MUTATED_LINE")
        );

        // --- Stateful OpenAI Responses (`previous_response_id`) single-item delta ---
        let delta_req = json!({
            "model": "gpt-5.4",
            "previous_response_id": "resp_abc123",
            "input": [
                {"type": "function_call_output", "call_id": "call_delta_1", "output": big_log}
            ]
        });
        let delta_bytes = serde_json::to_vec(&delta_req).unwrap();
        let delta_res = compact_openai_responses_live_zone(
            &ws,
            &Body::parse(&delta_bytes).unwrap(),
            &live_options(),
            Some(&sticky),
        )
        .expect("stateful previous_response_id single-item function_call_output must compact");
        assert_eq!(delta_res.stats.results, 1);
        let delta_out: Value = serde_json::from_slice(&delta_res.body).unwrap();
        let delta_compacted = delta_out["input"][0]["output"].as_str().unwrap();
        assert!(delta_compacted.contains("ECONNREFUSED"));
        assert!(delta_compacted.contains("[justless recall "));
        assert!(delta_compacted.len() <= 4096);

        // Explicit `previous_response_id: null` still requires a prior turn!
        let null_prev = json!({
            "model": "gpt-5.4",
            "previous_response_id": null,
            "input": [
                {"type": "function_call_output", "call_id": "call_delta_1", "output": big_log}
            ]
        });
        assert!(
            compact_openai_responses_live_zone(
                &ws,
                &Body::parse(&serde_json::to_vec(&null_prev).unwrap()).unwrap(),
                &live_options(),
                None
            )
            .is_none()
        );
    }

    #[test]
    fn sticky_cache_enforces_lru_entry_and_byte_limits() {
        let mut cache = StickyCache::with_limits(2, 1024 * 1024);
        let mk = |id: &str| {
            (
                StickyKey {
                    endpoint: StickyEndpoint::Anthropic,
                    locator: StickyLocator::CallId {
                        call_id: id.into(),
                        field_key: None,
                        block_idx: None,
                    },
                    raw_sha256: sha256_str(id),
                },
                StickyEntry {
                    encoded_json: format!("\"compacted_{id}\""),
                    before_bytes: 10_000,
                    after_bytes: 120,
                    min_turn_index: 0,
                },
            )
        };
        let (k1, e1) = mk("t1");
        let (k2, e2) = mk("t2");
        let (k3, e3) = mk("t3");
        cache.commit(k1.clone(), e1);
        cache.commit(k2.clone(), e2);
        // Touch k1 so k2 becomes the LRU victim.
        assert!(cache.lookup(&k1, 0).is_some());
        cache.commit(k3.clone(), e3);
        assert!(cache.lookup(&k1, 0).is_some(), "recently touched k1 kept");
        assert!(
            cache.lookup(&k2, 0).is_none(),
            "least-recently-used k2 evicted"
        );
        assert!(cache.lookup(&k3, 0).is_some(), "newest k3 kept");
    }

    #[test]
    fn unwraps_json_tool_envelope_into_valid_json_preserving_metadata_and_exact_recall() {
        let (_dir, ws) = workspace();
        let inner_log = large_structured_log();
        let envelope = json!({
            "exit_code": 0,
            "status": "ok",
            "duration_ms": 342,
            "output": inner_log
        });
        let raw_envelope = serde_json::to_string(&envelope).unwrap();
        assert!(raw_envelope.len() > 15_000);

        let req = json!({
            "model": "claude-opus-5-5",
            "messages": [
                {"role": "assistant", "content": [{"type": "tool_use", "id": "toolu_env", "name": "Bash", "input": {"command": "run"}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_env", "content": raw_envelope}]}
            ]
        });
        let bytes = serde_json::to_vec(&req).unwrap();
        let res = compact_live_zone(&ws, &Body::parse(&bytes).unwrap(), &live_options(), None)
            .expect("json envelope should compact");
        let out: Value = serde_json::from_slice(&res.body).unwrap();
        let compacted_str = out["messages"][1]["content"][0]["content"]
            .as_str()
            .unwrap();
        assert!(compacted_str.len() <= 4096);

        // Must parse back as 100% VALID JSON with all sibling metadata intact!
        let parsed_env: Value = serde_json::from_str(compacted_str)
            .unwrap_or_else(|e| panic!("not valid JSON: {e}\n{compacted_str}"));
        assert_eq!(parsed_env["exit_code"], 0);
        assert_eq!(parsed_env["status"], "ok");
        assert_eq!(parsed_env["duration_ms"], 342);
        let inner_out = parsed_env["output"].as_str().unwrap();
        assert!(inner_out.contains("ECONNREFUSED"), "{inner_out}");
        let footer = inner_out.lines().last().unwrap();
        let id = footer
            .strip_prefix("[justless recall ")
            .and_then(|rest| rest.split_once(" · compacted "))
            .expect("embedded recall footer")
            .0;

        // Exact byte-for-byte recall reproduces the ORIGINAL JSON envelope!
        let archived = std::fs::read(ws.state.join(format!("observations/{id}.json"))).unwrap();
        let recovered: String = serde_json::from_slice(&archived).unwrap();
        assert_eq!(recovered, raw_envelope);

        // Re-running live compaction on the already-compacted JSON envelope is a no-op!
        let second_req = json!({
            "model": "claude-opus-5-5",
            "messages": [
                {"role": "assistant", "content": [{"type": "tool_use", "id": "toolu_env2", "name": "Bash", "input": {}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_env2", "content": compacted_str}]}
            ]
        });
        let mut small_min = live_options();
        small_min.compact_live_min_bytes = 256;
        assert!(
            compact_live_zone(
                &ws,
                &Body::parse(&serde_json::to_vec(&second_req).unwrap()).unwrap(),
                &small_min,
                None
            )
            .is_none()
        );
    }

    #[test]
    fn compacts_unified_diff_csv_buildkit_and_middle_failure_outputs() {
        let (_dir, ws) = workspace();

        // 1. Unified diff
        let mut diff_text = String::new();
        for f in 0..6 {
            diff_text.push_str(&format!("diff --git a/src/file_{f}.rs b/src/file_{f}.rs\n"));
            diff_text.push_str("index 1111111..2222222 100644\n");
            diff_text.push_str(&format!("--- a/src/file_{f}.rs\n+++ b/src/file_{f}.rs\n"));
            for h in 0..3 {
                let start = 10 + h * 40;
                diff_text.push_str(&format!(
                    "@@ -{start},8 +{start},14 @@ fn part_{f}_{h}() {{\n"
                ));
                diff_text.push_str("     let before = 1;\n");
                for k in 0..5 {
                    diff_text.push_str(&format!("-    old_stmt_{f}_{h}_{k}();\n"));
                }
                for k in 0..11 {
                    diff_text.push_str(&format!("+    new_stmt_{f}_{h}_{k}(value);\n"));
                }
                diff_text.push_str("     let after = 2;\n");
            }
        }
        assert!(diff_text.len() > 8192);

        // 2. RFC 4180 CSV
        let mut csv_text = String::from("id,service,region,env,status,latency_ms,owner\n");
        for i in 0..260 {
            csv_text.push_str(&format!(
                "{i},billing-api,us-east-1,production,healthy,{},platform-team\n",
                10 + (i % 40)
            ));
        }
        assert!(csv_text.len() > 8192);

        // 3. BuildKit log
        let mut bk_text =
            String::from("#0 building with \"default\" instance using docker driver\n");
        bk_text.push_str("#1 [internal] load build definition from Dockerfile\n");
        bk_text.push_str("#1 DONE 0.1s\n");
        bk_text.push_str("#2 [builder 1/4] FROM docker.io/library/rust:1.91-slim\n");
        bk_text.push_str("#2 CACHED\n");
        bk_text.push_str("#3 [builder 2/4] RUN cargo build --release\n");
        for i in 0..220 {
            bk_text.push_str(&format!(
                "#3 1.{i:03}    Compiling dependency_crate_{i:03} v0.1.{i} (/usr/local/cargo/registry/src/dep_{i:03})\n"
            ));
        }
        bk_text.push_str("#3 DONE 42.8s\n");
        bk_text.push_str("#4 exporting to image\n");
        bk_text.push_str("#4 exporting layers 1.2s done\n");
        bk_text.push_str("#4 DONE 1.4s\n");
        assert!(bk_text.len() > 8192);

        // 4. Plain compiler/test output with failure strictly in the MIDDLE
        let mut compiler_text = String::new();
        for i in 0..140 {
            compiler_text.push_str(&format!(
                "   Compiling workspace_module_{i:03} v0.1.0 (/repo/crates/mod_{i:03})\n"
            ));
        }
        compiler_text.push_str("error[E0308]: mismatched types\n");
        compiler_text.push_str("  --> src/billing.rs:88:12\n");
        compiler_text.push_str("   |\n");
        compiler_text.push_str("88 |     return \"invalid_amount\";\n");
        compiler_text.push_str("   |            ^^^^^^^^^^^^^^^^ expected `u64`, found `&str`\n");
        compiler_text.push_str("   = note: required by `charge_invoice`\n");
        for i in 140..280 {
            compiler_text.push_str(&format!(
                "   Compiling workspace_module_{i:03} v0.1.0 (/repo/crates/mod_{i:03})\n"
            ));
        }
        compiler_text.push_str("warning: build finished with errors\n");
        assert!(compiler_text.len() > 16_000);

        for (kind, payload, must_contain) in [
            ("diff", &diff_text, "[diff: 6 files, +198/-90, 18 hunks"),
            ("csv", &csv_text, "billing-api"),
            ("buildkit", &bk_text, "[L"),
            (
                "middle-error",
                &compiler_text,
                "error[E0308]: mismatched types",
            ),
        ] {
            let req = json!({
                "model": "claude-opus-5-5",
                "messages": [
                    {"role": "assistant", "content": [{"type": "tool_use", "id": format!("t_{kind}"), "name": "Bash", "input": {}}]},
                    {"role": "user", "content": [{"type": "tool_result", "tool_use_id": format!("t_{kind}"), "content": payload}]}
                ]
            });
            let bytes = serde_json::to_vec(&req).unwrap();
            let res = compact_live_zone(&ws, &Body::parse(&bytes).unwrap(), &live_options(), None)
                .unwrap_or_else(|| panic!("{kind} should compact"));
            let out: Value = serde_json::from_slice(&res.body).unwrap();
            let compacted = out["messages"][1]["content"][0]["content"]
                .as_str()
                .unwrap();
            assert!(compacted.len() <= 4096, "{kind} exceeded budget");
            assert!(
                !compacted.contains("[stdout:"),
                "{kind} leaked [stdout: tag:\n{compacted}"
            );
            assert!(
                compacted.contains(must_contain),
                "{kind} missing {must_contain:?}:\n{compacted}"
            );
            if kind == "middle-error" {
                assert!(
                    compacted.contains("src/billing.rs:88:12")
                        && compacted.contains("expected `u64`, found `&str`"),
                    "middle-error dropped location/expected detail:\n{compacted}"
                );
            }
            let footer = compacted.lines().last().unwrap();
            let id = footer
                .strip_prefix("[justless recall ")
                .and_then(|rest| rest.split_once(" · compacted "))
                .expect("recall footer")
                .0;
            let archived = std::fs::read(ws.state.join(format!("observations/{id}.json"))).unwrap();
            let recovered: String = serde_json::from_slice(&archived).unwrap();
            assert_eq!(recovered, *payload, "{kind} recall mismatch");
        }
    }

    fn large_rust_source() -> String {
        let mut src = String::from(
            "use std::collections::HashMap;\n\
             use std::fmt;\n\
             use std::io;\n\
             use std::path::PathBuf;\n\n\
             pub struct BillingLedger {\n\
                 pub entries: HashMap<String, u64>,\n\
                 pub root: PathBuf,\n\
             }\n\n",
        );
        for i in 0..28 {
            src.push_str(&format!(
                "pub fn compute_invoice_total_{i:02}(subtotal_cents: u64, tax_bps: u64) -> u64 {{\n\
                     let tax = subtotal_cents.saturating_mul(tax_bps) / 10_000;\n\
                     let fee = (subtotal_cents + tax) / 100;\n\
                     let discount = if subtotal_cents > 50_000 {{ {i} * 25 }} else {{ 0 }};\n\
                     let net = subtotal_cents.saturating_add(tax).saturating_add(fee);\n\
                     let adjusted = net.saturating_sub(discount);\n\
                     let audit_tag = format!(\"inv-{i:02}-{{adjusted}}\");\n\
                     let _ = audit_tag.len();\n\
                     adjusted\n\
                 }}\n\n"
            ));
        }
        src
    }

    fn large_typescript_source() -> String {
        let mut src = String::from(
            "import { Request, Response } from 'express';\n\
             import { Logger } from './logger';\n\
             import { Metrics } from './metrics';\n\n\
             export interface CheckoutPayload {\n\
               customerId: string;\n\
               amountCents: number;\n\
               currency: string;\n\
             }\n\n",
        );
        for i in 0..26 {
            src.push_str(&format!(
                "export async function processOrderStage{i:02}(req: Request, payload: CheckoutPayload): Promise<number> {{\n\
                   const base = payload.amountCents + {i} * 10;\n\
                   const fee = Math.floor(base * 0.029) + 30;\n\
                   const label = `stage-{i:02}:${{payload.customerId}}:${{payload.currency}}`;\n\
                   if (label.length === 0) {{ throw new Error('missing customer'); }}\n\
                   const total = base + fee;\n\
                   return total;\n\
                 }}\n\n"
            ));
        }
        src
    }

    fn large_python_source() -> String {
        let mut src = String::from(
            "import json\n\
             import math\n\
             from dataclasses import dataclass\n\n\
             @dataclass\n\
             class InvoiceRecord:\n\
                 invoice_id: str\n\
                 amount_cents: int\n\n",
        );
        for i in 0..28 {
            src.push_str(&format!(
                "def reconcile_batch_{i:02}(records: list[InvoiceRecord], rate_bps: int) -> int:\n\
                     subtotal = sum(r.amount_cents for r in records)\n\
                     tax = (subtotal * rate_bps) // 10000\n\
                     fee = int(math.ceil(subtotal * 0.015)) + {i}\n\
                     marker = json.dumps({{'batch': {i}, 'count': len(records)}})\n\
                     if not marker:\n\
                         raise ValueError('empty marker')\n\
                     return subtotal + tax + fee\n\n"
            ));
        }
        src
    }

    fn large_markdown_doc() -> String {
        let mut md = String::from(
            "# Proxy Architecture Specification\n\nOverview of local zero-network request-boundary compaction.\n\n",
        );
        for i in 0..22 {
            md.push_str(&format!("## Section {i:02}: Pipeline Stage {i:02}\n\n"));
            for p in 0..6 {
                md.push_str(&format!(
                    "Paragraph {p} for stage {i:02}: deterministic local transformations preserve byte-identical cache prefixes across turns while archiving exact original tool outputs for lossless recall.\n\n"
                ));
            }
        }
        md
    }

    fn add_gutter(text: &str, start_line: usize, style: &str) -> String {
        let mut out = String::with_capacity(text.len() + text.lines().count() * 10);
        for (idx, line) in text.split_inclusive('\n').enumerate() {
            let n = start_line + idx;
            match style {
                "arrow" => out.push_str(&format!("{n:>6}→{line}")),
                "tab" => out.push_str(&format!("{n:>6}\t{line}")),
                "pipe" => out.push_str(&format!("{n:>5} | {line}")),
                "colon" => out.push_str(&format!("{n}: {line}")),
                _ => unreachable!(),
            }
        }
        out
    }

    fn large_html_snapshot() -> String {
        let mut html = String::from(
            "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n\
             <title>Checkout Console</title>\n<style>\n",
        );
        for i in 0..90 {
            html.push_str(&format!(
                ".utility-rule-{i:03} {{ margin: {i}px; padding: {i}px; color: #334155; }}\n"
            ));
        }
        html.push_str("</style>\n<script>\n");
        for i in 0..90 {
            html.push_str(&format!(
                "window.__BUNDLE_{i:03}__ = function(x) {{ return x < 10 ? x + {i} : x; }};\n"
            ));
        }
        let b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJ".repeat(50);
        html.push_str(&format!(
            "</script>\n</head>\n<body>\n\
             <!-- hydrated dom -->\n\
             <noscript>Enable JS</noscript>\n\
             <div class=\"min-h-screen flex flex-col bg-slate-950 text-slate-100 p-8 gap-6\" style=\"background:#000\" data-tracking=\"abc\">\n\
               <header><h1>Checkout Console</h1><nav aria-label=\"Top\"><a href=\"/orders\" data-testid=\"nav-orders\">Orders</a></nav></header>\n\
               <main>\n\
                 <div role=\"alert\" data-testid=\"err-banner\" class=\"error-box\">Card declined: insufficient funds</div>\n\
                 <form action=\"/charge\" method=\"post\" data-testid=\"charge-form\">\n\
                   <input id=\"email\" name=\"email\" type=\"email\" placeholder=\"ops@acme.test\" aria-label=\"Email\" data-testid=\"email-field\">\n\
                   <button type=\"submit\" data-testid=\"submit-btn\"><svg viewBox=\"0 0 16 16\"><path d=\"M0 0 L8 8\"/></svg>Charge</button>\n\
                 </form>\n\
                 <img alt=\"Hero\" src=\"data:image/png;base64,{b64}\">\n\
               </main>\n\
             </div>\n</body>\n</html>\n"
        ));
        html
    }

    #[test]
    fn outlines_rust_ts_python_and_markdown_reads_with_gutters_offsets_and_sticky_alignment() {
        let (_dir, ws) = workspace();
        let rs = large_rust_source();
        let ts = large_typescript_source();
        let py = large_python_source();
        let md = large_markdown_doc();
        assert!(rs.len() > 9_000 && ts.len() > 8_500 && py.len() > 8_500 && md.len() > 16_000);

        // 1. Anthropic `Read` with `file_path` — raw Rust & `123→` guttered Rust with offset L120.
        let rs_gutter = add_gutter(&rs, 120, "arrow");
        let sticky = Mutex::new(StickyCache::default());
        let t1_req = json!({
            "model": "claude-opus-5-5",
            "messages": [
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "toolu_rs_raw", "name": "Read", "input": {"file_path": "src/billing.rs"}},
                    {"type": "tool_use", "id": "toolu_rs_off", "name": "Read", "input": {"file_path": "src/billing_slice.rs"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_rs_raw", "content": rs},
                    {"type": "tool_result", "tool_use_id": "toolu_rs_off", "content": rs_gutter}
                ]}
            ]
        });
        let r1 = compact_live_zone(
            &ws,
            &Body::parse(&serde_json::to_vec(&t1_req).unwrap()).unwrap(),
            &live_options(),
            Some(&sticky),
        )
        .expect("rust reads should outline");
        assert_eq!(r1.stats.results, 2);
        let out1: Value = serde_json::from_slice(&r1.body).unwrap();
        let raw_outline = out1["messages"][1]["content"][0]["content"]
            .as_str()
            .unwrap()
            .to_owned();
        let off_outline = out1["messages"][1]["content"][1]["content"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(raw_outline.starts_with("[outline: src/billing.rs · "));
        assert!(raw_outline.contains("struct BillingLedger"));
        assert!(raw_outline.contains("compute_invoice_total_00"));
        assert!(raw_outline.contains(" --from A --to B · compacted "));
        assert!(off_outline.starts_with("[outline: src/billing_slice.rs · L120-L"));
        assert!(
            off_outline.contains("L125-128 struct BillingLedger"),
            "{off_outline}"
        );
        assert!(off_outline.contains(" --from A --to B · compacted "));

        // Verify exact unmutated archive recovery (including original `123→` gutter!).
        for (compacted, orig) in [(&raw_outline, &rs), (&off_outline, &rs_gutter)] {
            let footer = compacted.lines().last().unwrap();
            let id = footer
                .strip_prefix("[justless recall ")
                .and_then(|s| s.split_once(" --from A --to B · compacted "))
                .expect("outline recall footer")
                .0;
            let archived = std::fs::read(ws.state.join(format!("observations/{id}.json"))).unwrap();
            let recovered: String = serde_json::from_slice(&archived).unwrap();
            assert_eq!(recovered, *orig);
        }

        // Commit Turn 1 -> Turn 2 replays exact outlined prefix byte-for-byte!
        sticky.lock().unwrap().commit_all(r1.pending_sticky);
        let mut t2_req = t1_req.clone();
        t2_req["messages"].as_array_mut().unwrap().push(json!({
            "role": "assistant",
            "content": [{"type": "tool_use", "id": "toolu_md", "name": "Read", "input": {"Path": "docs/spec.md"}}]
        }));
        t2_req["messages"].as_array_mut().unwrap().push(json!({
            "role": "user",
            "content": [{"type": "tool_result", "tool_use_id": "toolu_md", "content": add_gutter(&md, 1, "colon")}]
        }));
        let r2 = compact_live_zone(
            &ws,
            &Body::parse(&serde_json::to_vec(&t2_req).unwrap()).unwrap(),
            &live_options(),
            Some(&sticky),
        )
        .expect("t2 should replay rust outlines and outline markdown");
        assert_eq!(r2.sticky_replayed, 2);
        assert_eq!(r2.stats.results, 1);
        let out2: Value = serde_json::from_slice(&r2.body).unwrap();
        assert_eq!(out2["messages"][1]["content"][0]["content"], raw_outline);
        assert_eq!(out2["messages"][1]["content"][1]["content"], off_outline);
        let md_outline = out2["messages"][3]["content"][0]["content"]
            .as_str()
            .unwrap();
        assert!(md_outline.starts_with("[outline: docs/spec.md · "));
        assert!(
            md_outline.contains("h1 Proxy Architecture Specification"),
            "{md_outline}"
        );
        assert!(
            md_outline.contains("h2 Section 00: Pipeline Stage 00"),
            "{md_outline}"
        );

        // 2. OpenAI Chat (`TargetFile` + pipe gutter `   123 | `) -> TypeScript Tree-sitter outline.
        let ts_pipe = add_gutter(&ts, 50, "pipe");
        let chat_req = json!({
            "model": "gpt-4o",
            "messages": [
                {"role": "assistant", "content": null, "tool_calls": [{
                    "id": "call_ts",
                    "type": "function",
                    "function": {"name": "read_file", "arguments": "{\"TargetFile\":\"src/checkout.ts\"}"}
                }]},
                {"role": "tool", "tool_call_id": "call_ts", "content": ts_pipe}
            ]
        });
        let chat_res = compact_openai_chat_live_zone(
            &ws,
            &Body::parse(&serde_json::to_vec(&chat_req).unwrap()).unwrap(),
            &live_options(),
            None,
        )
        .expect("TS read should outline");
        let chat_out: Value = serde_json::from_slice(&chat_res.body).unwrap();
        let ts_outline = chat_out["messages"][1]["content"].as_str().unwrap();
        assert!(
            ts_outline.starts_with("[outline: src/checkout.ts · L50-L"),
            "{ts_outline}"
        );
        assert!(
            ts_outline.contains("interface CheckoutPayload"),
            "{ts_outline}"
        );
        assert!(ts_outline.contains("processOrderStage00"), "{ts_outline}");

        // 3. OpenAI Responses (`AbsolutePath` + tab gutter `123\t`) -> Python Tree-sitter outline.
        let py_tab = add_gutter(&py, 1, "tab");
        let resp_req = json!({
            "model": "gpt-5.4",
            "input": [
                {"type": "function_call", "call_id": "call_py", "name": "view_file", "arguments": "{\"AbsolutePath\":\"/repo/billing/reconcile.py\"}"},
                {"type": "function_call_output", "call_id": "call_py", "output": py_tab}
            ]
        });
        let resp_res = compact_openai_responses_live_zone(
            &ws,
            &Body::parse(&serde_json::to_vec(&resp_req).unwrap()).unwrap(),
            &live_options(),
            None,
        )
        .expect("Python read should outline");
        let resp_out: Value = serde_json::from_slice(&resp_res.body).unwrap();
        let py_outline = resp_out["input"][1]["output"].as_str().unwrap();
        assert!(
            py_outline.starts_with("[outline: /repo/billing/reconcile.py · "),
            "{py_outline}"
        );
        assert!(py_outline.contains("class InvoiceRecord"), "{py_outline}");
        assert!(py_outline.contains("reconcile_batch_00"), "{py_outline}");

        // 4. Gemini parallel unkeyed `read_file` calls paired by call index + function name.
        let gem_req = json!({
            "contents": [
                {"role": "model", "parts": [
                    {"functionCall": {"name": "read_file", "args": {"path": "src/billing.rs"}}},
                    {"functionCall": {"name": "read_file", "args": {"path": "src/reconcile.py"}}}
                ]},
                {"role": "user", "parts": [
                    {"functionResponse": {"name": "read_file", "response": {"content": rs}}},
                    {"functionResponse": {"name": "read_file", "response": {"content": py}}}
                ]}
            ]
        });
        let gem_res = compact_gemini_live_zone(
            &ws,
            &Body::parse(&serde_json::to_vec(&gem_req).unwrap()).unwrap(),
            &live_options(),
            None,
        )
        .expect("Gemini parallel reads should outline");
        let gem_out: Value = serde_json::from_slice(&gem_res.body).unwrap();
        let gem_rs = gem_out["contents"][1]["parts"][0]["functionResponse"]["response"]["content"]
            .as_str()
            .unwrap();
        let gem_py = gem_out["contents"][1]["parts"][1]["functionResponse"]["response"]["content"]
            .as_str()
            .unwrap();
        assert!(gem_rs.starts_with("[outline: src/billing.rs · "));
        assert!(gem_rs.contains("struct BillingLedger"));
        assert!(gem_py.starts_with("[outline: src/reconcile.py · "));
        assert!(gem_py.contains("class InvoiceRecord"));
    }

    #[test]
    fn compacts_html_directly_and_inside_json_envelopes_without_misclassifying_code() {
        let (_dir, ws) = workspace();
        let html = large_html_snapshot();
        assert!(html.len() > 14_000);

        // 1. Direct HTML tool result
        let direct_req = json!({
            "model": "claude-opus-5-5",
            "messages": [
                {"role": "assistant", "content": [{"type": "tool_use", "id": "t_dom", "name": "browser_snapshot", "input": {"url": "https://acme.test/checkout"}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t_dom", "content": html}]}
            ]
        });
        let direct_res = compact_live_zone(
            &ws,
            &Body::parse(&serde_json::to_vec(&direct_req).unwrap()).unwrap(),
            &live_options(),
            None,
        )
        .expect("direct HTML snapshot should compact");
        let saved_pct = direct_res.stats.saved_bytes * 100 / direct_res.stats.bytes_before;
        assert!(saved_pct > 70, "HTML saved only {saved_pct}%");
        let direct_out: Value = serde_json::from_slice(&direct_res.body).unwrap();
        let dom = direct_out["messages"][1]["content"][0]["content"]
            .as_str()
            .unwrap();
        assert!(dom.starts_with("[html: compact DOM]\n"), "{dom}");
        assert!(dom.contains("<title>Checkout Console</title>"));
        assert!(dom.contains("Card declined: insufficient funds"));
        assert!(dom.contains("data-testid=\"email-field\""));
        assert!(dom.contains("[svg] Charge"));
        assert!(dom.contains("src=\"[data-uri]\""));
        assert!(!dom.contains("__BUNDLE_000__"));
        assert!(!dom.contains("utility-rule-"));

        // 2. Unwrapped JSON envelope `{"url": ..., "html": "<!DOCTYPE html>..."}`
        let env_raw = serde_json::to_string(&json!({
            "url": "https://acme.test/checkout",
            "status": 200,
            "html": html
        }))
        .unwrap();
        let env_req = json!({
            "model": "claude-opus-5-5",
            "messages": [
                {"role": "assistant", "content": [{"type": "tool_use", "id": "t_env_dom", "name": "mcp__browser__fetch", "input": {}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t_env_dom", "content": env_raw}]}
            ]
        });
        let env_res = compact_live_zone(
            &ws,
            &Body::parse(&serde_json::to_vec(&env_req).unwrap()).unwrap(),
            &live_options(),
            None,
        )
        .expect("JSON-wrapped HTML should compact");
        let env_out: Value = serde_json::from_slice(&env_res.body).unwrap();
        let env_str = env_out["messages"][1]["content"][0]["content"]
            .as_str()
            .unwrap();
        let parsed: Value = serde_json::from_str(env_str).expect("must remain valid JSON");
        assert_eq!(parsed["url"], "https://acme.test/checkout");
        assert_eq!(parsed["status"], 200);
        let inner_html = parsed["html"].as_str().unwrap();
        assert!(
            inner_html.starts_with("[html: compact DOM]\n"),
            "{inner_html}"
        );
        assert!(inner_html.contains("data-testid=\"submit-btn\""));
        let footer = inner_html.lines().last().unwrap();
        let id = footer
            .strip_prefix("[justless recall ")
            .and_then(|s| s.split_once(" · compacted "))
            .expect("recall footer")
            .0;
        let archived = std::fs::read(ws.state.join(format!("observations/{id}.json"))).unwrap();
        let recovered: String = serde_json::from_slice(&archived).unwrap();
        assert_eq!(recovered, env_raw);

        // 3. Non-HTML payloads (Rust generics, TSX source without file_path, plain prose) NEVER hit HTML compactor!
        let mut rust_generics = String::new();
        for i in 0..80 {
            rust_generics.push_str(&format!(
                "pub fn map_{i:02}<T>(v: Vec<Option<Result<HashMap<String, T>, io::Error>>>) -> Option<Vec<T>> {{ let _ = v; None }}\n"
            ));
        }
        let mut tsx_raw = String::from(
            "import React from 'react';\nexport function App() {\n  return (<main className=\"flex\">\n",
        );
        for i in 0..160 {
            tsx_raw.push_str(&format!(
                "    <div key={{k_{i}}} onClick={{() => click({i})}}><Widget id={{{i}}} /></div>\n"
            ));
        }
        tsx_raw.push_str("  </main>);\n}\n");
        let prose = "Semantic tags like <main>, <nav>, and <div> organize HTML markup cleanly across accessible web pages.\n".repeat(120);

        for (label, payload) in [
            ("rust-generics", &rust_generics),
            ("tsx-raw", &tsx_raw),
            ("plain-prose", &prose),
        ] {
            assert!(payload.len() > 8192, "{label} too small");
            let req = json!({
                "model": "claude-opus-5-5",
                "messages": [
                    {"role": "assistant", "content": [{"type": "tool_use", "id": format!("t_{label}"), "name": "Bash", "input": {"command": "cat"}}]},
                    {"role": "user", "content": [{"type": "tool_result", "tool_use_id": format!("t_{label}"), "content": payload}]}
                ]
            });
            let res = compact_live_zone(
                &ws,
                &Body::parse(&serde_json::to_vec(&req).unwrap()).unwrap(),
                &live_options(),
                None,
            )
            .unwrap_or_else(|| panic!("{label} should still compact via floor/head-tail"));
            let out: Value = serde_json::from_slice(&res.body).unwrap();
            let text = out["messages"][1]["content"][0]["content"]
                .as_str()
                .unwrap();
            assert!(
                !text.starts_with("[html: compact DOM]"),
                "{label} was misclassified as HTML:\n{text}"
            );
        }
    }

    #[test]
    fn live_zone_compacts_search_listing_lint_and_tests_with_sticky_cache_and_exact_recall() {
        let (_dir, ws) = workspace();
        let sticky = Mutex::new(StickyCache::default());

        // 1. Multi-file ripgrep output (> 12 KB)
        let mut grep_raw = String::new();
        let files = [
            "crates/billing/src/invoice.rs",
            "crates/billing/src/ledger.rs",
            "crates/billing/src/checkout.rs",
            "crates/billing/src/settlement.rs",
            "crates/billing/src/retry.rs",
        ];
        for i in 0..115 {
            let file = files[i % files.len()];
            let line_no = 12 + (i / files.len()) * 6;
            grep_raw.push_str(&format!(
                "{file}:{line_no}:    let settled = apply_settlement_entry(ctx, account_id, invoice_id, amount_cents)?;\n"
            ));
        }
        assert!(grep_raw.len() > 11_000);

        // 2. `cargo test` output with 150 passing tests + 1 failure (> 9 KB)
        let mut cargo_test_raw = String::from(
            "    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.51s\n\
             \x20    Running unittests src/lib.rs (target/debug/deps/billing-9f0a1b2c)\n\n\
             running 151 tests\n",
        );
        for i in 0..150 {
            cargo_test_raw.push_str(&format!(
                "test billing::settlement::test_valid_case_{i:03} ... ok\n"
            ));
        }
        cargo_test_raw.push_str(
            "test billing::settlement::test_negative_refund ... FAILED\n\n\
             failures:\n\n\
             ---- billing::settlement::test_negative_refund stdout ----\n\
             thread 'billing::settlement::test_negative_refund' panicked at crates/billing/src/settlement.rs:88:9:\n\
             assertion `left == right` failed\n  \
               left: -500\n \
              right: 0\n\n\
             failures:\n    \
             billing::settlement::test_negative_refund\n\n\
             test result: FAILED. 150 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.25s\n",
        );
        assert!(cargo_test_raw.len() > 8_192);

        // 3. `find` listing (> 8.5 KB)
        let mut listing_raw = String::new();
        let dirs = [
            "crates/api/src/handlers",
            "crates/api/src/models",
            "crates/worker/src/jobs",
            "crates/worker/src/queues",
            "web/src/components/checkout",
            "docs/runbooks",
        ];
        for i in 0..180 {
            let dir = dirs[i % dirs.len()];
            let ext = if dir.starts_with("web/") {
                "tsx"
            } else if dir.starts_with("docs/") {
                "md"
            } else {
                "rs"
            };
            listing_raw.push_str(&format!("{dir}/settlement_component_{i:03}.{ext}\n"));
        }
        assert!(listing_raw.len() > 8_192);

        // 4. `cargo clippy` output with 45 repeated warnings + 1 error (> 11 KB)
        let mut clippy_raw =
            String::from("    Checking billing v0.1.0 (/workspace/crates/billing)\n");
        clippy_raw.push_str(
            "error[E0308]: mismatched types\n \
             --> src/ledger.rs:42:12\n  \
              |\n\
             42 |     return \"invalid\";\n  \
              |            ^^^^^^^^^ expected `i64`, found `&str`\n\n",
        );
        for i in 0..50 {
            clippy_raw.push_str(&format!(
                "warning: unneeded `return` statement\n \
                 --> src/handler_{:02}.rs:{}:5\n  \
                  |\n\
                 {} |     return total_cents;\n  \
                  |     ^^^^^^^^^^^^^^^^^^^\n  \
                  |\n  \
                  = note: `#[warn(clippy::needless_return)]` on by default\n\n",
                i % 6,
                10 + i * 4,
                10 + i * 4
            ));
        }
        clippy_raw.push_str(
            "warning: `billing` (lib) generated 50 warnings\n\
             error: could not compile `billing` (lib) due to 1 previous error; 50 warnings emitted\n",
        );
        assert!(clippy_raw.len() > 9_000);

        // Anthropic Turn 1: live compaction of grep + cargo test
        let t1_req = json!({
            "model": "claude-opus-5-5",
            "messages": [
                {"role": "user", "content": "Search and run tests."},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "tu_grep", "name": "Grep", "input": {"pattern": "apply_settlement_entry"}},
                    {"type": "tool_use", "id": "tu_test", "name": "Bash", "input": {"command": "cargo test"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "tu_grep", "content": grep_raw},
                    {"type": "tool_result", "tool_use_id": "tu_test", "content": cargo_test_raw}
                ]}
            ]
        });
        let t1_res = compact_live_zone(
            &ws,
            &Body::parse(&serde_json::to_vec(&t1_req).unwrap()).unwrap(),
            &live_options(),
            Some(&sticky),
        )
        .expect("Turn 1 must compact grep + cargo test");
        assert_eq!(t1_res.stats.results, 2);
        sticky.lock().unwrap().commit_all(t1_res.pending_sticky);

        let t1_out: Value = serde_json::from_slice(&t1_res.body).unwrap();
        let grep_compacted = t1_out["messages"][2]["content"][0]["content"]
            .as_str()
            .unwrap()
            .to_owned();
        let test_compacted = t1_out["messages"][2]["content"][1]["content"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(
            grep_compacted.starts_with("search: 115 matches in 5 files"),
            "{grep_compacted}"
        );
        assert!(!grep_compacted.contains("[stdout:"), "{grep_compacted}");
        assert!(
            test_compacted.contains("billing::settlement::test_negative_refund"),
            "{test_compacted}"
        );
        assert!(
            test_compacted.contains("150 passed; 1 failed"),
            "{test_compacted}"
        );
        assert!(!test_compacted.contains("[stdout:"), "{test_compacted}");

        // Anthropic Turn 2: StickyCache replays Turn 1 byte-for-byte + live compacts listing + clippy!
        let mut t2_req = t1_req.clone();
        t2_req["messages"].as_array_mut().unwrap().push(json!({
            "role": "assistant",
            "content": [
                {"type": "tool_use", "id": "tu_find", "name": "Glob", "input": {"pattern": "**/*"}},
                {"type": "tool_use", "id": "tu_clippy", "name": "Bash", "input": {"command": "cargo clippy"}}
            ]
        }));
        t2_req["messages"].as_array_mut().unwrap().push(json!({
            "role": "user",
            "content": [
                {"type": "tool_result", "tool_use_id": "tu_find", "content": listing_raw},
                {"type": "tool_result", "tool_use_id": "tu_clippy", "content": clippy_raw}
            ]
        }));
        let t2_res = compact_live_zone(
            &ws,
            &Body::parse(&serde_json::to_vec(&t2_req).unwrap()).unwrap(),
            &live_options(),
            Some(&sticky),
        )
        .expect("Turn 2 must replay sticky Turn 1 and compact listing + clippy");
        assert_eq!(t2_res.sticky_replayed, 2);
        assert_eq!(t2_res.stats.results, 2);
        let t2_out: Value = serde_json::from_slice(&t2_res.body).unwrap();
        assert_eq!(
            t2_out["messages"][2]["content"][0]["content"]
                .as_str()
                .unwrap(),
            grep_compacted,
            "Turn 2 must replay Turn 1 grep compaction byte-for-byte"
        );
        assert_eq!(
            t2_out["messages"][2]["content"][1]["content"]
                .as_str()
                .unwrap(),
            test_compacted,
            "Turn 2 must replay Turn 1 test compaction byte-for-byte"
        );
        let list_compacted = t2_out["messages"][4]["content"][0]["content"]
            .as_str()
            .unwrap()
            .to_owned();
        let lint_compacted = t2_out["messages"][4]["content"][1]["content"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(
            list_compacted.starts_with("listing: 180 entries in 6 directories"),
            "{list_compacted}"
        );
        assert!(
            lint_compacted.contains("error E0308 ×1"),
            "{lint_compacted}"
        );
        assert!(
            lint_compacted.contains("warning clippy::needless_return ×50"),
            "{lint_compacted}"
        );

        // OpenAI Chat + OpenAI Responses + Gemini StickyCache round-trip on grep & test outputs!
        let chat_t1 = json!({
            "model": "gpt-4o",
            "messages": [
                {"role": "assistant", "content": null, "tool_calls": [
                    {"id": "call_oai_grep", "type": "function", "function": {"name": "rg", "arguments": "{\"pattern\":\"apply\"}"}}
                ]},
                {"role": "tool", "tool_call_id": "call_oai_grep", "content": grep_raw}
            ]
        });
        let chat_res1 = compact_openai_chat_live_zone(
            &ws,
            &Body::parse(&serde_json::to_vec(&chat_t1).unwrap()).unwrap(),
            &live_options(),
            Some(&sticky),
        )
        .expect("OpenAI Chat grep compacted");
        sticky.lock().unwrap().commit_all(chat_res1.pending_sticky);
        let chat_out1: Value = serde_json::from_slice(&chat_res1.body).unwrap();
        let chat_grep = chat_out1["messages"][1]["content"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(chat_grep.starts_with("search: 115 matches in 5 files"));

        let mut chat_t2 = chat_t1.clone();
        chat_t2["messages"].as_array_mut().unwrap().push(json!({
            "role": "assistant",
            "content": "Checking tests next."
        }));
        chat_t2["messages"].as_array_mut().unwrap().push(json!({
            "role": "user",
            "content": "Proceed."
        }));
        let chat_res2 = compact_openai_chat_live_zone(
            &ws,
            &Body::parse(&serde_json::to_vec(&chat_t2).unwrap()).unwrap(),
            &live_options(),
            Some(&sticky),
        )
        .expect("OpenAI Chat Turn 2 sticky replay");
        assert_eq!(chat_res2.sticky_replayed, 1);
        let chat_out2: Value = serde_json::from_slice(&chat_res2.body).unwrap();
        assert_eq!(
            chat_out2["messages"][1]["content"].as_str().unwrap(),
            chat_grep
        );

        let gem_t1 = json!({
            "contents": [
                {"role": "model", "parts": [{"functionCall": {"id": "gem_1", "name": "run_shell", "args": {"command": "cargo test"}}}]},
                {"role": "function", "parts": [{"functionResponse": {"id": "gem_1", "name": "run_shell", "response": {"output": cargo_test_raw}}}]}
            ]
        });
        let gem_res1 = compact_gemini_live_zone(
            &ws,
            &Body::parse(&serde_json::to_vec(&gem_t1).unwrap()).unwrap(),
            &live_options(),
            Some(&sticky),
        )
        .expect("Gemini cargo test compacted");
        sticky.lock().unwrap().commit_all(gem_res1.pending_sticky);
        let gem_out1: Value = serde_json::from_slice(&gem_res1.body).unwrap();
        let gem_test =
            gem_out1["contents"][1]["parts"][0]["functionResponse"]["response"]["output"]
                .as_str()
                .unwrap()
                .to_owned();
        assert!(gem_test.contains("billing::settlement::test_negative_refund"));

        let mut gem_t2 = gem_t1.clone();
        gem_t2["contents"].as_array_mut().unwrap().push(json!({
            "role": "model",
            "parts": [{"text": "Investigating."}]
        }));
        let gem_res2 = compact_gemini_live_zone(
            &ws,
            &Body::parse(&serde_json::to_vec(&gem_t2).unwrap()).unwrap(),
            &live_options(),
            Some(&sticky),
        )
        .expect("Gemini Turn 2 sticky replay");
        assert_eq!(gem_res2.sticky_replayed, 1);
        let gem_out2: Value = serde_json::from_slice(&gem_res2.body).unwrap();
        assert_eq!(
            gem_out2["contents"][1]["parts"][0]["functionResponse"]["response"]["output"]
                .as_str()
                .unwrap(),
            gem_test
        );

        // Verify byte-for-byte recall for all four archived observations!
        for (label, compacted, expected) in [
            ("grep", &grep_compacted, &grep_raw),
            ("cargo_test", &test_compacted, &cargo_test_raw),
            ("listing", &list_compacted, &listing_raw),
            ("clippy", &lint_compacted, &clippy_raw),
        ] {
            let footer = compacted.lines().last().unwrap();
            let id = footer
                .strip_prefix("[justless recall ")
                .and_then(|s| s.split_once(" · compacted "))
                .unwrap_or_else(|| panic!("{label} missing recall footer:\n{compacted}"))
                .0;
            let archived = std::fs::read(ws.state.join(format!("observations/{id}.json"))).unwrap();
            let recovered: String = serde_json::from_slice(&archived).unwrap();
            assert_eq!(recovered, *expected, "{label} recall mismatch");
        }
    }

    #[test]
    fn looks_like_structured_logs_routes_standalone_clf_access_and_logfmt_fail_closed() {
        let (_dir, ws) = workspace();

        // 1. Standalone Nginx Combined HTTP access log (no ISO ts, no [LEVEL] prefix).
        let mut access_raw = String::new();
        for i in 1..=140 {
            let mm = (i / 60) % 60;
            let ss = i % 60;
            if i == 77 {
                access_raw.push_str(
                    "10.0.0.88 - alice [27/Dec/2026:10:01:17 +0000] \"POST /api/orders/4421 HTTP/1.1\" 502 552 \"-\" \"curl/8.7.1\"\n",
                );
            } else {
                access_raw.push_str(&format!(
                    "10.0.0.{} - - [27/Dec/2026:10:{mm:02}:{ss:02} +0000] \"GET /api/orders/{}?page={} HTTP/1.1\" 200 {} \"-\" \"Mozilla/5.0 (Macintosh)\"\n",
                    10 + (i % 50),
                    9000 + i,
                    (i % 5) + 1,
                    1200 + i * 3
                ));
            }
        }
        assert!(looks_like_structured_logs(&access_raw));

        // Live-zone compaction routes standalone access logs through `logview` and archives exact bytes.
        let req = json!({
            "model": "claude-opus-5-5",
            "max_tokens": 4096,
            "messages": [
                {"role": "user", "content": "Check nginx access logs."},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "toolu_nginx", "name": "Bash", "input": {"command": "docker logs nginx"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_nginx", "content": access_raw}
                ]}
            ]
        });
        let raw_bytes = serde_json::to_vec(&req).unwrap();
        let body = Body::parse(&raw_bytes).unwrap();
        let res = compact_live_zone(&ws, &body, &live_options(), None)
            .expect("standalone CLF access logs should live-compact via logview");
        let out: Value = serde_json::from_slice(&res.body).unwrap();
        let compacted = out["messages"][2]["content"][0]["content"]
            .as_str()
            .unwrap();
        assert!(compacted.contains("Errors & warnings:"), "{compacted}");
        assert!(
            compacted.contains("POST /api/orders/4421 HTTP/1.1\" 502"),
            "{compacted}"
        );
        assert!(
            compacted.contains("×139 <ip> GET /api/orders/<id>?<q> 200"),
            "{compacted}"
        );
        assert!(compacted.contains("[L77]"), "{compacted}");
        assert!(!compacted.contains("[stdout:"), "{compacted}");
        assert!(
            res.stats.saved_bytes * 100 >= res.stats.bytes_before * 75,
            "expected >= 75% savings on access logs: before={} after={}",
            res.stats.bytes_before,
            res.stats.bytes_after
        );

        let footer = compacted.lines().last().unwrap();
        let id = footer
            .strip_prefix("[justless recall ")
            .and_then(|s| s.split_once(" · compacted "))
            .expect("recall footer")
            .0;
        let archived = std::fs::read(ws.state.join(format!("observations/{id}.json"))).unwrap();
        let recovered: String = serde_json::from_slice(&archived).unwrap();
        assert_eq!(recovered, access_raw);

        // 2. Prometheus/Go-kit `ts=... msg=...` logfmt without `level=` is also recognized.
        let mut logfmt_no_lvl = String::new();
        for i in 1..=12 {
            logfmt_no_lvl.push_str(&format!(
                "ts=2026-12-27T10:00:{i:02}Z caller=main.go:42 msg=\"scrape ok\" target=10.0.0.{i}\n"
            ));
        }
        assert!(looks_like_structured_logs(&logfmt_no_lvl));

        // 3. Fail-closed negative checks: code assignments, prose with quotes, env dumps.
        let code_lines = (1..=16)
            .map(|i| format!("let x_{i} = {i}; level = {i}; // status = \"GET /api/{i}\" 200\n"))
            .collect::<String>();
        assert!(!looks_like_structured_logs(&code_lines));

        let prose_lines = (1..=16)
            .map(|i| format!("User {i} quoted [some note] \"GET /api/orders/{i} HTTP/1.1\" 200 times in docs.\n"))
            .collect::<String>();
        assert!(!looks_like_structured_logs(&prose_lines));
    }

    fn large_bazel_build() -> String {
        let mut s = String::from(
            "load(\"@rules_rust//rust:defs.bzl\", \"rust_binary\", \"rust_library\", \"rust_test\")\n\
             load(\"//tools/bazel:lint.bzl\", \"lint_target\")\n\n\
             package(default_visibility = [\"//visibility:public\"])\n\n",
        );
        for i in 0..55 {
            s.push_str(&format!(
                "rust_library(\n\
                 \x20   name = \"billing_module_{i:02}\",\n\
                 \x20   srcs = [\n\
                 \x20       \"src/module_{i:02}.rs\",\n\
                 \x20       \"src/module_{i:02}_helpers.rs\",\n\
                 \x20   ],\n\
                 \x20   deps = [\n\
                 \x20       \"//crates/core:ledger\",\n\
                 \x20       \"//crates/proto:billing_proto\",\n\
                 \x20   ],\n\
                 )\n\n"
            ));
        }
        s
    }

    fn large_cmake_lists() -> String {
        let mut s = String::from(
            "cmake_minimum_required(VERSION 3.24)\n\
             project(BillingEngine LANGUAGES CXX)\n\
             set(CMAKE_CXX_STANDARD 20)\n\n",
        );
        for i in 0..55 {
            s.push_str(&format!(
                "add_library(billing_stage_{i:02} STATIC\n\
                 \x20   src/stage_{i:02}.cc\n\
                 \x20   src/stage_{i:02}_validator.cc\n\
                 )\n\
                 target_include_directories(billing_stage_{i:02} PUBLIC include)\n\
                 target_link_libraries(billing_stage_{i:02} PRIVATE absl::strings fmt::fmt)\n\n"
            ));
        }
        s
    }

    fn large_mdx_guide() -> String {
        let mut s = String::from(
            "---\n\
             title: Billing Engine Guide\n\
             sidebar_position: 2\n\
             ---\n\n\
             import { Callout } from '@components/Callout';\n\
             import { Tabs, TabItem } from '@components/Tabs';\n\n\
             # Billing Architecture Guide\n\n\
             <Callout type=\"info\">\n\
             Read this guide before deploying settlement workers.\n\
             </Callout>\n\n",
        );
        for i in 0..55 {
            s.push_str(&format!(
                "## Stage {i:02}: Settlement Pipeline\n\n\
                 Stage {i:02} validates idempotency keys, computes ledger entries, and reconciles\n\
                 multi-currency rounding adjustments across tenant accounts.\n\n\
                 <Callout type=\"note\">\n\
                 Ensure replica lag stays below 250ms before running stage {i:02}.\n\
                 </Callout>\n\n"
            ));
        }
        s
    }

    fn large_proto_schema() -> String {
        let mut s = String::from(
            "syntax = \"proto3\";\n\
             package acme.billing.v1;\n\n\
             service BillingService {\n\
             \x20 rpc CreateInvoice(CreateInvoiceRequest) returns (CreateInvoiceResponse);\n\
             \x20 rpc FinalizeInvoice(FinalizeInvoiceRequest) returns (FinalizeInvoiceResponse);\n\
             }\n\n",
        );
        for i in 0..55 {
            s.push_str(&format!(
                "message LedgerEntry_{i:02} {{\n\
                 \x20 string entry_id = 1;\n\
                 \x20 string account_id = 2;\n\
                 \x20 int64 amount_cents = 3;\n\
                 \x20 string currency_code = 4;\n\
                 \x20 int64 created_at_unix_ms = 5;\n\
                 \x20 map<string, string> metadata = 6;\n\
                 }}\n\n"
            ));
        }
        s
    }

    fn large_json5_config() -> String {
        let mut s = String::from(
            "{\n\
             \x20 // Production billing worker settings\n\
             \x20 service: {\n\
             \x20   name: 'billing-worker',\n\
             \x20   region: 'us-east-1',\n\
             \x20 },\n",
        );
        for i in 0..55 {
            s.push_str(&format!(
                "\x20 /* Shard {i:02} pipeline configuration */\n\
                 \x20 shard_{i:02}: {{\n\
                 \x20   concurrency: {},\n\
                 \x20   queueName: 'billing-shard-{i:02}',\n\
                 \x20   retryBackoffMs: {},\n\
                 \x20   deadLetterTopic: 'billing-dlq-{i:02}',\n\
                 \x20   batchLimit: 500,\n\
                 \x20 }},\n",
                4 + (i % 8),
                250 + i * 50,
            ));
        }
        s.push_str("}\n");
        s
    }

    #[test]
    fn outlines_wave20_build_schema_mdx_and_json5_with_gutters_recall_sticky_and_env_guard() {
        // 1. Verify full path parity for all safe structured formats & `.env*` security exclusion.
        for supported in [
            "BUILD",
            "services/BUILD.bazel",
            "WORKSPACE",
            "WORKSPACE.bazel",
            "MODULE.bazel",
            "BUCK",
            "tools/defs.bzl",
            "CMakeLists.txt",
            "cmake/FindBilling.cmake",
            "docs/guide.mdx",
            "config/app.json5",
            "ios/Info.plist",
            "assets/diagram.svg",
            "proto/schema.proto",
            "api/schema.graphql",
            "api/queries.gql",
            "prisma/schema.prisma",
            "infra/main.tf",
            "infra/main.tofu",
            "infra/terragrunt.hcl",
            "flake.nix",
            "Dockerfile",
            "Containerfile",
            "Makefile",
            "Justfile",
            "Caddyfile",
            "deploy/prod.caddyfile",
            "nginx.conf",
            "haproxy.cfg",
            "notebooks/analysis.ipynb",
            "web/App.vue",
            "web/Widget.svelte",
            "web/Page.astro",
        ] {
            assert!(
                is_outline_supported_path(supported),
                "expected outline support for {supported}"
            );
        }
        for excluded in [
            ".env",
            "deploy/.env.local",
            "deploy/.env.production",
            "config/prod.env",
            "config/.env.yaml",
            "config/.env.toml",
            "config/.env.json5",
            "config/.env.sh",
            "infra/prod.tfvars",
            "infra/secrets.auto.tfvars",
            "infra/prod.tfvars.json",
            "terraform.tfstate",
            "terraform.tfstate.backup",
            "public/index.html",
            "data/payload.json",
        ] {
            assert!(
                !is_outline_supported_path(excluded),
                "must NOT outline excluded path {excluded}"
            );
        }

        // 2. Live-zone outlining of BUILD.bazel, CMakeLists.txt, guide.mdx, schema.proto, config.json5
        //    with gutter stripping, line-offset shifting, exact recall, and StickyCache Turn 2 replay.
        let (_dir, ws) = workspace();
        let sticky = Mutex::new(StickyCache::default());

        let bazel = add_gutter(&large_bazel_build(), 40, "arrow");
        let cmake = add_gutter(&large_cmake_lists(), 10, "pipe");
        let mdx = add_gutter(&large_mdx_guide(), 1, "colon");
        let proto = add_gutter(&large_proto_schema(), 25, "tab");
        let json5 = large_json5_config();
        assert!(
            bazel.len() > 8_192
                && cmake.len() > 8_192
                && mdx.len() > 8_192
                && proto.len() > 8_192
                && json5.len() > 8_192
        );

        let cases = [
            (
                "tu_bazel",
                "services/BUILD.bazel",
                bazel,
                "[outline: services/BUILD.bazel · L40-L",
                "billing_module_00",
            ),
            (
                "tu_cmake",
                "CMakeLists.txt",
                cmake,
                "[outline: CMakeLists.txt · L10-L",
                "billing_stage_00",
            ),
            (
                "tu_mdx",
                "docs/guide.mdx",
                mdx,
                "[outline: docs/guide.mdx · ",
                "h1 Billing Architecture Guide",
            ),
            (
                "tu_proto",
                "proto/schema.proto",
                proto,
                "[outline: proto/schema.proto · L25-L",
                "BillingService",
            ),
            (
                "tu_json5",
                "config/config.json5",
                json5,
                "[outline: config/config.json5 · ",
                "shard_00",
            ),
        ];

        let tool_uses: Vec<Value> = cases
            .iter()
            .map(|(id, path, _, _, _)| {
                json!({"type": "tool_use", "id": id, "name": "Read", "input": {"file_path": path}})
            })
            .collect();
        let tool_results: Vec<Value> = cases
            .iter()
            .map(|(id, _, content, _, _)| {
                json!({"type": "tool_result", "tool_use_id": id, "content": content})
            })
            .collect();

        let t1_req = json!({
            "model": "claude-opus-5-5",
            "messages": [
                {"role": "assistant", "content": tool_uses},
                {"role": "user", "content": tool_results}
            ]
        });
        let r1 = compact_live_zone(
            &ws,
            &Body::parse(&serde_json::to_vec(&t1_req).unwrap()).unwrap(),
            &live_options(),
            Some(&sticky),
        )
        .expect("all five Wave 20/IDL/JSON5 formats should outline");
        assert_eq!(r1.stats.results, 5);

        let out1: Value = serde_json::from_slice(&r1.body).unwrap();
        let mut t1_outlines = Vec::new();
        for (idx, (_, path, orig, expected_prefix, expected_symbol)) in cases.iter().enumerate() {
            let compacted = out1["messages"][1]["content"][idx]["content"]
                .as_str()
                .unwrap()
                .to_owned();
            assert!(
                compacted.starts_with(expected_prefix),
                "{path} outline header mismatch:\n{compacted}"
            );
            assert!(
                compacted.contains(expected_symbol),
                "{path} missing symbol `{expected_symbol}`:\n{compacted}"
            );
            assert!(
                compacted.contains(" --from A --to B · compacted "),
                "{path} missing range recall hint:\n{compacted}"
            );
            // Exact byte-for-byte archive recall (including original line-number gutters!).
            let footer = compacted.lines().last().unwrap();
            let id = footer
                .strip_prefix("[justless recall ")
                .and_then(|s| s.split_once(" --from A --to B · compacted "))
                .unwrap_or_else(|| panic!("{path} missing recall footer:\n{compacted}"))
                .0;
            let archived = std::fs::read(ws.state.join(format!("observations/{id}.json"))).unwrap();
            let recovered: String = serde_json::from_slice(&archived).unwrap();
            assert_eq!(&recovered, orig, "{path} archive recall mismatch");
            t1_outlines.push(compacted);
        }

        // Commit Turn 1 -> Turn 2 replays all 5 outlines verbatim via StickyCache AND
        // verifies a `.env` read passes through untouched (NEVER outlined, NEVER cached
        // in `StickyCache`, parity with `integrations/opencode.js`)!
        sticky.lock().unwrap().commit_all(r1.pending_sticky);

        let fake_gh = format!("{}{}Q9mK2wP7xR4vL8nT3yJ6cF5bH0dZ1gS8qW2e", "gh", "p_");
        let fake_vault = format!("{}{}CAESIJ9kLmNpQrStUvW8xY2z4B6cD0fG3hJ5", "hv", "s.");
        let mut env_raw = format!("GITHUB_TOKEN={fake_gh}\nVAULT_TOKEN={fake_vault}\n");
        for i in 0..220 {
            env_raw.push_str(&format!(
                "SERVICE_FEATURE_FLAG_{i:03}=enabled_for_cluster_us_east_{i:03}\n"
            ));
        }
        assert!(env_raw.len() > 8_192);

        let mut t2_req = t1_req.clone();
        t2_req["messages"].as_array_mut().unwrap().push(json!({
            "role": "assistant",
            "content": [{"type": "tool_use", "id": "tu_env", "name": "Read", "input": {"file_path": "deploy/.env.production"}}]
        }));
        t2_req["messages"].as_array_mut().unwrap().push(json!({
            "role": "user",
            "content": [{"type": "tool_result", "tool_use_id": "tu_env", "content": env_raw}]
        }));
        let r2 = compact_live_zone(
            &ws,
            &Body::parse(&serde_json::to_vec(&t2_req).unwrap()).unwrap(),
            &live_options(),
            Some(&sticky),
        )
        .expect("Turn 2 should replay all 5 sticky outlines while passing .env through untouched");
        assert_eq!(r2.sticky_replayed, 5);
        assert_eq!(r2.stats.results, 0);
        assert!(
            r2.pending_sticky.is_empty(),
            ".env must never be value-cached in StickyCache"
        );

        let out2: Value = serde_json::from_slice(&r2.body).unwrap();
        for (idx, expected) in t1_outlines.iter().enumerate() {
            assert_eq!(
                out2["messages"][1]["content"][idx]["content"]
                    .as_str()
                    .unwrap(),
                expected,
                "Turn 2 sticky replay mismatch at index {idx}"
            );
        }
        let env_out = out2["messages"][3]["content"][0]["content"]
            .as_str()
            .unwrap();
        assert_eq!(
            env_out, env_raw,
            ".env must pass through untouched without outlining or caching"
        );
    }

    fn large_cargo_tree() -> String {
        let mut out = String::from("billing-api v0.4.2 (/workspace/billing-api)\n");
        for i in 0..18 {
            let syn_ver = if i % 6 == 0 { "v1.0.109" } else { "v2.0.87" };
            out.push_str(&format!(
                "├── billing-crate-{i:02} v1.{i}.0\n\
                 │   ├── serde v1.0.215\n\
                 │   │   └── serde_derive v1.0.215 (proc-macro)\n\
                 │   │       ├── proc-macro2 v1.0.89\n\
                 │   │       │   └── unicode-ident v1.0.13\n\
                 │   │       ├── quote v1.0.37\n\
                 │   │       │   └── proc-macro2 v1.0.89 (*)\n\
                 │   │       └── syn {syn_ver}\n\
                 │   │           ├── proc-macro2 v1.0.89 (*)\n\
                 │   │           ├── quote v1.0.37 (*)\n\
                 │   │           └── unicode-ident v1.0.13 (*)\n\
                 │   └── tokio v1.40.0\n\
                 │       ├── bytes v1.7.2\n\
                 │       ├── mio v1.0.2\n\
                 │       │   └── libc v0.2.159\n\
                 │       └── pin-project-lite v0.2.14\n"
            ));
        }
        out.push_str(
            "[dev-dependencies]\n\
             └── tempfile v3.13.0\n\
             \x20   ├── cfg-if v1.0.0\n\
             \x20   └── fastrand v2.1.1\n",
        );
        out
    }

    fn large_npm_ls() -> String {
        let mut out = String::from("web-console@1.2.0 /workspace/web-console\n");
        out.push_str("├── UNMET PEER DEPENDENCY react@^18.0.0\n");
        for i in 0..32 {
            out.push_str(&format!(
                "├─┬ @acme/feature-{i:02}@2.{i}.0\n\
                 │ ├─┬ express@4.21.1\n\
                 │ │ ├─┬ body-parser@1.20.3\n\
                 │ │ │ ├── bytes@3.1.2\n\
                 │ │ │ ├── debug@2.6.9\n\
                 │ │ │ │ └── ms@2.0.0\n\
                 │ │ │ └── raw-body@2.5.2\n\
                 │ │ ├── cookie@0.7.1\n\
                 │ │ └── debug@2.6.9 deduped\n\
                 │ └── semver@7.6.3\n"
            ));
        }
        out.push_str("└── lodash@4.17.21 deduped\n");
        out
    }

    #[test]
    fn gemini_fifo_keyed_pairing_thought_safety_env_guard_and_structured_object_sticky_replay() {
        let (_dir, ws) = workspace();
        let sticky = Mutex::new(StickyCache::default());
        let rs = large_rust_source();
        let py = large_python_source();
        let cargo_tree = large_cargo_tree();
        assert!(rs.len() > 8_192 && py.len() > 8_192 && cargo_tree.len() > 8_192);

        // 1. Unkeyed FIFO pairing across mixed tool names returned in DIFFERENT global order,
        //    including `"file"` arg key + two unkeyed `run_shell` calls where #0 is `justless recall`
        //    (skipped!) and #1 is `cargo tree` (compacted via deptree!).
        let t1_req = json!({
            "systemInstruction": {"parts": [{"text": "You are Gemini."}]},
            "contents": [
                {"role": "user", "parts": [{"text": "Inspect billing and dependencies."}]},
                {"role": "model", "parts": [
                    {"thought": true, "text": "Plan: recall old obs, check cargo tree, read two files."},
                    {"thoughtSignature": "sig_t1_001", "functionCall": {"name": "run_shell", "args": {"command": "justless recall deadbeef"}}},
                    {"functionCall": {"name": "run_shell", "args": {"command": "cargo tree"}}},
                    {"functionCall": {"name": "read_file", "args": {"file": "src/billing.rs"}}},
                    {"functionCall": {"name": "read_file", "args": {"file_path": "src/reconcile.py"}}}
                ]},
                // Intentionally omit `role` (defaults to `"user"` in Gemini) AND reorder tool names
                // while keeping per-name FIFO order (`read_file` #0 -> billing.rs, `read_file` #1 -> reconcile.py).
                {"parts": [
                    {"functionResponse": {"id": "", "name": "read_file", "response": {"content": rs}}},
                    {"functionResponse": {"name": "read_file", "response": {"content": py}}},
                    {"functionResponse": {"name": "run_shell", "response": {"output": cargo_tree}}},
                    {"functionResponse": {"name": "run_shell", "response": {"output": cargo_tree}}}
                ]}
            ]
        });
        let t1_bytes = serde_json::to_vec(&t1_req).unwrap();
        let r1 = compact_gemini_live_zone(
            &ws,
            &Body::parse(&t1_bytes).unwrap(),
            &live_options(),
            Some(&sticky),
        )
        .expect("Turn 1 should compact reads + non-retrieval cargo tree");
        // 3 compacted: read_file #0, read_file #1, run_shell #1; run_shell #0 (justless recall) skipped!
        assert_eq!(r1.stats.results, 3);
        let out1: Value = serde_json::from_slice(&r1.body).unwrap();
        // `thought` and `thoughtSignature` parts are 100% untouched!
        assert_eq!(out1["contents"][1], t1_req["contents"][1]);

        let out_rs = out1["contents"][2]["parts"][0]["functionResponse"]["response"]["content"]
            .as_str()
            .unwrap()
            .to_owned();
        let out_py = out1["contents"][2]["parts"][1]["functionResponse"]["response"]["content"]
            .as_str()
            .unwrap()
            .to_owned();
        let out_recall_skipped =
            out1["contents"][2]["parts"][2]["functionResponse"]["response"]["output"]
                .as_str()
                .unwrap();
        let out_tree = out1["contents"][2]["parts"][3]["functionResponse"]["response"]["output"]
            .as_str()
            .unwrap()
            .to_owned();

        assert!(
            out_rs.starts_with("[outline: src/billing.rs · "),
            "{out_rs}"
        );
        assert!(
            out_py.starts_with("[outline: src/reconcile.py · "),
            "{out_py}"
        );
        assert_eq!(
            out_recall_skipped, cargo_tree,
            "FIFO #0 run_shell (justless recall) must stay untouched"
        );
        assert!(
            out_tree.starts_with("cargo tree: billing-api v0.4.2"),
            "FIFO #1 run_shell should compact via deptree:\n{out_tree}"
        );
        assert!(!out_tree.contains("[stdout:"), "{out_tree}");

        // Commit Turn 1 sticky entries.
        sticky.lock().unwrap().commit_all(r1.pending_sticky);

        // 2. Turn 2: keyed `id` pairing (out of order!), `.env` secret redaction & outline guard,
        //    inlineData protection, AND structured non-string JSON object `functionResponse.response`!
        let fake_gh = format!("{}{}Q9mK2wP7xR4vL8nT3yJ6cF5bH0dZ1gS8qW2e", "gh", "p_");
        let fake_vault = format!("{}{}CAESIJ9kLmNpQrStUvW8xY2z4B6cD0fG3hJ5", "hv", "s.");
        let mut env_raw = format!("GITHUB_TOKEN={fake_gh}\nVAULT_TOKEN={fake_vault}\n");
        for i in 0..220 {
            env_raw.push_str(&format!(
                "SERVICE_FEATURE_FLAG_{i:03}=enabled_for_cluster_us_east_{i:03}\n"
            ));
        }
        let structured_items: Vec<Value> = (0..180)
            .map(|i| {
                json!({
                    "id": i,
                    "service": "billing-api",
                    "region": "us-east-1",
                    "status": if i == 42 { "degraded" } else { "healthy" },
                    "latency_ms": 15 + (i % 40)
                })
            })
            .collect();
        let structured_resp = json!({
            "service": "billing-api",
            "total": 180,
            "items": structured_items
        });
        let inline_blob = "iVBORw0KGgoAAAANSUhEUg".repeat(600);

        let mut t2_req = t1_req.clone();
        t2_req["contents"].as_array_mut().unwrap().push(json!({
            "role": "model",
            "parts": [
                {"thought": true, "text": "Checking .env, structured orders, and screenshot."},
                {"thoughtSignature": "sig_t2_002", "functionCall": {"id": "gem_env", "name": "read_file", "args": {"file": "deploy/.env.production"}}},
                {"functionCall": {"id": "gem_struct", "name": "list_orders", "args": {"limit": 180}}},
                {"functionCall": {"id": "gem_img", "name": "capture_screen", "args": {}}}
            ]
        }));
        t2_req["contents"].as_array_mut().unwrap().push(json!({
            "role": "user",
            "parts": [
                // Out of order relative to functionCalls!
                {"functionResponse": {"id": "gem_struct", "name": "list_orders", "response": structured_resp}},
                {"functionResponse": {"id": "gem_env", "name": "read_file", "response": {"content": env_raw}}},
                {"functionResponse": {"id": "gem_img", "name": "capture_screen", "response": {"mimeType": "image/png", "data": inline_blob, "inlineData": {"mimeType": "image/png", "data": inline_blob}}}}
            ]
        }));
        let t2_bytes = serde_json::to_vec(&t2_req).unwrap();
        let r2 = compact_gemini_live_zone(
            &ws,
            &Body::parse(&t2_bytes).unwrap(),
            &live_options(),
            Some(&sticky),
        )
        .expect("Turn 2 should replay Turn 1 sticky entries and compact structured object");
        assert_eq!(r2.sticky_replayed, 3);
        // Only the structured JSON object compacts; `.env` passes through untouched (never cached)!
        assert_eq!(r2.stats.results, 1);
        assert_eq!(r2.pending_sticky.len(), 1);
        let out2: Value = serde_json::from_slice(&r2.body).unwrap();

        // Turn 1 replayed 100% byte-identically!
        assert_eq!(
            out2["contents"][2]["parts"][0]["functionResponse"]["response"]["content"],
            out_rs
        );
        assert_eq!(
            out2["contents"][2]["parts"][1]["functionResponse"]["response"]["content"],
            out_py
        );
        assert_eq!(
            out2["contents"][2]["parts"][3]["functionResponse"]["response"]["output"],
            out_tree
        );
        // Turn 2 thought & thoughtSignature parts untouched!
        assert_eq!(out2["contents"][3], t2_req["contents"][3]);

        // Structured JSON object response stayed a JSON object `{"output": "..."}`!
        let struct_obj = &out2["contents"][4]["parts"][0]["functionResponse"]["response"];
        assert!(
            struct_obj.is_object(),
            "Gemini functionResponse.response MUST remain a JSON object: {struct_obj}"
        );
        let struct_out = struct_obj["output"].as_str().unwrap().to_owned();
        assert!(struct_out.contains("degraded"), "{struct_out}");
        let struct_id = struct_out
            .lines()
            .last()
            .unwrap()
            .strip_prefix("[justless recall ")
            .and_then(|s| s.split_once(" · compacted "))
            .expect("structured recall footer")
            .0;
        let archived_struct: Value = serde_json::from_slice(
            &std::fs::read(ws.state.join(format!("observations/{struct_id}.json"))).unwrap(),
        )
        .unwrap();
        assert_eq!(
            archived_struct, structured_resp,
            "structured JSON object recall must reproduce exact original object"
        );

        // `.env` passed through untouched (NEVER outlined, NEVER cached in StickyCache)!
        let env_out = out2["contents"][4]["parts"][1]["functionResponse"]["response"]["content"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            env_out, env_raw,
            ".env must pass through untouched without outlining or caching"
        );

        // Binary `mimeType: "image/png"` + `inlineData` stayed 100% untouched!
        assert_eq!(
            out2["contents"][4]["parts"][2],
            t2_req["contents"][4]["parts"][2]
        );

        // 3. Commit Turn 2 -> Turn 3 replays Turn 1 (3) + Turn 2 structured object (1) verbatim,
        //    while `.env` stays untouched (zero StickyCache entry, zero prefix drift)!
        sticky.lock().unwrap().commit_all(r2.pending_sticky);
        let mut t3_req = t2_req.clone();
        t3_req["contents"].as_array_mut().unwrap().push(json!({
            "role": "model",
            "parts": [{"text": "All clear."}]
        }));
        t3_req["contents"].as_array_mut().unwrap().push(json!({
            "role": "user",
            "parts": [{"text": "Next step?"}]
        }));
        let r3 = compact_gemini_live_zone(
            &ws,
            &Body::parse(&serde_json::to_vec(&t3_req).unwrap()).unwrap(),
            &live_options(),
            Some(&sticky),
        )
        .expect("Turn 3 must replay all 4 non-secret sticky Gemini results");
        assert_eq!(r3.sticky_replayed, 4);
        assert_eq!(r3.stats.results, 0);
        let out3: Value = serde_json::from_slice(&r3.body).unwrap();
        assert_eq!(
            out3["contents"][4]["parts"][0]["functionResponse"]["response"],
            out2["contents"][4]["parts"][0]["functionResponse"]["response"]
        );
        assert_eq!(
            out3["contents"][4]["parts"][1]["functionResponse"]["response"]["content"],
            env_raw
        );
    }

    #[test]
    fn compact_payload_compacts_deptree_with_recall_and_fails_closed_on_prose_and_code() {
        let (_dir, ws) = workspace();
        let cargo = large_cargo_tree();
        let npm = large_npm_ls();
        assert!(cargo.len() > 8_192 && npm.len() > 8_192);

        // 1. Live-zone compaction of `cargo tree` and `npm ls` with exact archive recall.
        let req = json!({
            "model": "claude-opus-5-5",
            "messages": [
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "tu_cargo_tree", "name": "Bash", "input": {"command": "cargo tree"}},
                    {"type": "tool_use", "id": "tu_npm_ls", "name": "Bash", "input": {"command": "./scripts/show-deps.sh"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "tu_cargo_tree", "content": cargo},
                    {"type": "tool_result", "tool_use_id": "tu_npm_ls", "content": npm}
                ]}
            ]
        });
        let res = compact_live_zone(
            &ws,
            &Body::parse(&serde_json::to_vec(&req).unwrap()).unwrap(),
            &live_options(),
            None,
        )
        .expect("cargo tree and npm ls should compact via deptree");
        assert_eq!(res.stats.results, 2);
        let out: Value = serde_json::from_slice(&res.body).unwrap();
        let cargo_out = out["messages"][1]["content"][0]["content"]
            .as_str()
            .unwrap();
        let npm_out = out["messages"][1]["content"][1]["content"]
            .as_str()
            .unwrap();

        assert!(
            cargo_out.starts_with("cargo tree: billing-api v0.4.2"),
            "{cargo_out}"
        );
        assert!(cargo_out.contains("syn (v1.0.109"), "{cargo_out}");
        assert!(!cargo_out.contains("[stdout:"), "{cargo_out}");
        assert!(
            npm_out.starts_with("npm ls: web-console@1.2.0"),
            "{npm_out}"
        );
        assert!(npm_out.contains("UNMET PEER DEPENDENCY"), "{npm_out}");
        assert!(!npm_out.contains("[stdout:"), "{npm_out}");

        for (label, compacted, orig) in [("cargo", cargo_out, &cargo), ("npm", npm_out, &npm)] {
            let id = compacted
                .lines()
                .last()
                .unwrap()
                .strip_prefix("[justless recall ")
                .and_then(|s| s.split_once(" · compacted "))
                .expect("recall footer")
                .0;
            let archived = std::fs::read(ws.state.join(format!("observations/{id}.json"))).unwrap();
            let recovered: String = serde_json::from_slice(&archived).unwrap();
            assert_eq!(&recovered, orig, "{label} recall mismatch");
        }

        // 2. Fail-closed negative check: ordinary prose and source code never trigger deptree!
        let prose =
            "We inspected cargo tree output in CI and reviewed serde v1.0.215 dependencies.\n\
                     Engineering note: keep dependency trees shallow and avoid duplicate crates.\n"
                .repeat(90);
        let prose_compacted = compact_payload(&prose, 2000, &ws.root, None, None)
            .expect("prose still compacts via head/tail fallback");
        assert!(
            !prose_compacted.body.starts_with("cargo tree:")
                && !prose_compacted.body.starts_with("npm ls:"),
            "prose must not be classified as deptree:\n{}",
            prose_compacted.body
        );
        let code = large_rust_source();
        let code_compacted = compact_payload(&code, 2000, &ws.root, None, None)
            .expect("code compacts via head/tail fallback without file_hint");
        assert!(
            !code_compacted.body.starts_with("cargo tree:"),
            "Rust source must not be classified as deptree:\n{}",
            code_compacted.body
        );
    }

    fn large_justfile() -> String {
        let mut out = String::from(
            "set shell := [\"bash\", \"-euo\", \"pipefail\", \"-c\"]\n\
             set dotenv-load\n\n\
             default_env := \"staging\"\n\n",
        );
        for i in 0..32 {
            out.push_str(&format!(
                "# Run billing pipeline stage {i:02}\n\
                 [group('pipeline')]\n\
                 deploy_stage_{i:02} target=default_env:\n\
                 \x20   @echo \"Deploying billing stage {i:02} to {{{{target}}}}\"\n\
                 \x20   cargo build --release --package billing-worker-{i:02}\n\
                 \x20   ./scripts/verify_rollout.sh --stage {i:02} --env {{{{target}}}}\n\
                 \x20   ./scripts/publish_metrics.sh --stage {i:02} --status ok\n\n"
            ));
        }
        out
    }

    fn large_nginx_conf() -> String {
        let mut out = String::from(
            "worker_processes auto;\n\
             events {\n\
             \x20   worker_connections 4096;\n\
             }\n\n\
             http {\n\
             \x20   upstream billing_backend {\n\
             \x20       server 10.0.1.10:8080 weight=5;\n\
             \x20       server 10.0.1.11:8080 weight=5;\n\
             \x20       keepalive 64;\n\
             \x20   }\n\n\
             \x20   server {\n\
             \x20       listen 443 ssl http2;\n\
             \x20       server_name api.billing.example.com;\n\n",
        );
        for i in 0..34 {
            out.push_str(&format!(
                "        location /v1/service-{i:02}/ {{\n\
                 \x20           proxy_pass http://billing_backend;\n\
                 \x20           proxy_set_header Host $host;\n\
                 \x20           proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;\n\
                 \x20           proxy_read_timeout 30s;\n\
                 \x20           proxy_connect_timeout 5s;\n\
                 \x20       }}\n\n"
            ));
        }
        out.push_str("    }\n}\n");
        out
    }

    fn large_gitlab_ci() -> String {
        let mut out = String::from(
            "stages:\n\
             \x20 - lint\n\
             \x20 - test\n\
             \x20 - deploy\n\n\
             variables:\n\
             \x20 CARGO_TERM_COLOR: \"always\"\n\
             \x20 RUST_BACKTRACE: \"1\"\n\n\
             .rust_template:\n\
             \x20 image: rust:1.91-bookworm\n\
             \x20 cache:\n\
             \x20   key: $CI_COMMIT_REF_SLUG\n\
             \x20   paths:\n\
             \x20     - target/\n\n",
        );
        for i in 0..32 {
            out.push_str(&format!(
                "verify_service_{i:02}:\n\
                 \x20 extends: .rust_template\n\
                 \x20 stage: test\n\
                 \x20 script:\n\
                 \x20   - cargo clippy --locked -p billing-service-{i:02} -- -D warnings\n\
                 \x20   - cargo test --locked -p billing-service-{i:02} -- --nocapture\n\
                 \x20 artifacts:\n\
                 \x20   when: on_failure\n\
                 \x20   expire_in: 3 days\n\n"
            ));
        }
        out
    }

    fn large_openapi_yaml() -> String {
        let mut out = String::from(
            "openapi: 3.1.0\n\
             info:\n\
             \x20 title: Billing Settlement API\n\
             \x20 version: 2.4.0\n\
             paths:\n",
        );
        for i in 0..30 {
            out.push_str(&format!(
                "  /v1/ledgers/{i:02}:\n\
                 \x20   get:\n\
                 \x20     operationId: getLedger{i:02}\n\
                 \x20     summary: Fetch billing ledger shard {i:02}\n\
                 \x20     responses:\n\
                 \x20       '200':\n\
                 \x20         description: Ledger shard payload for partition {i:02}\n\
                 \x20   post:\n\
                 \x20     operationId: reconcileLedger{i:02}\n\
                 \x20     summary: Reconcile billing ledger shard {i:02}\n\
                 \x20     responses:\n\
                 \x20       '202':\n\
                 \x20         description: Reconciliation job queued for partition {i:02}\n"
            ));
        }
        out.push_str(
            "components:\n\
             \x20 schemas:\n\
             \x20   LedgerEntry:\n\
             \x20     type: object\n\
             \x20     properties:\n\
             \x20       id:\n\
             \x20         type: string\n",
        );
        out
    }

    fn large_openapi_json() -> String {
        let mut paths = serde_json::Map::new();
        for i in 0..36 {
            paths.insert(
                format!("/v1/invoices/{i:02}"),
                json!({
                    "get": {
                        "operationId": format!("listInvoices{i:02}"),
                        "summary": format!("List invoices for shard {i:02}"),
                        "parameters": [
                            {"name": "cursor", "in": "query", "schema": {"type": "string"}, "description": format!("Pagination cursor for invoice shard {i:02}")},
                            {"name": "limit", "in": "query", "schema": {"type": "integer"}, "description": "Maximum number of invoices returned per page"}
                        ],
                        "responses": {
                            "200": {"description": format!("Paginated invoice collection for shard {i:02}")}
                        }
                    },
                    "post": {
                        "operationId": format!("createInvoice{i:02}"),
                        "summary": format!("Create invoice in shard {i:02}"),
                        "responses": {
                            "201": {"description": format!("Created invoice record for shard {i:02}")}
                        }
                    }
                }),
            );
        }
        serde_json::to_string_pretty(&json!({
            "openapi": "3.1.0",
            "info": {"title": "Invoice Gateway API", "version": "3.2.0"},
            "paths": paths,
            "components": {
                "schemas": {
                    "Invoice": {"type": "object", "properties": {"id": {"type": "string"}, "cents": {"type": "integer"}}}
                }
            }
        }))
        .unwrap()
    }

    fn large_sql_ddl() -> String {
        let mut out = String::from("CREATE SCHEMA IF NOT EXISTS billing;\n\n");
        for i in 0..24 {
            out.push_str(&format!(
                "CREATE TABLE billing.settlement_batch_{i:02} (\n\
                 \x20   id BIGSERIAL PRIMARY KEY,\n\
                 \x20   tenant_id UUID NOT NULL,\n\
                 \x20   currency_code CHAR(3) NOT NULL,\n\
                 \x20   amount_cents BIGINT NOT NULL DEFAULT 0,\n\
                 \x20   status TEXT NOT NULL DEFAULT 'pending',\n\
                 \x20   created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()\n\
                 );\n\
                 CREATE INDEX idx_settlement_batch_{i:02}_tenant\n\
                 \x20   ON billing.settlement_batch_{i:02} (tenant_id, created_at DESC);\n\n"
            ));
        }
        out.push_str(
            "CREATE VIEW billing.active_settlements AS\n\
             SELECT id, tenant_id, amount_cents\n\
             FROM billing.settlement_batch_00\n\
             WHERE status = 'pending';\n\n\
             CREATE FUNCTION billing.reconcile_batch(batch_id BIGINT)\n\
             RETURNS BIGINT LANGUAGE SQL AS $$\n\
             \x20   SELECT amount_cents FROM billing.settlement_batch_00 WHERE id = batch_id;\n\
             $$;\n",
        );
        out
    }

    #[test]
    fn wave28_outline_formats_sticky_replay_and_secret_path_guards() {
        // 1. Path classification: Wave 28-3 formats supported, ALL secret paths & plain JSON excluded.
        for supported in [
            "Justfile",
            "justfile",
            ".justfile",
            "Justfile.ci",
            "scripts/deploy.just",
            "nginx.conf",
            "nginx.prod.conf",
            "conf.d/upstream.conf",
            ".gitlab-ci.yml",
            ".gitlab-ci.yaml",
            "ci/deploy.gitlab-ci.yml",
            "ci/service.gitlab-ci.yaml",
            ".gitlab/ci/build.yml",
            "api/openapi.yaml",
            "api/openapi.yml",
            "db/migrations/001_schema.sql",
        ] {
            assert!(
                is_outline_supported_path(supported),
                "expected Wave 28-3 outline support for {supported}"
            );
        }
        for excluded in [
            ".env",
            ".env.local",
            "deploy/.env-prod",
            "deploy/.env_staging",
            "config/prod.env",
            "config/.env-local.yaml",
            "config/.env_prod.toml",
            ".envrc",
            "justfile.env",
            ".ssh/config",
            "/home/alice/.ssh/id_rsa",
            ".aws/credentials",
            ".aws/config.ini",
            ".kube/config.yaml",
            ".docker/config.json",
            ".gnupg/gpg.conf",
            ".git/config",
            "certs/server.pem",
            "tls/private.key",
            ".npmrc",
            "/home/alice/.npmrc",
            ".netrc",
            "_netrc",
            r"C:\Users\alice\.aws\config.ini",
            r"secrets\.env-prod",
            "data/payload.json",
            "api/openapi.json",
        ] {
            assert!(
                !is_outline_supported_path(excluded),
                "must NOT outline excluded/secret path {excluded}"
            );
        }

        // 2. Live-zone outlining of Justfile, nginx.conf, .gitlab-ci.yml, openapi.yaml,
        //    openapi.json (through config_outline when lossless jsonview exceeds budget),
        //    and .sql DDL — while plain data/payload.json still uses lossless jsonview first!
        let (_dir, ws) = workspace();
        let sticky = Mutex::new(StickyCache::default());

        let just = add_gutter(&large_justfile(), 15, "arrow");
        let nginx = large_nginx_conf();
        let gitlab = large_gitlab_ci();
        let openapi_yaml = large_openapi_yaml();
        let openapi_json = large_openapi_json();
        let sql = large_sql_ddl();
        let plain_json = large_json_array();
        assert!(
            just.len() > 8_192
                && nginx.len() > 8_192
                && gitlab.len() > 8_192
                && openapi_yaml.len() > 8_192
                && openapi_json.len() > 8_192
                && sql.len() > 8_192
                && plain_json.len() > 8_192
        );

        let outline_cases = [
            (
                "tu_just",
                "Justfile",
                just,
                "[outline: Justfile · L15-L",
                "deploy_stage_00",
            ),
            (
                "tu_nginx",
                "nginx.conf",
                nginx,
                "[outline: nginx.conf · ",
                "billing_backend",
            ),
            (
                "tu_gitlab",
                ".gitlab-ci.yml",
                gitlab,
                "[outline: .gitlab-ci.yml · ",
                "verify_service_00",
            ),
            (
                "tu_openapi_yaml",
                "api/openapi.yaml",
                openapi_yaml,
                "[outline: api/openapi.yaml · ",
                "GET /v1/ledgers/00",
            ),
            (
                "tu_openapi_json",
                "api/openapi.json",
                openapi_json,
                "[outline: api/openapi.json · ",
                "GET /v1/invoices/00",
            ),
            (
                "tu_sql",
                "db/migrations/001_schema.sql",
                sql,
                "[outline: db/migrations/001_schema.sql · ",
                "billing.settlement_batch_00",
            ),
        ];

        let mut tool_uses: Vec<Value> = outline_cases
            .iter()
            .map(|(id, path, _, _, _)| {
                json!({"type": "tool_use", "id": id, "name": "Read", "input": {"file_path": path}})
            })
            .collect();
        tool_uses.push(json!({"type": "tool_use", "id": "tu_plain_json", "name": "Read", "input": {"file_path": "data/payload.json"}}));

        let mut tool_results: Vec<Value> = outline_cases
            .iter()
            .map(|(id, _, content, _, _)| {
                json!({"type": "tool_result", "tool_use_id": id, "content": content})
            })
            .collect();
        tool_results.push(
            json!({"type": "tool_result", "tool_use_id": "tu_plain_json", "content": plain_json}),
        );

        let t1_req = json!({
            "model": "claude-opus-5-5",
            "messages": [
                {"role": "assistant", "content": tool_uses},
                {"role": "user", "content": tool_results}
            ]
        });
        let r1 = compact_live_zone(
            &ws,
            &Body::parse(&serde_json::to_vec(&t1_req).unwrap()).unwrap(),
            &live_options(),
            Some(&sticky),
        )
        .expect("Wave 28-3 formats + plain JSON should all compact");
        assert_eq!(r1.stats.results, 7);

        let out1: Value = serde_json::from_slice(&r1.body).unwrap();
        let mut t1_wire = Vec::new();
        for (idx, (_, path, orig, expected_prefix, expected_symbol)) in
            outline_cases.iter().enumerate()
        {
            let compacted = out1["messages"][1]["content"][idx]["content"]
                .as_str()
                .unwrap()
                .to_owned();
            assert!(
                compacted.starts_with(expected_prefix),
                "{path} outline header mismatch:\n{compacted}"
            );
            assert!(
                compacted.contains(expected_symbol),
                "{path} missing symbol `{expected_symbol}`:\n{compacted}"
            );
            assert!(
                compacted.contains(" --from A --to B · compacted "),
                "{path} missing range recall hint:\n{compacted}"
            );
            let footer = compacted.lines().last().unwrap();
            let id = footer
                .strip_prefix("[justless recall ")
                .and_then(|s| s.split_once(" --from A --to B · compacted "))
                .unwrap_or_else(|| panic!("{path} missing recall footer:\n{compacted}"))
                .0;
            let archived = std::fs::read(ws.state.join(format!("observations/{id}.json"))).unwrap();
            let recovered: String = serde_json::from_slice(&archived).unwrap();
            assert_eq!(&recovered, orig, "{path} archive recall mismatch");
            t1_wire.push(compacted);
        }

        // Plain `data/payload.json` must use lossless jsonview, NEVER `[outline:`!
        let plain_out = out1["messages"][1]["content"][6]["content"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(
            !plain_out.starts_with("[outline:"),
            "plain JSON must use lossless jsonview, not outline:\n{plain_out}"
        );
        assert!(plain_out.contains("billing-api"), "{plain_out}");
        t1_wire.push(plain_out);

        // 3. Commit Turn 1 -> Turn 2 replays ALL 7 results verbatim via StickyCache AND
        //    proves `.env-prod`, `.npmrc`, `certs/server.pem`, `.aws/credentials`, and
        //    envelope-wrapped `.env_staging` are NEVER outlined and ALWAYS redacted!
        sticky.lock().unwrap().commit_all(r1.pending_sticky);

        let fake_gh = format!("{}{}Q9mK2wP7xR4vL8nT3yJ6cF5bH0dZ1gS8qW2e", "gh", "p_");
        let fake_npm = format!("{}{}A7kM2pQ9xR4vL8nT3yJ6cF5bH0dZ1gS8qW2e", "npm", "_");
        // Valid AWS access-key charset (`[A-Z2-7]{16}`) with high Shannon entropy.
        let fake_aws = format!("{}{}Q7M2K4P6R3W5T7X2", "AK", "IA");
        let fake_pem_body = "MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQC7v9xK2mP7wR4q";
        let fake_pem = format!(
            "-----BEGIN RSA PRIVATE KEY-----\n{fake_pem_body}\n{fake_pem_body}\n-----END RSA PRIVATE KEY-----\n"
        );

        let mut env_dash_raw = format!("GITHUB_TOKEN={fake_gh}\n");
        let mut npmrc_raw = format!("//registry.npmjs.org/:_authToken={fake_npm}\n");
        let mut pem_raw = fake_pem.clone();
        let mut aws_raw = format!("[default]\naws_access_key_id = {fake_aws}\n");
        for i in 0..220 {
            env_dash_raw.push_str(&format!("FEATURE_SWITCH_{i:03}=enabled_cluster_{i:03}\n"));
            npmrc_raw.push_str(&format!(
                "@acme-pkg-{i:03}:registry=https://npm.internal/\n"
            ));
            pem_raw.push_str(&format!(
                "# certificate metadata comment line number {i:03}\n"
            ));
            aws_raw.push_str(&format!("# profile_note_{i:03}=us-east-1-billing-{i:03}\n"));
        }
        assert!(
            env_dash_raw.len() > 8_192
                && npmrc_raw.len() > 8_192
                && pem_raw.len() > 8_192
                && aws_raw.len() > 8_192
        );

        let secret_cases = [
            (
                "tu_env_dash",
                "deploy/.env-prod",
                env_dash_raw,
                fake_gh.as_str(),
                "github-token",
            ),
            (
                "tu_npmrc",
                "/home/alice/.npmrc",
                npmrc_raw,
                fake_npm.as_str(),
                "npm-token",
            ),
            (
                "tu_pem",
                "certs/server.pem",
                pem_raw,
                fake_pem_body,
                "private-key",
            ),
            (
                "tu_aws",
                ".aws/credentials",
                aws_raw,
                fake_aws.as_str(),
                "aws-access-key",
            ),
        ];

        let mut t2_req = t1_req.clone();
        t2_req["messages"].as_array_mut().unwrap().push(json!({
            "role": "assistant",
            "content": secret_cases
                .iter()
                .map(|(id, path, _, _, _)| {
                    json!({"type": "tool_use", "id": id, "name": "Read", "input": {"file_path": path}})
                })
                .collect::<Vec<_>>()
        }));
        t2_req["messages"].as_array_mut().unwrap().push(json!({
            "role": "user",
            "content": secret_cases
                .iter()
                .map(|(id, _, content, _, _)| {
                    json!({"type": "tool_result", "tool_use_id": id, "content": content})
                })
                .collect::<Vec<_>>()
        }));

        let r2 = compact_live_zone(
            &ws,
            &Body::parse(&serde_json::to_vec(&t2_req).unwrap()).unwrap(),
            &live_options(),
            Some(&sticky),
        )
        .expect("Turn 2 should replay 7 sticky items and pass 4 secret files through untouched");
        assert_eq!(r2.sticky_replayed, 7);
        assert_eq!(r2.stats.results, 0);
        assert!(
            r2.pending_sticky.is_empty(),
            "secret files must never be value-cached in StickyCache"
        );

        let out2: Value = serde_json::from_slice(&r2.body).unwrap();
        for (idx, expected) in t1_wire.iter().enumerate() {
            assert_eq!(
                out2["messages"][1]["content"][idx]["content"]
                    .as_str()
                    .unwrap(),
                expected,
                "Turn 2 sticky replay mismatch at index {idx}"
            );
        }
        for (idx, (_, path, orig, _, _)) in secret_cases.iter().enumerate() {
            let passed = out2["messages"][3]["content"][idx]["content"]
                .as_str()
                .unwrap();
            assert_eq!(
                passed, orig,
                "{path} must pass through untouched (never outlined or cached)"
            );
        }

        // Non-secret Bash output containing a token still redacts before compaction and recalls verbatim!
        let mut bash_secret_log =
            format!("2026-12-27T10:00:00Z ERROR auth failed token={fake_gh}\n");
        for i in 0..220 {
            bash_secret_log.push_str(&format!(
                "2026-12-27T10:01:{:02}Z INFO worker processed batch_{i:03} status=200\n",
                i % 60
            ));
        }
        let bash_req = json!({
            "model": "claude-opus-5-5",
            "messages": [
                {"role": "assistant", "content": [{"type": "tool_use", "id": "tu_log_sec", "name": "Bash", "input": {"command": "docker logs auth"}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "tu_log_sec", "content": bash_secret_log}]}
            ]
        });
        let r_bash = compact_live_zone(
            &ws,
            &Body::parse(&serde_json::to_vec(&bash_req).unwrap()).unwrap(),
            &live_options(),
            None,
        )
        .expect("non-secret log must still compact with redaction");
        let bash_out_json: Value = serde_json::from_slice(&r_bash.body).unwrap();
        let bash_compacted = bash_out_json["messages"][1]["content"][0]["content"]
            .as_str()
            .unwrap();
        assert!(!bash_compacted.contains(&fake_gh), "{bash_compacted}");
        assert!(
            bash_compacted.contains("[redacted:github-token]")
                || bash_compacted.contains("[redacted:github-token:"),
            "{bash_compacted}"
        );
    }

    #[test]
    fn compact_live_zone_dispatches_paired_bash_security_linters_with_recall_and_secret_stripping()
    {
        let (_dir, ws) = workspace();
        let options = live_options();

        // Payloads exceed default `compact_live_min_bytes` (8 KiB) for paired Bash calls.
        let mut oxlint_raw = String::new();
        for i in 0..40 {
            oxlint_raw.push_str(&format!(
                "  × typescript-eslint(no-explicit-any): Unexpected `any`. Specify a different type.\n\
                 \x20  ╭─[src/api_{i:02}.ts:{}:20]\n\
                 {} │ export function parse_{i:02}(payload: any): void {{}}\n\
                 \x20   ·                                        ───\n\
                 \x20   ╰────\n\
                 \x20 help: Use `unknown` instead.\n\n",
                10 + i,
                10 + i
            ));
        }
        oxlint_raw.push_str(
            "Found 0 warnings and 40 errors.\n\
             Finished in 18ms on 120 files with 95 rules using 8 threads.\n",
        );

        let mut trivy_raw = String::from(
            "2026-12-27T09:00:00Z\tINFO\t[vuln] Vulnerability scanning is enabled\n\n\
             web/package-lock.json (npm)\n\
             ===========================\n\
             Total: 24 (UNKNOWN: 0, LOW: 0, MEDIUM: 12, HIGH: 11, CRITICAL: 1)\n\n\
             ┌──────────────────┬────────────────┬──────────┬────────┬───────────────────┬───────────────┬──────────────────────────────────────────────┐\n\
             │     Library      │ Vulnerability  │ Severity │ Status │ Installed Version │ Fixed Version │                    Title                     │\n",
        );
        for i in 0..24 {
            let (cve, sev) = if i == 0 {
                ("CVE-2023-45857", "CRITICAL")
            } else if i < 12 {
                ("CVE-2021-23337", "HIGH")
            } else {
                ("CVE-2024-29041", "MEDIUM")
            };
            trivy_raw.push_str(&format!(
                "├──────────────────┼────────────────┼──────────┼────────┼───────────────────┼───────────────┼──────────────────────────────────────────────┤\n\
                 │ pkg_{i:02}           │ {cve:<14} │ {sev:<8} │ fixed  │ 1.{i:02}.0            │ 1.{i:02}.1        │ dependency security issue description        │\n\
                 │                  │                │          │        │                   │               │ https://avd.aquasec.com/nvd/{cve}   │\n"
            ));
        }
        trivy_raw.push_str(
            "└──────────────────┴────────────────┴──────────┴────────┴───────────────────┴───────────────┴──────────────────────────────────────────────┘\n",
        );

        let trivy_cfg_secret = ["TRIVY_LIVE_SECRET_", "CUSTOM_TOKEN_", "ZZ998877"].concat();
        let mut trivy_cfg_raw = String::from(
            "2026-12-27T09:00:00Z\tINFO\t[misconfig] Misconfiguration scanning is enabled\n\n\
             infra/storage.tf (terraform)\n\
             ============================\n\
             Tests: 30 (SUCCESSES: 14, FAILURES: 16)\n\
             Failures: 16 (UNKNOWN: 0, LOW: 0, MEDIUM: 0, HIGH: 0, CRITICAL: 16)\n\n",
        );
        for i in 0..16 {
            trivy_cfg_raw.push_str(&format!(
                "AVD-AWS-0086 (CRITICAL): S3 Bucket does not block public access\n\
                 ═══════════════════════════════════════════════════════════════\n\
                 Public access to S3 buckets should be blocked in production accounts.\n\n\
                 See https://avd.aquasec.com/misconfig/avd-aws-0086\n\
                 ───────────────────────────────────────────────────────────────\n\
                 \x20infra/storage_{i:02}.tf:12-24\n\
                 ───────────────────────────────────────────────────────────────\n\
                 \x20 12 ┌ resource \"aws_s3_bucket\" \"assets_{i:02}\" {{\n\
                 \x20 24 └ }}\n\
                 ───────────────────────────────────────────────────────────────\n\n"
            ));
        }
        trivy_cfg_raw.push_str(&format!(
            "config.env (secrets)\n\
             ====================\n\
             Total: 1 (UNKNOWN: 0, LOW: 0, MEDIUM: 0, HIGH: 1, CRITICAL: 0)\n\n\
             HIGH: AWS (aws-access-key-id)\n\
             ═════════════════════════════\n\
             AWS Access Key ID\n\
             ─────────────────────────────\n\
             \x20config.env:4\n\
             ─────────────────────────────\n\
             \x20  4 [ {trivy_cfg_secret}\n\
             ─────────────────────────────\n"
        ));

        let mut checkov_raw = String::from(
            "By Prisma Cloud | version: 3.2.142\n\n\
             terraform scan results:\n\n\
             Passed checks: 80, Failed checks: 32, Skipped checks: 0\n\n",
        );
        for i in 0..32 {
            checkov_raw.push_str(&format!(
                "Check: CKV_AWS_18: \"Ensure the S3 bucket has access logging enabled\"\n\
                 \tFAILED for resource: aws_s3_bucket.bucket_{i:02}\n\
                 \tFile: /infra/s3_{i:02}.tf:1-14\n\
                 \tGuide: https://docs.prismacloud.io/aws/s3-13-enable-logging\n\n\
                 \t\t1  | resource \"aws_s3_bucket\" \"bucket_{i:02}\" {{\n\
                 \t\t2  |   bucket = \"acme-bucket-{i:02}\"\n\
                 \t\t14 | }}\n\n"
            ));
        }

        let mut detekt_raw = String::from("potential-bugs - 40min debt\n");
        for i in 0..35 {
            detekt_raw.push_str(&format!(
                "\tUnsafeCast - [cast_{i:02}] at /repo/src/main/kotlin/com/acme/Parser_{i:02}.kt:{}:12 - Signature=Parser_{i:02}.kt$Parser$parse\n",
                10 + i
            ));
        }
        detekt_raw.push_str("style - 60min debt\n");
        for i in 0..60 {
            detekt_raw.push_str(&format!(
                "\tMagicNumber - [{}] at /repo/src/main/kotlin/com/acme/Pricing_{:02}.kt:{}:14 - Signature=Pricing_{:02}.kt$Pricing$compute\n",
                42 + i,
                i % 6,
                20 + i,
                i % 6
            ));
        }
        detekt_raw.push_str(
            "\nOverall debt: 100min\n\npotential-bugs - 35 findings\nstyle - 60 findings\n\
             Analysis failed with 95 weighted issues.\n",
        );

        let raw_custom_secret = ["SECRET_PAIR_", "UNREDACTED_", "LIVE_99999"].concat();
        let mut gitleaks_raw =
            String::from("    ○\n    │╲\n    │ ○\n    ○ ░\n    ░    gitleaks\n\n");
        for i in 0..24 {
            gitleaks_raw.push_str(&format!(
                "Finding:     TOKEN_{i:02}={raw_custom_secret}_{i:02}\n\
                 Secret:      {raw_custom_secret}_{i:02}\n\
                 RuleID:      github-pat\n\
                 Entropy:     4.250000\n\
                 File:        scripts/deploy_{i:02}.sh\n\
                 Line:        {}\n\
                 Commit:      9f8e7d6c5b4a3210fedcba9876543210abcdef{i:02}\n\
                 Author:      Alice Dev\n\
                 Email:       alice@example.com\n\
                 Date:        2026-12-20T10:15:00Z\n\
                 Message:     temp token commit {i:02}\n\
                 Fingerprint: 9f8e7d6c5b4a3210:scripts/deploy_{i:02}.sh:github-pat:{}\n\n",
                10 + i,
                10 + i
            ));
        }
        gitleaks_raw.push_str(
            "9:22AM INF 42 commits scanned.\n\
             9:22AM INF scan completed in 182ms\n\
             9:22AM WRN leaks found: 24\n",
        );

        assert!(
            oxlint_raw.len() > 8_192
                && trivy_raw.len() > 8_192
                && trivy_cfg_raw.len() > 8_192
                && checkov_raw.len() > 8_192
                && detekt_raw.len() > 8_192
                && gitleaks_raw.len() > 8_192,
            "lens: oxlint={}, trivy={}, trivy_cfg={}, checkov={}, detekt={}, gitleaks={}",
            oxlint_raw.len(),
            trivy_raw.len(),
            trivy_cfg_raw.len(),
            checkov_raw.len(),
            detekt_raw.len(),
            gitleaks_raw.len()
        );

        let req = json!({
            "model": "claude-opus-5-5",
            "messages": [
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "tu_oxlint", "name": "Bash", "input": {"command": "oxlint src/"}},
                    {"type": "tool_use", "id": "tu_trivy", "name": "Bash", "input": {"command": "trivy fs ."}},
                    {"type": "tool_use", "id": "tu_trivy_cfg", "name": "Bash", "input": {"command": "trivy config ."}},
                    {"type": "tool_use", "id": "tu_checkov", "name": "Bash", "input": {"command": "checkov -d ."}},
                    {"type": "tool_use", "id": "tu_detekt", "name": "Bash", "input": {"command": "detekt --input src/"}},
                    {"type": "tool_use", "id": "tu_gitleaks", "name": "Bash", "input": {"command": "gitleaks detect -v"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "tu_oxlint", "content": oxlint_raw},
                    {"type": "tool_result", "tool_use_id": "tu_trivy", "content": trivy_raw},
                    {"type": "tool_result", "tool_use_id": "tu_trivy_cfg", "content": trivy_cfg_raw},
                    {"type": "tool_result", "tool_use_id": "tu_checkov", "content": checkov_raw},
                    {"type": "tool_result", "tool_use_id": "tu_detekt", "content": detekt_raw},
                    {"type": "tool_result", "tool_use_id": "tu_gitleaks", "content": gitleaks_raw}
                ]}
            ]
        });

        let res = compact_live_zone(
            &ws,
            &Body::parse(&serde_json::to_vec(&req).unwrap()).unwrap(),
            &options,
            None,
        )
        .expect("all 6 paired Bash security/lint outputs should compact live");
        assert_eq!(res.stats.results, 6);

        let out: Value = serde_json::from_slice(&res.body).unwrap();
        let blocks = out["messages"][1]["content"].as_array().unwrap();
        let oxlint_out = blocks[0]["content"].as_str().unwrap();
        let trivy_out = blocks[1]["content"].as_str().unwrap();
        let trivy_cfg_out = blocks[2]["content"].as_str().unwrap();
        let checkov_out = blocks[3]["content"].as_str().unwrap();
        let detekt_out = blocks[4]["content"].as_str().unwrap();
        let gitleaks_out = blocks[5]["content"].as_str().unwrap();

        assert!(
            oxlint_out.contains("error typescript-eslint(no-explicit-any) ×40"),
            "{oxlint_out}"
        );
        assert!(
            trivy_out.contains("error CVE-2023-45857 ×1  [CRITICAL]"),
            "{trivy_out}"
        );
        assert!(
            trivy_cfg_out.contains("error AVD-AWS-0086 ×16  [CRITICAL]"),
            "{trivy_cfg_out}"
        );
        assert!(
            trivy_cfg_out.contains("error aws-access-key-id ×1  [HIGH]"),
            "{trivy_cfg_out}"
        );
        assert!(
            !trivy_cfg_out.contains(&trivy_cfg_secret),
            "trivy config live compaction leaked secret data:\n{trivy_cfg_out}"
        );
        assert!(
            checkov_out.contains("error CKV_AWS_18 ×32"),
            "{checkov_out}"
        );
        assert!(
            detekt_out.contains("error potential-bugs/UnsafeCast ×35"),
            "{detekt_out}"
        );
        assert!(
            gitleaks_out.contains("error github-pat ×24  secret leak detected"),
            "{gitleaks_out}"
        );
        assert!(
            !gitleaks_out.contains(&raw_custom_secret)
                && !gitleaks_out.contains("temp token commit"),
            "gitleaks live compaction leaked secret data:\n{gitleaks_out}"
        );

        for (label, compacted, orig) in [
            ("oxlint", oxlint_out, &oxlint_raw),
            ("trivy", trivy_out, &trivy_raw),
            ("trivy_cfg", trivy_cfg_out, &trivy_cfg_raw),
            ("checkov", checkov_out, &checkov_raw),
            ("detekt", detekt_out, &detekt_raw),
            ("gitleaks", gitleaks_out, &gitleaks_raw),
        ] {
            assert!(compacted.contains("[L"), "{label}: {compacted}");
            assert!(!compacted.contains("[stdout:"), "{label}: {compacted}");
            let id = compacted
                .lines()
                .last()
                .unwrap()
                .strip_prefix("[justless recall ")
                .and_then(|s| s.split_once(" · compacted "))
                .expect("recall footer")
                .0;
            let archived = std::fs::read(ws.state.join(format!("observations/{id}.json"))).unwrap();
            let recovered: String = serde_json::from_slice(&archived).unwrap();
            assert_eq!(&recovered, orig, "{label} verbatim recall mismatch");
        }
    }

    #[test]
    fn wave31_cloud_views_and_security_audits_live_compact_with_sticky_replay_and_exact_recall() {
        let (_dir, ws) = workspace();
        let sticky = Mutex::new(StickyCache::default());

        let mut tf_raw = String::new();
        for i in 0..38 {
            tf_raw.push_str(&format!(
                "╷\n│ Warning: Argument is deprecated\n│\n│   with module.net.aws_s3_bucket.bucket_{i:02},\n│   on modules/net/s3.tf line {}, in resource \"aws_s3_bucket\" \"bucket_{i:02}\":\n│   {}:   acl = \"private\"\n│\n│ Use the aws_s3_bucket_acl resource instead.\n╵\n",
                10 + i * 5,
                10 + i * 5
            ));
        }
        tf_raw.push_str(
            "╷\n│ Error: Missing required argument\n│\n│   on main.tf line 22, in resource \"aws_instance\" \"web\":\n│   22: resource \"aws_instance\" \"web\" {\n│\n│ The argument \"ami\" is required, but no definition was found.\n╵\n",
        );

        let mut rollout_raw =
            String::from("deployment.apps/checkout-api\nREVISION  CHANGE-CAUSE\n");
        for rev in 1..=520 {
            rollout_raw.push_str(&format!("{rev:<10}<none>\n"));
        }
        rollout_raw.push_str("521       kubectl set image deployment/checkout-api api=ghcr.io/acme/api:2.4.0 --record=true\n");
        for rev in 522..=545 {
            rollout_raw.push_str(&format!("{rev:<10}<none>\n"));
        }
        rollout_raw.push_str("546       kubectl set image deployment/checkout-api api=ghcr.io/acme/api:2.4.1 --record=true\n");

        let mut ec2_raw = String::new();
        for i in 1..=85 {
            ec2_raw.push_str(&format!(
                "RESERVATIONS\t123456789012\tr-{i:08x}\nINSTANCES\t0\tx86_64\ti-{i:016x}\tm6i.large\t10.0.1.{}\nSTATE\t16\trunning\nTAGS\tName\tapi-node-{i:03}\n",
                (i % 250) + 1
            ));
        }
        ec2_raw.push_str(
            "RESERVATIONS\t123456789012\tr-deadbeef\nINSTANCES\t0\tx86_64\ti-00000000deadbeef\tc7g.xlarge\t10.0.2.9\nSTATE\t80\tstopped\nTAGS\tName\tbatch-worker-01\n",
        );

        let mut gcloud_raw = String::from(
            "NAME              DATABASE_VERSION  LOCATION       TIER              PRIMARY_ADDRESS  STATUS\n",
        );
        for i in 1..=105 {
            gcloud_raw.push_str(&format!(
                "pg-prod-{i:03}       POSTGRES_16       us-central1-a  db-custom-4-16384 10.10.0.{:<3}      RUNNABLE\n",
                (i % 250) + 1
            ));
        }
        gcloud_raw.push_str(
            "pg-staging-01     POSTGRES_16       us-central1-b  db-custom-2-8192  10.10.1.9        SUSPENDED\n",
        );

        let mut az_raw = String::from(
            "Name            OsType    Count    ProvisioningState    PowerState\n\
             --------------  --------  -------  -------------------  ------------\n",
        );
        for i in 1..=130 {
            az_raw.push_str(&format!(
                "pool-prod-{i:03}   Linux     3        Succeeded            Running\n"
            ));
        }
        az_raw.push_str("gpupool-01      Linux     0        Failed               Stopped\n");

        let mut pip_raw = String::from(
            "Found 65 known vulnerabilities in 65 packages\n\
             Name             Version  ID                  Fix Versions  Aliases         Description\n\
             ---------------- -------- ------------------- ------------- --------------- --------------------------------------------------------------------\n\
             cryptography     41.0.3   PYSEC-2023-254      41.0.6        CVE-2023-49083  NULL-dereference when loading PKCS7 certificates\n",
        );
        for i in 0..64 {
            pip_raw.push_str(&format!(
                "urllib3-{i:02}       1.26.{:<2}  GHSA-aaaa-bbbb-{i:04} 1.26.19       CVE-2024-{i:05}   Proxy-Authorization header leak across cross-origin redirects in urllib3\n",
                i % 20
            ));
        }

        let mut ba_raw = String::new();
        for i in 0..45 {
            ba_raw.push_str(&format!(
                "Name: lowgem-{i:02}\nVersion: 1.0.{i}\nAdvisory: CVE-2024-10{i:02}\nCriticality: Low\nURL: https://example.test/adv/{i}\nTitle: Minor low-impact disclosure in lowgem-{i:02}\nSolution: upgrade to >= 1.0.99\n\n"
            ));
        }
        ba_raw.push_str(
            "Name: rack\nVersion: 2.2.6\nCVE: CVE-2024-99999\nGHSA: GHSA-2222-3333-4444\nCriticality: Critical\nURL: https://github.com/advisories/GHSA-2222-3333-4444\nTitle: Remote code execution in Rack multipart parser\nSolution: upgrade to >= 2.2.9\n\nVulnerabilities found!\n",
        );

        for (label, raw) in [
            ("tf", &tf_raw),
            ("rollout", &rollout_raw),
            ("ec2", &ec2_raw),
            ("gcloud", &gcloud_raw),
            ("az", &az_raw),
            ("pip", &pip_raw),
            ("ba", &ba_raw),
        ] {
            assert!(raw.len() > 8_192, "{label} too small ({})", raw.len());
        }

        // Mix cmd_hint paired calls AND hintless content-only calls to verify both paths!
        let t1 = json!({
            "model": "claude-opus-5-5",
            "messages": [
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "tu_tf", "name": "Bash", "input": {"command": "tofu -chdir=infra validate"}},
                    {"type": "tool_use", "id": "tu_roll", "name": "Bash", "input": {"command": "kubectl -n prod rollout history deployment/checkout-api"}},
                    {"type": "tool_use", "id": "tu_ec2", "name": "Bash", "input": {}},
                    {"type": "tool_use", "id": "tu_gcloud", "name": "Bash", "input": {"command": "gcloud sql instances list"}},
                    {"type": "tool_use", "id": "tu_az", "name": "Bash", "input": {}},
                    {"type": "tool_use", "id": "tu_pip", "name": "Bash", "input": {"command": "pip-audit --desc --aliases"}},
                    {"type": "tool_use", "id": "tu_ba", "name": "Bash", "input": {}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "tu_tf", "content": tf_raw},
                    {"type": "tool_result", "tool_use_id": "tu_roll", "content": rollout_raw},
                    {"type": "tool_result", "tool_use_id": "tu_ec2", "content": ec2_raw},
                    {"type": "tool_result", "tool_use_id": "tu_gcloud", "content": gcloud_raw},
                    {"type": "tool_result", "tool_use_id": "tu_az", "content": az_raw},
                    {"type": "tool_result", "tool_use_id": "tu_pip", "content": pip_raw},
                    {"type": "tool_result", "tool_use_id": "tu_ba", "content": ba_raw}
                ]}
            ]
        });
        let r1 = compact_live_zone(
            &ws,
            &Body::parse(&serde_json::to_vec(&t1).unwrap()).unwrap(),
            &live_options(),
            Some(&sticky),
        )
        .expect("all 7 cloud/audit outputs must compact live");
        assert_eq!(r1.stats.results, 7);
        let out1: Value = serde_json::from_slice(&r1.body).unwrap();
        let blocks = out1["messages"][1]["content"].as_array().unwrap();

        let checks = [
            (
                0,
                "tofu validate",
                &tf_raw,
                "tofu validate:",
                "error Missing required argument ×1",
            ),
            (
                1,
                "rollout",
                &rollout_raw,
                "kubectl rollout history:",
                "#521  kubectl set image",
            ),
            (
                2,
                "ec2",
                &ec2_raw,
                "aws ec2 describe-instances:",
                "i-00000000deadbeef (batch-worker-01)",
            ),
            (
                3,
                "gcloud sql",
                &gcloud_raw,
                "gcloud sql instances list:",
                "pg-staging-01",
            ),
            (
                4,
                "az nodepool",
                &az_raw,
                "az aks nodepool list:",
                "gpupool-01",
            ),
            (
                5,
                "pip-audit",
                &pip_raw,
                "pip-audit:",
                "cryptography 41.0.3 (PYSEC-2023-254, CVE-2023-49083)",
            ),
            (
                6,
                "bundle-audit",
                &ba_raw,
                "bundle-audit:",
                "[critical] rack 2.2.6 (CVE-2024-99999, GHSA-2222-3333-4444)",
            ),
        ];
        let mut t1_wire = Vec::new();
        for (idx, label, orig, prefix, needle) in checks {
            let compacted = blocks[idx]["content"].as_str().unwrap().to_owned();
            assert!(
                compacted.starts_with(prefix),
                "{label} header mismatch:\n{compacted}"
            );
            assert!(
                compacted.contains(needle),
                "{label} missing {needle:?}:\n{compacted}"
            );
            assert!(
                compacted.contains("[L"),
                "{label} missing [L pointer:\n{compacted}"
            );
            assert!(
                !compacted.contains("[stdout:"),
                "{label} leaked [stdout:\n{compacted}"
            );
            let id = compacted
                .lines()
                .last()
                .unwrap()
                .strip_prefix("[justless recall ")
                .and_then(|s| s.split_once(" · compacted "))
                .expect("recall footer")
                .0;
            let archived = std::fs::read(ws.state.join(format!("observations/{id}.json"))).unwrap();
            let recovered: String = serde_json::from_slice(&archived).unwrap();
            assert_eq!(&recovered, orig, "{label} verbatim recall mismatch");
            t1_wire.push(compacted);
        }

        // Turn 2: StickyCache replays all 7 byte-for-byte identically!
        sticky.lock().unwrap().commit_all(r1.pending_sticky);
        let mut t2 = t1.clone();
        t2["messages"]
            .as_array_mut()
            .unwrap()
            .push(json!({"role": "assistant", "content": "Reviewing findings."}));
        t2["messages"]
            .as_array_mut()
            .unwrap()
            .push(json!({"role": "user", "content": "Proceed."}));
        let r2 = compact_live_zone(
            &ws,
            &Body::parse(&serde_json::to_vec(&t2).unwrap()).unwrap(),
            &live_options(),
            Some(&sticky),
        )
        .expect("Turn 2 must replay all 7 sticky entries");
        assert_eq!(r2.sticky_replayed, 7);
        assert_eq!(r2.stats.results, 0);
        let out2: Value = serde_json::from_slice(&r2.body).unwrap();
        for (idx, expected) in t1_wire.iter().enumerate() {
            assert_eq!(
                out2["messages"][1]["content"][idx]["content"]
                    .as_str()
                    .unwrap(),
                expected
            );
        }
    }

    #[test]
    fn wave29_logview_and_stacktrace_parity_in_compact_live_with_proxy_refs_and_exact_recall() {
        let (_dir, ws) = workspace();

        // 1. Rust `tracing-subscriber` + `env_logger` (with repeated error -> `[×N, first LA, last LB]`)
        let mut rust_logs = String::new();
        for i in 1..=95 {
            let mm = (i / 60) % 60;
            let ss = i % 60;
            rust_logs.push_str(&format!(
                "2026-12-27T10:{mm:02}:{ss:02}.{i:06}Z  INFO request{{req_id=req-{i:04}}}: orders_svc::http: handled GET /api/orders/{} status=200 latency_ms={:.1}\n",
                1000 + i,
                1.2 + (i % 9) as f64 * 0.3
            ));
            if i <= 30 {
                rust_logs.push_str(&format!(
                    "[2026-12-27T10:{mm:02}:{ss:02}Z INFO  orders_svc::worker] synced batch id={i} elapsed={}ms\n",
                    5 + i
                ));
            }
        }
        rust_logs.push_str(
            "[2026-12-27T10:02:01Z ERROR orders_svc::db] connection pool exhausted pool=primary\n",
        );
        rust_logs.push_str(
            "[2026-12-27T10:02:02Z ERROR orders_svc::db] connection pool exhausted pool=primary\n",
        );

        // 2. Python `uvicorn` + `gunicorn` + `structlog` (including timestamp-less `[info     ]`)
        let mut py_logs = String::new();
        for i in 1..=80 {
            let mm = (i / 60) % 60;
            let ss = i % 60;
            py_logs.push_str(&format!(
                "INFO:     127.0.0.1:{} - \"GET /health HTTP/1.1\" 200 OK\n",
                50000 + i
            ));
            if i <= 35 {
                py_logs.push_str(&format!(
                    "[2026-12-27 10:{mm:02}:{ss:02} +0000] [{}] [INFO] Worker heartbeat ok\n",
                    12000 + (i % 4)
                ));
                py_logs.push_str(&format!(
                    "[info     ] order_synced                   order_id={} latency_ms={i}.4\n",
                    8000 + i
                ));
            }
        }
        py_logs.push_str(
            "INFO:     10.0.0.9:51125 - \"POST /api/orders HTTP/1.1\" 500 Internal Server Error\n\
             [2026-12-27 10:01:15 +0000] [12001] [CRITICAL] WORKER TIMEOUT (pid:12001)\n\
             [error    ] payment_failed                 order_id=9999 err='card declined'\n",
        );

        // 3. Serilog CLEF NDJSON (`@t`, `@l`, `@m`, `@x`)
        let mut clef_logs = String::new();
        for i in 1..=85 {
            clef_logs.push_str(&format!(
                r#"{{"@t":"2026-12-27T10:01:{:02}.0000000Z","@mt":"Processed invoice {{Id}}","@m":"Processed invoice {i}","@l":"Information","SourceContext":"Billing.Worker","Id":{i}}}"#,
                i % 60
            ));
            clef_logs.push('\n');
        }
        clef_logs.push_str(
            r#"{"@t":"2026-12-27T10:01:40.0000000Z","@m":"Failed to settle invoice 99","@l":"Error","@x":"System.TimeoutException: Gateway timeout\n   at Billing.Gateway.Settle()","SourceContext":"Billing.Worker"}"#,
        );
        clef_logs.push('\n');

        // 4. OpenTelemetry OTLP NDJSON (`timeUnixNano`, `severityNumber`, `body.stringValue`)
        let mut otel_logs = String::new();
        for i in 1..=65 {
            let ns = 1_766_829_600_000_000_000u64 + (i as u64) * 1_000_000_000;
            otel_logs.push_str(&format!(
                r#"{{"timeUnixNano":"{ns}","severityNumber":9,"body":{{"stringValue":"synced span batch {i}"}},"resource":{{"attributes":[{{"key":"service.name","value":{{"stringValue":"otel-ingest"}}}}]}}}}"#
            ));
            otel_logs.push('\n');
        }
        otel_logs.push_str(
            r#"{"timeUnixNano":"1766829699000000000","severityText":"ERROR2","severityNumber":18,"body":{"stringValue":"exporter dropped batch"},"resource":{"service.name":"otel-ingest"},"attributes":{"http.response.status_code":503}}"#,
        );
        otel_logs.push('\n');

        // 5. Swift/Apple crash backtrace (>8 KiB with 90 Apple framework frames)
        let mut swift_trace = String::from(
            "Fatal error: Unexpectedly found nil while unwrapping an Optional value\n\
             Thread 0 Crashed:\n\
             0   libswiftCore.dylib              0x0000000190011223 _assertionFailure(_:_:file:line:flags:) + 264\n\
             1   MyApp                           0x0000000104a2b3c4 OrderService.create(_:) + 124 (OrderService.swift:42)\n",
        );
        for i in 2..92 {
            swift_trace.push_str(&format!(
                "{i:<4}SwiftUI                         0x00000001a234{:04x} ViewGraph.updateOutputsStep{i:02}() + {}\n",
                i * 16,
                40 + i
            ));
        }
        swift_trace.push_str("92  MyApp                           0x0000000104a10004 main + 32\n");

        // 6. C/C++ ASan backtrace (>8 KiB with 89 libc/libstdc++ frames + workspace frames)
        let ws_root_str = ws.root.display().to_string();
        let mut asan_trace = format!(
            "==12345==ERROR: AddressSanitizer: heap-use-after-free on address 0x602000000010\n\
             \x20   #0 0x55a123456789 in OrderService::create() {ws_root_str}/src/orders.cpp:42:5\n"
        );
        for i in 1..90 {
            asan_trace.push_str(&format!(
                "    #{i} 0x7f8a1234{:04x} in std::__invoke_impl<void, handler_{i:02}> (/usr/lib/x86_64-linux-gnu/libstdc++.so.6+0x{:x})\n",
                i * 16,
                0x10000 + i * 32
            ));
        }
        asan_trace.push_str(&format!(
            "    #90 0x55a123450001 in main {ws_root_str}/src/main.cpp:18:3\n"
        ));

        // 7. Dart/Flutter terse frames (>8 KiB)
        let mut dart_trace = String::from(
            "Expected: <200>\n  Actual: <500>\n\
             package:app/orders.dart 42:5                                      OrderRepo.fetch\n",
        );
        for i in 0..95 {
            dart_trace.push_str(&format!(
                "package:flutter/src/widgets/framework.dart {}:12                Element.rebuildStep{i:02}\n",
                5000 + i
            ));
        }
        dart_trace.push_str(
            "test/orders_test.dart 18:7                                        main.<fn>\n",
        );

        // 8. 3-level Java/Kotlin chained exception (>8 KiB)
        let mut java_chain = String::from(
            "org.springframework.web.util.NestedServletException: Request processing failed\n\
             \tat org.springframework.web.servlet.FrameworkServlet.processRequest(FrameworkServlet.java:1014) ~[spring-webmvc-6.1.4.jar:6.1.4]\n",
        );
        for i in 0..30 {
            java_chain.push_str(&format!(
                "\tat org.apache.catalina.core.ApplicationFilterChain.internalDoFilterStep{i:02}(ApplicationFilterChain.java:{}) ~[tomcat-embed-core-10.1.19.jar:10.1.19]\n",
                200 + i
            ));
        }
        java_chain.push_str(
            "\tat com.acme.orders.OrderController.create(OrderController.kt:42) [classes/:na]\n\
             Caused by: java.lang.IllegalStateException: Order persistence failed\n\
             \tat org.springframework.jdbc.core.JdbcTemplate.update(JdbcTemplate.java:960) ~[spring-jdbc-6.1.4.jar:6.1.4]\n",
        );
        for i in 0..30 {
            java_chain.push_str(&format!(
                "\tat org.springframework.transaction.interceptor.TransactionInterceptor.invokeStep{i:02}(TransactionInterceptor.java:{}) ~[spring-tx-6.1.4.jar:6.1.4]\n",
                100 + i
            ));
        }
        java_chain.push_str(
            "\tat com.acme.orders.OrderRepo.save(OrderRepo.kt:71) [classes/:na]\n\
             \t... 18 more\n\
             Caused by: org.postgresql.util.PSQLException: ERROR: duplicate key value violates unique constraint \"orders_pkey\"\n\
             \tat org.postgresql.core.v3.QueryExecutorImpl.receiveErrorResponse(QueryExecutorImpl.java:2725) ~[postgresql-42.7.3.jar:42.7.3]\n",
        );
        for i in 0..25 {
            java_chain.push_str(&format!(
                "\tat org.postgresql.core.v3.QueryExecutorImpl.executeStep{i:02}(QueryExecutorImpl.java:{}) ~[postgresql-42.7.3.jar:42.7.3]\n",
                350 + i
            ));
        }
        java_chain.push_str("\t... 25 more\n");

        assert!(looks_like_structured_logs(&rust_logs));
        assert!(looks_like_structured_logs(&py_logs));
        assert!(looks_like_json_logs(&clef_logs));
        assert!(looks_like_json_logs(&otel_logs));

        let cases = [
            (
                "tu_rust",
                "rust_tracing",
                &rust_logs,
                "[orders_svc::db] ERROR connection pool exhausted",
                "first L",
            ),
            (
                "tu_py",
                "py_uvicorn",
                &py_logs,
                "WORKER TIMEOUT",
                "payment_failed",
            ),
            (
                "tu_clef",
                "serilog_clef",
                &clef_logs,
                "[Billing.Worker] ERROR Failed to settle invoice 99",
                "×85",
            ),
            (
                "tu_otel",
                "otel_otlp",
                &otel_logs,
                "[otel-ingest] ERROR exporter dropped batch",
                "×65",
            ),
            (
                "tu_swift",
                "swift_crash",
                &swift_trace,
                "OrderService.create(_:)",
                "runtime/dependency frames (SwiftUI)",
            ),
            (
                "tu_asan",
                "cpp_asan",
                &asan_trace,
                "/src/orders.cpp:42:5",
                "runtime/dependency frames (libstdc++)",
            ),
            (
                "tu_dart",
                "dart_terse",
                &dart_trace,
                "package:app/orders.dart 42:5",
                "runtime/dependency frames (package:flutter)",
            ),
            (
                "tu_java",
                "java_3chain",
                &java_chain,
                "PSQLException: ERROR: duplicate key",
                "OrderRepo.save(OrderRepo.kt:71)",
            ),
        ];

        for (_, label, raw, _, _) in &cases {
            assert!(raw.len() > 8_192, "{label} too small ({})", raw.len());
        }

        let req = json!({
            "model": "claude-opus-5-5",
            "messages": [
                {"role": "assistant", "content": cases.iter().map(|(id, _, _, _, _)| {
                    json!({"type": "tool_use", "id": id, "name": "Bash", "input": {"command": "run_service"}})
                }).collect::<Vec<_>>()},
                {"role": "user", "content": cases.iter().map(|(id, _, raw, _, _)| {
                    json!({"type": "tool_result", "tool_use_id": id, "content": raw})
                }).collect::<Vec<_>>()}
            ]
        });

        let res = compact_live_zone(
            &ws,
            &Body::parse(&serde_json::to_vec(&req).unwrap()).unwrap(),
            &live_options(),
            None,
        )
        .expect("all 8 Wave 29 logview & stacktrace payloads must compact live");
        assert_eq!(res.stats.results, 8);
        let out: Value = serde_json::from_slice(&res.body).unwrap();
        let blocks = out["messages"][1]["content"].as_array().unwrap();

        for (idx, (_, label, orig, m1, m2)) in cases.iter().enumerate() {
            let compacted = blocks[idx]["content"].as_str().unwrap();
            assert!(
                compacted.contains(m1),
                "{label} missing {m1:?}:\n{compacted}"
            );
            assert!(
                compacted.contains(m2),
                "{label} missing {m2:?}:\n{compacted}"
            );
            assert!(
                !compacted.contains("[stdout:")
                    && !compacted.contains("[stderr:")
                    && !compacted.contains("first stdout:")
                    && !compacted.contains("last stdout:"),
                "{label} leaked stream pointer:\n{compacted}"
            );
            let id = compacted
                .lines()
                .last()
                .unwrap()
                .strip_prefix("[justless recall ")
                .and_then(|s| s.split_once(" · compacted "))
                .expect("recall footer")
                .0;
            let archived = std::fs::read(ws.state.join(format!("observations/{id}.json"))).unwrap();
            let recovered: String = serde_json::from_slice(&archived).unwrap();
            assert_eq!(&recovered, *orig, "{label} verbatim recall mismatch");
        }
    }

    #[test]
    fn compose_terraform_and_secret_safe_tfvars_plus_tableview_csvview_proxy_refs() {
        let (_dir, ws) = workspace();

        // 1. `docker-compose.prod.yml` and `infra/main.tf` outline cleanly
        let mut compose = String::from("services:\n");
        for i in 0..64 {
            compose.push_str(&format!(
                "  worker_{i:02}:\n    image: ghcr.io/acme/worker:1.{i}.0\n    restart: unless-stopped\n    ports:\n      - \"{}:8080\"\n    environment:\n      LOG_LEVEL: info\n      SHARD_ID: \"{i:02}\"\n",
                9000 + i
            ));
        }
        let mut tf_main = String::new();
        for i in 0..56 {
            tf_main.push_str(&format!(
                "resource \"aws_s3_bucket\" \"ledger_shard_{i:02}\" {{\n  bucket = \"acme-ledger-shard-{i:02}\"\n  force_destroy = false\n  tags = {{\n    Service = \"billing\"\n    Shard   = \"{i:02}\"\n  }}\n}}\n\n"
            ));
        }

        // 2. `infra/prod.tfvars` containing a GitHub PAT + plaintext `db_password` stays secret-safe!
        let fake_gh = format!("{}{}Q9mK2wP7xR4vL8nT3yJ6cF5bH0dZ1gS8qW2e", "gh", "p_");
        let fake_pw = "PlaintextSuperSecretDbPass98765!";
        let mut tfvars = format!(
            "region = \"us-east-1\"\n\
             db_password = \"{fake_pw}\"\n\
             github_token = \"{fake_gh}\"\n"
        );
        for i in 0..190 {
            tfvars.push_str(&format!(
                "feature_flag_{i:03} = \"enabled_region_us_east_{i:03}_shard\"\n"
            ));
        }

        // 3. Oversized AWS EC2 `--output table` / psql ASCII table (>8 KiB) triggers `tableview` with `[L` pointers (ZERO `[stdout:`)
        let mut psql_table = String::from(
            "-------------------------------------------------------------------------\n\
             |                           DescribeInstances                           |\n\
             +---------------------+-------------+------------+----------------------+\n\
             |     InstanceId      | InstanceType|   State    |         Name         |\n\
             +---------------------+-------------+------------+----------------------+\n",
        );
        for i in 1..=165 {
            let st = if i == 80 { "stopped" } else { "running" };
            psql_table.push_str(&format!(
                "| i-{i:016x}  | m6i.large   | {st:<10} | api-node-{i:03}         |\n"
            ));
        }
        psql_table.push_str(
            "+---------------------+-------------+------------+----------------------+\n",
        );

        // 4. Oversized CSV (>8 KiB) with middle anomaly triggers `csvview` with `[L` pointers (ZERO `[stdout:`)
        let mut csv_data = String::from("id,service,region,status,latency_ms,owner\n");
        for i in 1..=185 {
            let st = if i == 90 { "ERROR" } else { "ok" };
            csv_data.push_str(&format!(
                "{i},billing-service-{i:03},us-east-1,{st},{},platform-team-{:02}\n",
                12 + (i % 40),
                i % 8
            ));
        }

        assert!(
            compose.len() > 8_192
                && tf_main.len() > 8_192
                && tfvars.len() > 8_192
                && psql_table.len() > 8_192
                && csv_data.len() > 8_192
        );

        let req = json!({
            "model": "claude-opus-5-5",
            "messages": [
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "tu_compose", "name": "Read", "input": {"file_path": "docker-compose.prod.yml"}},
                    {"type": "tool_use", "id": "tu_tf", "name": "Read", "input": {"file_path": "infra/main.tf"}},
                    {"type": "tool_use", "id": "tu_tfvars", "name": "Read", "input": {"file_path": "infra/prod.tfvars"}},
                    {"type": "tool_use", "id": "tu_psql", "name": "Bash", "input": {"command": "psql -c 'select * from health'"}},
                    {"type": "tool_use", "id": "tu_csv", "name": "Bash", "input": {"command": "cat metrics.csv"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "tu_compose", "content": compose},
                    {"type": "tool_result", "tool_use_id": "tu_tf", "content": tf_main},
                    {"type": "tool_result", "tool_use_id": "tu_tfvars", "content": tfvars},
                    {"type": "tool_result", "tool_use_id": "tu_psql", "content": psql_table},
                    {"type": "tool_result", "tool_use_id": "tu_csv", "content": csv_data}
                ]}
            ]
        });

        let res = compact_live_zone(
            &ws,
            &Body::parse(&serde_json::to_vec(&req).unwrap()).unwrap(),
            &live_options(),
            None,
        )
        .expect("compose, tf, psql table, and csv must all compact live while prod.tfvars passes through");
        assert_eq!(res.stats.results, 4);
        assert_eq!(res.pending_sticky.len(), 4);
        let out: Value = serde_json::from_slice(&res.body).unwrap();
        let blocks = out["messages"][1]["content"].as_array().unwrap();

        let compose_out = blocks[0]["content"].as_str().unwrap();
        assert!(
            compose_out.starts_with("[outline: docker-compose.prod.yml"),
            "{compose_out}"
        );
        assert!(compose_out.contains("worker_00"), "{compose_out}");

        let tf_out = blocks[1]["content"].as_str().unwrap();
        assert!(tf_out.starts_with("[outline: infra/main.tf"), "{tf_out}");
        assert!(tf_out.contains("aws_s3_bucket.ledger_shard_00"), "{tf_out}");

        // `infra/prod.tfvars` is protected by `is_secret_path`: NEVER outlined, NEVER
        // cached in `StickyCache`, passes through untouched!
        let tfvars_out = blocks[2]["content"].as_str().unwrap();
        assert_eq!(
            tfvars_out, tfvars,
            "prod.tfvars must pass through untouched without outlining or caching"
        );
        assert!(!tfvars_out.starts_with("[outline:"), "{tfvars_out}");

        let psql_out = blocks[3]["content"].as_str().unwrap();
        assert!(
            psql_out.contains("[L"),
            "tableview missing [L pointer:\n{psql_out}"
        );
        assert!(
            !psql_out.contains("[stdout:"),
            "tableview leaked [stdout:\n{psql_out}"
        );

        let csv_out = blocks[4]["content"].as_str().unwrap();
        assert!(
            csv_out.contains("[L"),
            "csvview missing [L pointer:\n{csv_out}"
        );
        assert!(
            !csv_out.contains("[stdout:"),
            "csvview leaked [stdout:\n{csv_out}"
        );

        // Exact recall for the 4 compacted non-secret results!
        for (idx, label, orig) in [
            (0usize, "compose", &compose),
            (1, "tf", &tf_main),
            (3, "psql", &psql_table),
            (4, "csv", &csv_data),
        ] {
            let compacted = blocks[idx]["content"].as_str().unwrap();
            let footer = compacted.lines().last().unwrap();
            let id = footer
                .strip_prefix("[justless recall ")
                .and_then(|s| {
                    s.split_once(" --from A --to B · compacted ")
                        .or_else(|| s.split_once(" · compacted "))
                })
                .expect("recall footer")
                .0;
            let archived = std::fs::read(ws.state.join(format!("observations/{id}.json"))).unwrap();
            let recovered: String = serde_json::from_slice(&archived).unwrap();
            assert_eq!(&recovered, orig, "{label} exact recall mismatch");
        }
    }

    #[test]
    fn wave33_outlines_asyncapi_compose_tf_and_strict_tfvars_secret_isolation() {
        // 1. Secret-path & outline-path classification parity with `integrations/opencode.js`.
        for secret in [
            ".tfvars",
            "terraform.tfvars",
            "infra/prod.tfvars",
            "infra/secrets.auto.tfvars",
            "terraform.tfvars.json",
            "infra/secrets.auto.tfvars.json",
            "file:///workspace/infra/prod.tfvars",
            r"C:\repo\infra\secrets.auto.tfvars.json",
            "terraform.tfstate",
            "terraform.tfstate.backup",
            "infra/terraform.tfstate.d/prod/terraform.tfstate",
            "state/prod.tfstate",
            "state/prod.tfstate.backup",
            ".env",
            ".env.local",
            "deploy/.env-prod",
            "deploy/.env_staging",
            "config/prod.env",
            "certs/server.pem",
            "tls/private.key",
            ".npmrc",
            ".netrc",
            ".aws/credentials",
            ".ssh/id_ed25519",
        ] {
            assert!(is_secret_path(secret), "must classify as secret: {secret}");
            assert!(
                !is_outline_supported_path(secret),
                "must NEVER outline secret path: {secret}"
            );
        }
        for supported in [
            "asyncapi.yaml",
            "specs/events-asyncapi.yml",
            "docker-compose.yml",
            "docker-compose.yaml",
            "docker-compose.prod.yml",
            "compose.yml",
            "compose.yaml",
            "compose.override.yml",
            "infra/main.tf",
            "infra/network.tofu",
            "infra/terragrunt.hcl",
        ] {
            assert!(
                !is_secret_path(supported),
                "must not be secret: {supported}"
            );
            assert!(
                is_outline_supported_path(supported),
                "must outline Wave 31-4 path: {supported}"
            );
        }

        // 2. Build realistic >8 KiB Wave 31-4 fixtures (AsyncAPI 2.6 YAML, AsyncAPI 3.0 YAML,
        //    AsyncAPI 3.0 JSON, docker-compose.yml, compose.yaml, infra/main.tf) AND secret
        //    fixtures (.tfvars, *.auto.tfvars, *.tfvars.json, terraform.tfstate).
        let (_dir, ws) = workspace();
        let sticky = Mutex::new(StickyCache::default());

        let mut asyncapi_v2_yaml = String::from(
            "asyncapi: '2.6.0'\ninfo:\n  title: Billing Event Bus\n  version: 2.1.0\nchannels:\n",
        );
        for i in 0..34 {
            asyncapi_v2_yaml.push_str(&format!(
                "  billing/shard/{i:02}/settled:\n\
                 \x20   description: Settlement notifications for partition {i:02}\n\
                 \x20   publish:\n\
                 \x20     operationId: onShard{i:02}Settled\n\
                 \x20     summary: Consume shard {i:02} settlement event\n\
                 \x20     message:\n\
                 \x20       name: Shard{i:02}Settled\n\
                 \x20       payload:\n\
                 \x20         type: object\n\
                 \x20         properties:\n\
                 \x20           invoiceId:\n\
                 \x20             type: string\n\
                 \x20           amountCents:\n\
                 \x20             type: integer\n"
            ));
        }

        let mut asyncapi_v3_yaml = String::from(
            "asyncapi: 3.0.0\ninfo:\n  title: Orders Async API\n  version: 3.0.0\nchannels:\n",
        );
        for i in 0..28 {
            asyncapi_v3_yaml.push_str(&format!(
                "  orderEvents{i:02}:\n\
                 \x20   address: orders.v3.shard.{i:02}\n\
                 \x20   messages:\n\
                 \x20     orderCreated{i:02}:\n\
                 \x20       payload:\n\
                 \x20         type: object\n\
                 \x20         properties:\n\
                 \x20           orderId:\n\
                 \x20             type: string\n"
            ));
        }
        asyncapi_v3_yaml.push_str("operations:\n");
        for i in 0..28 {
            asyncapi_v3_yaml.push_str(&format!(
                "  sendOrderCreated{i:02}:\n\
                 \x20   action: send\n\
                 \x20   channel:\n\
                 \x20     $ref: '#/channels/orderEvents{i:02}'\n\
                 \x20   summary: Emit order created event for shard {i:02}\n"
            ));
        }

        let mut asyncapi_channels = serde_json::Map::new();
        let mut asyncapi_ops = serde_json::Map::new();
        for i in 0..24 {
            asyncapi_channels.insert(
                format!("paymentChannel{i:02}"),
                json!({
                    "address": format!("payments.events.{i:02}"),
                    "description": format!("Payment stream partition {i:02}"),
                    "messages": {
                        "settled": {
                            "payload": {
                                "type": "object",
                                "properties": {
                                    "paymentId": {"type": "string"},
                                    "cents": {"type": "integer"}
                                }
                            }
                        }
                    }
                }),
            );
            asyncapi_ops.insert(
                format!("receivePayment{i:02}"),
                json!({
                    "action": "receive",
                    "channel": {"$ref": format!("#/channels/paymentChannel{i:02}")},
                    "summary": format!("Process incoming payment on shard {i:02}")
                }),
            );
        }
        let asyncapi_v3_json = serde_json::to_string_pretty(&json!({
            "asyncapi": "3.0.0",
            "info": {"title": "Payments Stream", "version": "1.0.0"},
            "channels": asyncapi_channels,
            "operations": asyncapi_ops
        }))
        .unwrap();

        let mut compose_yml = String::from("services:\n");
        for i in 0..56 {
            compose_yml.push_str(&format!(
                "  svc_{i:02}:\n\
                 \x20   image: ghcr.io/acme/svc:2.{i}.0\n\
                 \x20   ports:\n\
                 \x20     - \"{}:8080\"\n\
                 \x20   depends_on:\n\
                 \x20     - postgres\n\
                 \x20   environment:\n\
                 \x20     LOG_LEVEL: info\n",
                8100 + i
            ));
        }

        let mut tf_main = String::new();
        for i in 0..52 {
            tf_main.push_str(&format!(
                "resource \"aws_sqs_queue\" \"orders_dlq_{i:02}\" {{\n\
                 \x20 name = \"acme-orders-dlq-{i:02}\"\n\
                 \x20 message_retention_seconds = 1209600\n\
                 \x20 tags = {{\n\
                 \x20   Service = \"orders\"\n\
                 \x20   Shard   = \"{i:02}\"\n\
                 \x20 }}\n\
                 }}\n\n"
            ));
        }

        let mut tfvars_hcl =
            String::from("region = \"us-east-1\"\ndb_password = \"SensitiveDbPass\"\n");
        let mut tfvars_json_map = serde_json::Map::new();
        tfvars_json_map.insert("region".into(), json!("us-east-1"));
        tfvars_json_map.insert("db_password".into(), json!("SensitiveJsonDbPass"));
        for i in 0..220 {
            tfvars_hcl.push_str(&format!(
                "secret_setting_{i:03} = \"internal_value_shard_{i:03}_east\"\n"
            ));
            tfvars_json_map.insert(
                format!("secret_setting_{i:03}"),
                json!(format!("internal_value_shard_{i:03}_east")),
            );
        }
        let tfvars_json =
            serde_json::to_string_pretty(&Value::Object(tfvars_json_map.clone())).unwrap();
        let tfvars_envelope = serde_json::to_string(&json!({
            "file_path": "infra/secrets.auto.tfvars",
            "content": tfvars_hcl
        }))
        .unwrap();
        let tfstate_json = serde_json::to_string_pretty(&json!({
            "version": 4,
            "terraform_version": "1.9.0",
            "outputs": tfvars_json_map
        }))
        .unwrap();

        for (label, s) in [
            ("asyncapi_v2_yaml", &asyncapi_v2_yaml),
            ("asyncapi_v3_yaml", &asyncapi_v3_yaml),
            ("asyncapi_v3_json", &asyncapi_v3_json),
            ("compose_yml", &compose_yml),
            ("tf_main", &tf_main),
            ("tfvars_hcl", &tfvars_hcl),
            ("tfvars_json", &tfvars_json),
            ("tfstate_json", &tfstate_json),
        ] {
            assert!(s.len() > 8_192, "{label} too small: {}", s.len());
        }

        // Turn 1: 5 safe Wave 31-4 reads + 5 secret reads (including envelope-wrapped auto.tfvars!).
        let t1 = json!({
            "model": "claude-opus-5-5",
            "messages": [
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "tu_a2", "name": "Read", "input": {"file_path": "asyncapi.yaml"}},
                    {"type": "tool_use", "id": "tu_a3y", "name": "Read", "input": {"file_path": "specs/orders-asyncapi.yml"}},
                    {"type": "tool_use", "id": "tu_a3j", "name": "Read", "input": {"file_path": "specs/payments-asyncapi.json"}},
                    {"type": "tool_use", "id": "tu_comp", "name": "Read", "input": {"file_path": "docker-compose.yml"}},
                    {"type": "tool_use", "id": "tu_tf", "name": "Read", "input": {"file_path": "infra/main.tf"}},
                    {"type": "tool_use", "id": "tu_tfvars", "name": "Read", "input": {"file_path": "infra/prod.tfvars"}},
                    {"type": "tool_use", "id": "tu_auto", "name": "Read", "input": {"file_path": "infra/secrets.auto.tfvars"}},
                    {"type": "tool_use", "id": "tu_tfvars_json", "name": "Read", "input": {"file_path": "infra/prod.tfvars.json"}},
                    {"type": "tool_use", "id": "tu_env_wrap", "name": "Read", "input": {}},
                    {"type": "tool_use", "id": "tu_state", "name": "Read", "input": {"file_path": "terraform.tfstate"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "tu_a2", "content": asyncapi_v2_yaml},
                    {"type": "tool_result", "tool_use_id": "tu_a3y", "content": asyncapi_v3_yaml},
                    {"type": "tool_result", "tool_use_id": "tu_a3j", "content": asyncapi_v3_json},
                    {"type": "tool_result", "tool_use_id": "tu_comp", "content": compose_yml},
                    {"type": "tool_result", "tool_use_id": "tu_tf", "content": tf_main},
                    {"type": "tool_result", "tool_use_id": "tu_tfvars", "content": tfvars_hcl},
                    {"type": "tool_result", "tool_use_id": "tu_auto", "content": tfvars_hcl},
                    {"type": "tool_result", "tool_use_id": "tu_tfvars_json", "content": tfvars_json},
                    {"type": "tool_result", "tool_use_id": "tu_env_wrap", "content": tfvars_envelope},
                    {"type": "tool_result", "tool_use_id": "tu_state", "content": tfstate_json}
                ]}
            ]
        });

        let r1 = compact_live_zone(
            &ws,
            &Body::parse(&serde_json::to_vec(&t1).unwrap()).unwrap(),
            &live_options(),
            Some(&sticky),
        )
        .expect("all 5 safe Wave 31-4 files must outline while all 5 secret files pass through");
        assert_eq!(r1.stats.results, 5);
        assert_eq!(
            r1.pending_sticky.len(),
            5,
            "ZERO secret files may enter StickyCache"
        );
        // Verify none of the pending sticky keys belong to the 5 secret calls.
        for (key, _) in &r1.pending_sticky {
            if let StickyLocator::CallId { call_id, .. } = &key.locator {
                assert!(
                    !matches!(
                        call_id.as_str(),
                        "tu_tfvars" | "tu_auto" | "tu_tfvars_json" | "tu_env_wrap" | "tu_state"
                    ),
                    "secret call_id `{call_id}` leaked into StickyCache"
                );
            }
        }

        let out1: Value = serde_json::from_slice(&r1.body).unwrap();
        let blocks = out1["messages"][1]["content"].as_array().unwrap();
        let safe_checks = [
            (
                0usize,
                "asyncapi.yaml",
                &asyncapi_v2_yaml,
                "onShard00Settled",
            ),
            (
                1,
                "specs/orders-asyncapi.yml",
                &asyncapi_v3_yaml,
                "sendOrderCreated00",
            ),
            (
                2,
                "specs/payments-asyncapi.json",
                &asyncapi_v3_json,
                "receivePayment00",
            ),
            (3, "docker-compose.yml", &compose_yml, "svc_00"),
            (4, "infra/main.tf", &tf_main, "aws_sqs_queue.orders_dlq_00"),
        ];
        let mut t1_wire = Vec::new();
        for (idx, path, orig, sym) in safe_checks {
            let compacted = blocks[idx]["content"].as_str().unwrap().to_owned();
            assert!(
                compacted.starts_with(&format!("[outline: {path} · ")),
                "{path} header mismatch:\n{compacted}"
            );
            assert!(
                compacted.contains(sym),
                "{path} missing `{sym}`:\n{compacted}"
            );
            assert!(
                compacted.contains(" --from A --to B · compacted "),
                "{compacted}"
            );
            let id = compacted
                .lines()
                .last()
                .unwrap()
                .strip_prefix("[justless recall ")
                .and_then(|s| s.split_once(" --from A --to B · compacted "))
                .expect("recall footer")
                .0;
            let archived = std::fs::read(ws.state.join(format!("observations/{id}.json"))).unwrap();
            let recovered: String = serde_json::from_slice(&archived).unwrap();
            assert_eq!(&recovered, orig, "{path} recall mismatch");
            t1_wire.push(compacted);
        }
        // All 5 secret reads passed through 100% byte-for-byte untouched!
        assert_eq!(blocks[5]["content"].as_str().unwrap(), tfvars_hcl);
        assert_eq!(blocks[6]["content"].as_str().unwrap(), tfvars_hcl);
        assert_eq!(blocks[7]["content"].as_str().unwrap(), tfvars_json);
        assert_eq!(blocks[8]["content"].as_str().unwrap(), tfvars_envelope);
        assert_eq!(blocks[9]["content"].as_str().unwrap(), tfstate_json);

        // Exactly 5 observation files were written — ZERO secret files archived!
        let obs_count = std::fs::read_dir(ws.state.join("observations"))
            .unwrap()
            .count();
        assert_eq!(obs_count, 5, "secret files must not write observations");

        // Turn 2: StickyCache replays ONLY the 5 safe outlines; all 5 secret reads stay untouched!
        sticky.lock().unwrap().commit_all(r1.pending_sticky);
        let mut t2 = t1.clone();
        t2["messages"]
            .as_array_mut()
            .unwrap()
            .push(json!({"role": "assistant", "content": "Reviewed configs."}));
        t2["messages"]
            .as_array_mut()
            .unwrap()
            .push(json!({"role": "user", "content": "Continue."}));
        let r2 = compact_live_zone(
            &ws,
            &Body::parse(&serde_json::to_vec(&t2).unwrap()).unwrap(),
            &live_options(),
            Some(&sticky),
        )
        .expect("Turn 2 must replay the 5 safe outlines");
        assert_eq!(r2.sticky_replayed, 5);
        assert_eq!(r2.stats.results, 0);
        let out2: Value = serde_json::from_slice(&r2.body).unwrap();
        for (idx, expected) in t1_wire.iter().enumerate() {
            assert_eq!(out2["messages"][1]["content"][idx]["content"], *expected);
        }
        assert_eq!(out2["messages"][1]["content"][5]["content"], tfvars_hcl);
        assert_eq!(out2["messages"][1]["content"][7]["content"], tfvars_json);

        // Gemini structured-object read of `infra/prod.tfvars.json` must ALSO pass through untouched!
        let gem_tfvars = json!({
            "contents": [
                {"role": "model", "parts": [
                    {"functionCall": {"id": "gem_tfvars", "name": "read_file", "args": {"file_path": "infra/prod.tfvars.json"}}}
                ]},
                {"role": "user", "parts": [
                    {"functionResponse": {"id": "gem_tfvars", "name": "read_file", "response": Value::Object(tfvars_json_map)}}
                ]}
            ]
        });
        assert!(
            compact_gemini_live_zone(
                &ws,
                &Body::parse(&serde_json::to_vec(&gem_tfvars).unwrap()).unwrap(),
                &live_options(),
                Some(&sticky),
            )
            .is_none(),
            "Gemini structured-object read of prod.tfvars.json must never compact or cache"
        );
    }

    #[test]
    fn wave33_devops_cloud_audit_views_and_bypass_flags_across_all_four_providers() {
        let (_dir, ws) = workspace();
        let sticky = Mutex::new(StickyCache::default());

        // Oversized (> 8 KiB) fixtures for all Wave 31-8 views.
        let mut helm_hist = String::from(
            "REVISION\tUPDATED                 \tSTATUS         \tCHART        \tAPP VERSION\tDESCRIPTION\n",
        );
        for r in 1..=105 {
            helm_hist.push_str(&format!(
                "{r:<8}\tMon Jan {:2} 10:00:00 2026\tsuperseded     \tapi-1.0.{:<5}\t1.0.{:<7}\tUpgrade complete for shard {r}\n",
                (r % 28) + 1,
                r,
                r
            ));
        }
        helm_hist.push_str(
            "106     \tTue Jan 28 14:22:00 2026\tfailed         \tapi-1.1.0    \t1.1.0      \tUpgrade \"api\" failed: deadline exceeded\n",
        );
        helm_hist.push_str(
            "107     \tThu Jan 30 09:12:00 2026\tdeployed       \tapi-1.1.1    \t1.1.1      \tUpgrade complete\n",
        );

        let mut helm_status = String::from(
            "NAME: billing\nLAST DEPLOYED: Thu Jan 30 09:12:00 2026\nNAMESPACE: prod\nSTATUS: deployed\nREVISION: 107\nRESOURCES:\n==> v1/Pod(related)\nNAME                             READY   STATUS             RESTARTS   AGE\n",
        );
        for i in 1..=115 {
            helm_status.push_str(&format!(
                "billing-api-7f9b8c-pod{i:03}        1/1     Running            0          2d\n"
            ));
        }
        helm_status.push_str(
            "billing-api-7f9b8c-bad99         0/1     CrashLoopBackOff   9          8m\n\nNOTES:\nService URL: https://billing.internal.example.com\n",
        );

        let mut compose_ps = String::from(
            "NAME                 IMAGE                  COMMAND                   SERVICE     CREATED       STATUS                       PORTS\n",
        );
        for i in 1..=80 {
            compose_ps.push_str(&format!(
                "shop-worker-{i:<3}      ghcr.io/acme/wrk:1.4   \"worker --queues=all\"     worker      3 hours ago   Up 3 hours (healthy)         8080/tcp\n"
            ));
        }
        compose_ps.push_str(
            "shop-migrate-1       ghcr.io/acme/api:1.4   \"./migrate up\"            migrate     6 min ago     Exited (1) 5 minutes ago\n",
        );

        let mut grun = String::from(
            "   SERVICE              REGION       URL                                              LAST DEPLOYED BY        LAST DEPLOYED AT\n",
        );
        for i in 1..=70 {
            grun.push_str(&format!(
                "✓  svc-edge-{i:03}         us-central1  https://svc-edge-{i:03}-abc-uc.a.run.app         deploy@acme.iam         2026-01-29T09:00:00Z\n"
            ));
        }
        grun.push_str(
            "!  svc-checkout-err     us-central1  https://svc-checkout-err-abc-uc.a.run.app      deploy@acme.iam         2026-01-29T09:05:00Z\n",
        );

        let mut az_ca = String::from(
            "Name               Location    ResourceGroup    ProvisioningState    RunningStatus    Fqdn\n\
             -----------------  ----------  ---------------  -------------------  ---------------  ----------------------------------------------------------\n",
        );
        for i in 1..=70 {
            az_ca.push_str(&format!(
                "ca-worker-{i:03}      eastus      rg-prod          Succeeded            Running          ca-worker-{i:03}.eastus.azurecontainerapps.io\n"
            ));
        }
        az_ca.push_str(
            "ca-jobs-stopped    eastus      rg-prod          Succeeded            Stopped          ca-jobs-stopped.eastus.azurecontainerapps.io\n",
        );

        let mut pip_raw = String::from(
            "Found 65 known vulnerabilities in 65 packages\n\
             Name             Version  ID                  Fix Versions  Aliases         Description\n\
             ---------------- -------- ------------------- ------------- --------------- --------------------------------------------------------------------\n\
             cryptography     41.0.3   PYSEC-2023-254      41.0.6        CVE-2023-49083  NULL-dereference when loading PKCS7 certificates\n",
        );
        for i in 0..64 {
            pip_raw.push_str(&format!(
                "urllib3-{i:02}       1.26.{:<2}  GHSA-aaaa-bbbb-{i:04} 1.26.19       CVE-2024-{i:05}   Proxy header leak across cross-origin redirects in urllib3\n",
                i % 20
            ));
        }

        let mut ba_raw = String::new();
        for i in 0..45 {
            ba_raw.push_str(&format!(
                "Name: lowgem-{i:02}\nVersion: 1.0.{i}\nAdvisory: CVE-2024-10{i:02}\nCriticality: Low\nURL: https://example.test/adv/{i}\nTitle: Minor low-impact disclosure in lowgem-{i:02}\nSolution: upgrade to >= 1.0.99\n\n"
            ));
        }
        ba_raw.push_str(
            "Name: rack\nVersion: 2.2.6\nCVE: CVE-2024-99999\nCriticality: Critical\nTitle: RCE in Rack\nSolution: upgrade to >= 2.2.9\n\nVulnerabilities found!\n",
        );

        let pip_json_raw = serde_json::to_string_pretty(&json!({
            "dependencies": (0..180).map(|i| json!({"name": format!("pkg-{i:03}"), "version": "1.0.0", "vulns": []})).collect::<Vec<_>>()
        })).unwrap();

        for (label, s) in [
            ("helm_hist", &helm_hist),
            ("helm_status", &helm_status),
            ("compose_ps", &compose_ps),
            ("grun", &grun),
            ("az_ca", &az_ca),
            ("pip_raw", &pip_raw),
            ("ba_raw", &ba_raw),
            ("pip_json_raw", &pip_json_raw),
        ] {
            assert!(s.len() > 8_192, "{label} too small: {}", s.len());
        }

        // 1. Anthropic: Wave 31-8 display views compact cleanly, while attached short flags
        //    (`-fjson`, `-Fjson`, `-lu`, `--fix`, `update`, `-ojson`, `--format json`) pass through UNCOMPACTED!
        let anth = json!({
            "model": "claude-opus-5-5",
            "messages": [
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "tu_hh", "name": "Bash", "input": {"command": "helm history api"}},
                    {"type": "tool_use", "id": "tu_hs", "name": "Bash", "input": {"command": "helm status billing --show-resources"}},
                    {"type": "tool_use", "id": "tu_cps", "name": "Bash", "input": {"command": "docker compose ps -a"}},
                    {"type": "tool_use", "id": "tu_grun", "name": "Bash", "input": {"command": "gcloud run services list"}},
                    {"type": "tool_use", "id": "tu_azca", "name": "Bash", "input": {"command": "az containerapp list -o table"}},
                    {"type": "tool_use", "id": "tu_pip_fjson", "name": "Bash", "input": {"command": "pip-audit -fjson"}},
                    {"type": "tool_use", "id": "tu_pip_fix", "name": "Bash", "input": {"command": "pip-audit --fix"}},
                    {"type": "tool_use", "id": "tu_ba_lu", "name": "Bash", "input": {"command": "bundle-audit check -lu"}},
                    {"type": "tool_use", "id": "tu_ba_Fjson", "name": "Bash", "input": {"command": "bundle exec bundle audit -Fjson"}},
                    {"type": "tool_use", "id": "tu_ba_upd", "name": "Bash", "input": {"command": "bundle-audit update"}},
                    {"type": "tool_use", "id": "tu_hh_ojson", "name": "Bash", "input": {"command": "helm history api -ojson"}},
                    {"type": "tool_use", "id": "tu_cps_json", "name": "Bash", "input": {"command": "docker compose ps --format json"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "tu_hh", "content": helm_hist},
                    {"type": "tool_result", "tool_use_id": "tu_hs", "content": helm_status},
                    {"type": "tool_result", "tool_use_id": "tu_cps", "content": compose_ps},
                    {"type": "tool_result", "tool_use_id": "tu_grun", "content": grun},
                    {"type": "tool_result", "tool_use_id": "tu_azca", "content": az_ca},
                    {"type": "tool_result", "tool_use_id": "tu_pip_fjson", "content": pip_json_raw},
                    {"type": "tool_result", "tool_use_id": "tu_pip_fix", "content": pip_raw},
                    {"type": "tool_result", "tool_use_id": "tu_ba_lu", "content": ba_raw},
                    {"type": "tool_result", "tool_use_id": "tu_ba_Fjson", "content": pip_json_raw},
                    {"type": "tool_result", "tool_use_id": "tu_ba_upd", "content": ba_raw},
                    {"type": "tool_result", "tool_use_id": "tu_hh_ojson", "content": pip_json_raw},
                    {"type": "tool_result", "tool_use_id": "tu_cps_json", "content": pip_json_raw}
                ]}
            ]
        });
        let ra = compact_live_zone(
            &ws,
            &Body::parse(&serde_json::to_vec(&anth).unwrap()).unwrap(),
            &live_options(),
            Some(&sticky),
        )
        .expect("5 Wave 31-8 display views must compact while 7 bypass commands pass through");
        assert_eq!(ra.stats.results, 5);
        assert_eq!(ra.pending_sticky.len(), 5);
        let out_a: Value = serde_json::from_slice(&ra.body).unwrap();
        let ab = out_a["messages"][1]["content"].as_array().unwrap();
        for (idx, prefix, needle) in [
            (0usize, "helm history:", "#106  failed"),
            (1, "helm status: billing", "CrashLoopBackOff"),
            (2, "docker compose ps:", "shop-migrate-1 (migrate)"),
            (3, "gcloud run services list:", "svc-checkout-err"),
            (4, "az containerapp list:", "ca-jobs-stopped"),
        ] {
            let s = ab[idx]["content"].as_str().unwrap();
            assert!(
                s.starts_with(prefix) && s.contains(needle),
                "idx {idx}:\n{s}"
            );
            assert!(
                s.contains("[L") && !s.contains("[stdout:"),
                "idx {idx}:\n{s}"
            );
        }
        // All 7 bypass commands passed through 100% UNCOMPACTED!
        assert_eq!(ab[5]["content"].as_str().unwrap(), pip_json_raw);
        assert_eq!(ab[6]["content"].as_str().unwrap(), pip_raw);
        assert_eq!(ab[7]["content"].as_str().unwrap(), ba_raw);
        assert_eq!(ab[8]["content"].as_str().unwrap(), pip_json_raw);
        assert_eq!(ab[9]["content"].as_str().unwrap(), ba_raw);
        assert_eq!(ab[10]["content"].as_str().unwrap(), pip_json_raw);
        assert_eq!(ab[11]["content"].as_str().unwrap(), pip_json_raw);

        // 2. OpenAI Chat Completions: `docker-compose ps` + `uv run --frozen pip-audit`
        let oai_chat = json!({
            "model": "gpt-4o",
            "messages": [
                {"role": "user", "content": "Check stack."},
                {"role": "assistant", "tool_calls": [
                    {"id": "c_cps", "type": "function", "function": {"name": "shell", "arguments": "{\"command\":\"docker-compose ps -a\"}"}},
                    {"id": "c_pip", "type": "function", "function": {"name": "shell", "arguments": "{\"command\":\"uv run --frozen pip-audit\"}"}},
                    {"id": "c_bypass", "type": "function", "function": {"name": "shell", "arguments": "{\"command\":\"uv run pip-audit --fix\"}"}}
                ]},
                {"role": "tool", "tool_call_id": "c_cps", "content": compose_ps},
                {"role": "tool", "tool_call_id": "c_pip", "content": pip_raw},
                {"role": "tool", "tool_call_id": "c_bypass", "content": pip_raw}
            ]
        });
        let rc = compact_openai_chat_live_zone(
            &ws,
            &Body::parse(&serde_json::to_vec(&oai_chat).unwrap()).unwrap(),
            &live_options(),
            Some(&sticky),
        )
        .expect("OpenAI Chat Wave 31-8 views compact");
        assert_eq!(rc.stats.results, 2);
        let out_c: Value = serde_json::from_slice(&rc.body).unwrap();
        let c_cps = out_c["messages"][2]["content"].as_str().unwrap();
        let c_pip = out_c["messages"][3]["content"].as_str().unwrap();
        assert!(
            c_cps.starts_with("docker compose ps:") && !c_cps.contains("[stdout:"),
            "{c_cps}"
        );
        assert!(
            c_pip.starts_with("pip-audit:") && !c_pip.contains("[stdout:"),
            "{c_pip}"
        );
        assert_eq!(out_c["messages"][4]["content"].as_str().unwrap(), pip_raw);

        // 3. OpenAI Responses (stateful delta `previous_response_id` -> hintless content detection!)
        let oai_delta = json!({
            "model": "o3",
            "previous_response_id": "resp_prev_01",
            "input": [
                {"type": "function_call_output", "call_id": "fc_hh", "output": helm_hist},
                {"type": "function_call_output", "call_id": "fc_cps", "output": compose_ps}
            ]
        });
        let rd = compact_openai_responses_live_zone(
            &ws,
            &Body::parse(&serde_json::to_vec(&oai_delta).unwrap()).unwrap(),
            &live_options(),
            Some(&sticky),
        )
        .expect("OpenAI Responses stateful delta compacts via hintless detection");
        assert_eq!(rd.stats.results, 2);
        let out_d: Value = serde_json::from_slice(&rd.body).unwrap();
        assert!(
            out_d["input"][0]["output"]
                .as_str()
                .unwrap()
                .starts_with("helm history:")
                && !out_d["input"][0]["output"]
                    .as_str()
                    .unwrap()
                    .contains("[stdout:")
        );
        assert!(
            out_d["input"][1]["output"]
                .as_str()
                .unwrap()
                .starts_with("docker compose ps:")
                && !out_d["input"][1]["output"]
                    .as_str()
                    .unwrap()
                    .contains("[stdout:")
        );

        // 4. Google Gemini `:generateContent`
        let gem = json!({
            "contents": [
                {"role": "model", "parts": [
                    {"functionCall": {"id": "g_hs", "name": "run_shell", "args": {"command": "helm status billing"}}},
                    {"functionCall": {"id": "g_ba", "name": "run_shell", "args": {"command": "bundle exec bundle audit"}}},
                    {"functionCall": {"id": "g_ba_lu", "name": "run_shell", "args": {"command": "bundle-audit check -lu"}}}
                ]},
                {"role": "user", "parts": [
                    {"functionResponse": {"id": "g_hs", "name": "run_shell", "response": {"output": helm_status}}},
                    {"functionResponse": {"id": "g_ba", "name": "run_shell", "response": {"output": ba_raw}}},
                    {"functionResponse": {"id": "g_ba_lu", "name": "run_shell", "response": {"output": ba_raw}}}
                ]}
            ]
        });
        let rg = compact_gemini_live_zone(
            &ws,
            &Body::parse(&serde_json::to_vec(&gem).unwrap()).unwrap(),
            &live_options(),
            Some(&sticky),
        )
        .expect("Gemini Wave 31-8 views compact while -lu passes through");
        assert_eq!(rg.stats.results, 2);
        let out_g: Value = serde_json::from_slice(&rg.body).unwrap();
        let g_hs = out_g["contents"][1]["parts"][0]["functionResponse"]["response"]["output"]
            .as_str()
            .unwrap();
        let g_ba = out_g["contents"][1]["parts"][1]["functionResponse"]["response"]["output"]
            .as_str()
            .unwrap();
        let g_lu = out_g["contents"][1]["parts"][2]["functionResponse"]["response"]["output"]
            .as_str()
            .unwrap();
        assert!(
            g_hs.starts_with("helm status: billing") && !g_hs.contains("[stdout:"),
            "{g_hs}"
        );
        assert!(
            g_ba.starts_with("bundle-audit:") && !g_ba.contains("[stdout:"),
            "{g_ba}"
        );
        assert_eq!(
            g_lu, ba_raw,
            "bundle-audit check -lu must pass through uncompacted"
        );
    }

    #[test]
    fn provider_block_resilience_anthropic_thinking_openai_reasoning_gemini_thought_signature() {
        let (_dir, ws) = workspace();
        let sticky = Mutex::new(StickyCache::default());
        let big_json = large_json_array();
        let big_log = large_structured_log();

        // 1. Anthropic: `thinking` (`signature`) + `redacted_thinking` (`data`) + multi-point
        //    `cache_control` (system, tools, prior turn, earlier block in final turn, sliding Turn 2).
        let anth_t1 = json!({
            "model": "claude-opus-5-5",
            "thinking": {"type": "enabled", "budget_tokens": 8192},
            "system": [{"type": "text", "text": "Be precise.", "cache_control": {"type": "ephemeral", "ttl": "1h"}}],
            "tools": [{"name": "Bash", "input_schema": {"type": "object"}, "cache_control": {"type": "ephemeral"}}],
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": "Check cluster."}]},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "Inspecting health first.", "signature": "sig_exact_anth_001"},
                    {"type": "redacted_thinking", "data": "opaque_redacted_payload_001=="},
                    {"type": "tool_use", "id": "tu_cc_guard", "name": "Bash", "input": {"command": "curl /a"}},
                    {"type": "tool_use", "id": "tu_live_1", "name": "Bash", "input": {"command": "curl /b"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "tu_cc_guard", "content": big_json, "cache_control": {"type": "ephemeral"}},
                    {"type": "tool_result", "tool_use_id": "tu_live_1", "content": big_log}
                ]}
            ]
        });
        let ra1 = compact_live_zone(
            &ws,
            &Body::parse(&serde_json::to_vec(&anth_t1).unwrap()).unwrap(),
            &live_options(),
            Some(&sticky),
        )
        .expect("block after cache_control must compact");
        assert_eq!(ra1.stats.results, 1);
        let out_a1: Value = serde_json::from_slice(&ra1.body).unwrap();
        assert_eq!(out_a1["thinking"], anth_t1["thinking"]);
        assert_eq!(out_a1["system"], anth_t1["system"]);
        assert_eq!(out_a1["tools"], anth_t1["tools"]);
        assert_eq!(out_a1["messages"][1], anth_t1["messages"][1]);
        assert_eq!(
            out_a1["messages"][2]["content"][0], anth_t1["messages"][2]["content"][0],
            "cache_control-protected tool_result must stay byte-identical"
        );
        let compacted_live_1 = out_a1["messages"][2]["content"][1]["content"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(
            compacted_live_1.contains("[justless recall "),
            "{compacted_live_1}"
        );

        // Turn 2: `cache_control` slides onto `tu_live_1`, new `thinking` + `redacted_thinking`
        // added -> StickyCache replays `tu_live_1` verbatim while preserving ALL thinking blocks & cache_control!
        sticky.lock().unwrap().commit_all(ra1.pending_sticky);
        let anth_t2 = json!({
            "model": "claude-opus-5-5",
            "thinking": {"type": "enabled", "budget_tokens": 8192},
            "system": anth_t1["system"],
            "tools": anth_t1["tools"],
            "messages": [
                anth_t1["messages"][0],
                anth_t1["messages"][1],
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "tu_cc_guard", "content": big_json},
                    {"type": "tool_result", "tool_use_id": "tu_live_1", "content": big_log, "cache_control": {"type": "ephemeral"}}
                ]},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "Root cause isolated.", "signature": "sig_exact_anth_002"},
                    {"type": "redacted_thinking", "data": "opaque_redacted_payload_002=="},
                    {"type": "tool_use", "id": "tu_live_2", "name": "Bash", "input": {"command": "curl /c"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "tu_live_2", "content": big_json}
                ]}
            ]
        });
        let ra2 = compact_live_zone(
            &ws,
            &Body::parse(&serde_json::to_vec(&anth_t2).unwrap()).unwrap(),
            &live_options(),
            Some(&sticky),
        )
        .expect("Turn 2 replays tu_live_1 and compacts tu_live_2");
        assert_eq!(ra2.sticky_replayed, 1);
        assert_eq!(ra2.stats.results, 1);
        let out_a2: Value = serde_json::from_slice(&ra2.body).unwrap();
        assert_eq!(out_a2["messages"][1], anth_t2["messages"][1]);
        assert_eq!(out_a2["messages"][3], anth_t2["messages"][3]);
        assert_eq!(
            out_a2["messages"][2]["content"][1]["content"]
                .as_str()
                .unwrap(),
            compacted_live_1
        );
        assert_eq!(
            out_a2["messages"][2]["content"][1]["cache_control"],
            json!({"type": "ephemeral"})
        );

        // 2. OpenAI Responses: `reasoning` items (`encrypted_content` + `summary`) preserved verbatim
        //    across Turn 1 -> Turn 2; trailing `reasoning` blocks prior compaction; empty `previous_response_id` fails closed.
        let resp_t1 = json!({
            "model": "o3",
            "input": [
                {"type": "message", "role": "user", "content": "Inspect build."},
                {"type": "reasoning", "id": "rs_01", "status": "completed", "summary": [{"type": "summary_text", "text": "Checking output"}], "encrypted_content": "enc_reasoning_blob_001=="},
                {"type": "function_call", "call_id": "fc_r1", "name": "shell", "arguments": "{\"command\":\"curl /metrics\"}"},
                {"type": "function_call_output", "call_id": "fc_r1", "output": big_json}
            ]
        });
        let rr1 = compact_openai_responses_live_zone(
            &ws,
            &Body::parse(&serde_json::to_vec(&resp_t1).unwrap()).unwrap(),
            &live_options(),
            Some(&sticky),
        )
        .expect("Responses Turn 1 compacts paired function_call_output");
        let out_r1: Value = serde_json::from_slice(&rr1.body).unwrap();
        assert_eq!(
            out_r1["input"][1], resp_t1["input"][1],
            "reasoning item must be verbatim"
        );
        assert_eq!(
            out_r1["input"][2], resp_t1["input"][2],
            "function_call must be verbatim"
        );
        let r1_compacted = out_r1["input"][3]["output"].as_str().unwrap().to_owned();
        sticky.lock().unwrap().commit_all(rr1.pending_sticky);

        let mut resp_t2 = resp_t1.clone();
        resp_t2["input"].as_array_mut().unwrap().push(json!({
            "type": "reasoning",
            "id": "rs_02",
            "status": "completed",
            "summary": [{"type": "summary_text", "text": "Digging into logs"}],
            "encrypted_content": "enc_reasoning_blob_002=="
        }));
        resp_t2["input"].as_array_mut().unwrap().push(json!({
            "type": "function_call",
            "call_id": "fc_r2",
            "name": "shell",
            "arguments": "{\"command\":\"docker logs api\"}"
        }));
        resp_t2["input"].as_array_mut().unwrap().push(json!({
            "type": "function_call_output",
            "call_id": "fc_r2",
            "output": big_log
        }));
        let rr2 = compact_openai_responses_live_zone(
            &ws,
            &Body::parse(&serde_json::to_vec(&resp_t2).unwrap()).unwrap(),
            &live_options(),
            Some(&sticky),
        )
        .expect("Responses Turn 2 replays fc_r1 and compacts fc_r2");
        assert_eq!(rr2.sticky_replayed, 1);
        assert_eq!(rr2.stats.results, 1);
        let out_r2: Value = serde_json::from_slice(&rr2.body).unwrap();
        assert_eq!(out_r2["input"][1], resp_t2["input"][1]);
        assert_eq!(out_r2["input"][3]["output"].as_str().unwrap(), r1_compacted);
        assert_eq!(out_r2["input"][4], resp_t2["input"][4]);
        assert_eq!(out_r2["input"][5], resp_t2["input"][5]);

        // Empty `previous_response_id: ""` must NOT enable single-item delta compaction.
        let empty_prev = json!({
            "model": "o3",
            "previous_response_id": "",
            "input": [{"type": "function_call_output", "call_id": "fc_solo", "output": big_json}]
        });
        assert!(
            compact_openai_responses_live_zone(
                &ws,
                &Body::parse(&serde_json::to_vec(&empty_prev).unwrap()).unwrap(),
                &live_options(),
                None,
            )
            .is_none()
        );

        // Trailing `reasoning` item AFTER `function_call_output` protects earlier output from live mutation.
        let trailing_reasoning = json!({
            "model": "o3",
            "input": [
                {"type": "message", "role": "user", "content": "Go."},
                {"type": "function_call", "call_id": "fc_x", "name": "shell", "arguments": "{}"},
                {"type": "function_call_output", "call_id": "fc_x", "output": big_json},
                {"type": "reasoning", "id": "rs_tail", "encrypted_content": "enc_tail"}
            ]
        });
        assert!(
            compact_openai_responses_live_zone(
                &ws,
                &Body::parse(&serde_json::to_vec(&trailing_reasoning).unwrap()).unwrap(),
                &live_options(),
                None,
            )
            .is_none()
        );

        // 3. Google Gemini: `thought: true` + `thoughtSignature` on `model` parts AND a
        //    `thoughtSignature` part inside the final turn protects everything before it while
        //    preserving FIFO pairing for parts strictly after it!
        let gem_req = json!({
            "contents": [
                {"role": "model", "parts": [
                    {"thought": true, "text": "Inspecting first and second results."},
                    {"thoughtSignature": "sig_gem_model_001", "functionCall": {"name": "read_file", "args": {"file_path": "src/first.rs"}}},
                    {"thought_signature": "sig_gem_model_002", "functionCall": {"name": "read_file", "args": {"file_path": "src/second.rs"}}}
                ]},
                {"role": "user", "parts": [
                    {"functionResponse": {"name": "read_file", "response": {"content": large_rust_source()}}},
                    {"thought": true, "text": "signed boundary", "thoughtSignature": "sig_gem_mid_003"},
                    {"functionResponse": {"name": "read_file", "response": {"content": large_rust_source()}, "parts": [{"inlineData": {"mimeType": "image/png", "data": "AA=="}}]}}
                ]}
            ]
        });
        let rg = compact_gemini_live_zone(
            &ws,
            &Body::parse(&serde_json::to_vec(&gem_req).unwrap()).unwrap(),
            &live_options(),
            Some(&sticky),
        )
        .expect("part strictly after thoughtSignature should compact with aligned FIFO pairing");
        assert_eq!(rg.stats.results, 1);
        let out_g: Value = serde_json::from_slice(&rg.body).unwrap();
        assert_eq!(out_g["contents"][0], gem_req["contents"][0]);
        assert_eq!(
            out_g["contents"][1]["parts"][0], gem_req["contents"][1]["parts"][0],
            "functionResponse BEFORE thoughtSignature in final turn must stay byte-identical"
        );
        assert_eq!(
            out_g["contents"][1]["parts"][1], gem_req["contents"][1]["parts"][1],
            "thoughtSignature part must stay byte-identical"
        );
        assert_eq!(
            out_g["contents"][1]["parts"][2]["functionResponse"]["parts"],
            gem_req["contents"][1]["parts"][2]["functionResponse"]["parts"],
            "multimodal sibling functionResponse.parts must stay byte-identical"
        );
        let second_out =
            out_g["contents"][1]["parts"][2]["functionResponse"]["response"]["content"]
                .as_str()
                .unwrap();
        assert!(
            second_out.starts_with("[outline: src/second.rs · "),
            "FIFO call context must align to src/second.rs after skipped protected part:\n{second_out}"
        );
    }

    #[test]
    fn wave34_outlines_makefile_package_json_k8s_and_strict_k8s_secret_isolation() {
        let (_dir, ws) = workspace();
        let sticky = Mutex::new(StickyCache::default());

        // 1. Large `Makefile` (> 8 KiB)
        let mut makefile = String::from(
            ".PHONY: all build test lint fmt check clean deploy\n\n\
             APP_NAME := billing-service\n\
             GO_FLAGS := -race -count=1\n\
             REGISTRY := ghcr.io/acme\n\n",
        );
        for i in 0..50 {
            makefile.push_str(&format!(
                "service-target-{i:02}: build\n\
                 \t@echo \"Running workflow step {i:02} for $(APP_NAME)\"\n\
                 \t@cargo check --package service_{i:02} --all-targets\n\
                 \t@cargo test --package service_{i:02} --lib -- --nocapture\n\n"
            ));
        }

        // 2. Large `package.json` (> 8 KiB) — raw and line-numbered
        let mut scripts_map = serde_json::Map::new();
        scripts_map.insert("dev".into(), json!("vite --port 3000"));
        scripts_map.insert("build".into(), json!("tsc -b && vite build"));
        scripts_map.insert("test".into(), json!("vitest run"));
        scripts_map.insert("lint".into(), json!("oxlint --deny-warnings src"));
        for i in 0..22 {
            scripts_map.insert(
                format!("codegen:module-{i:02}"),
                json!(format!("tsx scripts/codegen.ts --module mod-{i:02}")),
            );
        }
        let mut deps_map = serde_json::Map::new();
        let mut dev_deps_map = serde_json::Map::new();
        for i in 0..95 {
            deps_map.insert(
                format!("@acme/runtime-pkg-{i:03}"),
                json!(format!("^{}.2.0", i % 5 + 1)),
            );
            dev_deps_map.insert(
                format!("@acme/tooling-pkg-{i:03}"),
                json!(format!("^{}.0.1", i % 4 + 1)),
            );
        }
        let package_json = serde_json::to_string_pretty(&json!({
            "name": "@acme/web-console",
            "version": "4.2.0",
            "private": true,
            "type": "module",
            "packageManager": "pnpm@9.15.0",
            "workspaces": ["apps/*", "packages/*"],
            "exports": {
                ".": {"types": "./dist/index.d.ts", "import": "./dist/index.js"},
                "./client": {"types": "./dist/client.d.ts", "import": "./dist/client.js"}
            },
            "scripts": Value::Object(scripts_map),
            "dependencies": Value::Object(deps_map),
            "devDependencies": Value::Object(dev_deps_map)
        }))
        .unwrap();
        let package_json_guttered: String = package_json
            .lines()
            .enumerate()
            .map(|(i, l)| format!("{:>5}→{l}\n", i + 1))
            .collect();

        // 3. Multi-doc non-secret Kubernetes manifest (Deployment + Service + HPA + Deployments,
        //    intentionally referencing secrets by `secretKeyRef`/`secretName` which MUST still outline!)
        let mut k8s_stack = String::from(
            "\
apiVersion: apps/v1
kind: Deployment
metadata:
  name: billing-api
  namespace: prod
spec:
  replicas: 3
  selector:
    matchLabels:
      app: billing-api
  template:
    metadata:
      labels:
        app: billing-api
    spec:
      imagePullSecrets:
        - name: regcred
      containers:
        - name: api
          image: ghcr.io/acme/billing-api:2.4.0
          ports:
            - containerPort: 8080
          env:
            - name: DB_URL
              valueFrom:
                secretKeyRef:
                  name: billing-db-creds
                  key: url
---
apiVersion: v1
kind: Service
metadata:
  name: billing-api
  namespace: prod
spec:
  type: ClusterIP
  ports:
    - port: 80
      targetPort: 8080
---
apiVersion: autoscaling/v2
kind: HorizontalPodAutoscaler
metadata:
  name: billing-api
  namespace: prod
spec:
  scaleTargetRef:
    apiVersion: apps/v1
    kind: Deployment
    name: billing-api
  minReplicas: 2
  maxReplicas: 12
",
        );
        for i in 0..32 {
            k8s_stack.push_str(&format!(
                "\
---
apiVersion: apps/v1
kind: Deployment
metadata:
  name: worker-shard-{i:02}
  namespace: prod
spec:
  replicas: 2
  template:
    spec:
      containers:
        - name: worker
          image: ghcr.io/acme/worker:2.4.{i}
          ports:
            - containerPort: 90{i:02}
"
            ));
        }

        // 4. Secret Kubernetes manifests (ALL MUST FAIL OPEN: zero leak, zero observations, zero StickyCache!)
        let secret_sentinel = ["K8S_SECRET_", "RAW_VAL_", "DO_NOT_LEAK"].concat();
        let mut k8s_secret = String::from(
            "\
apiVersion: v1
kind: Secret
metadata:
  name: billing-db-creds
  namespace: prod
type: Opaque
stringData:
",
        );
        for i in 0..170 {
            k8s_secret.push_str(&format!(
                "  CRED_ENTRY_{i:03}: \"{secret_sentinel}_entry_{i:03}_padding_value\"\n"
            ));
        }

        let mut k8s_ext_secret = String::from(
            "\
apiVersion: external-secrets.io/v1beta1
kind: ExternalSecret
metadata:
  name: billing-ext-creds
  namespace: prod
spec:
  refreshInterval: 1h
  data:
",
        );
        for i in 0..140 {
            k8s_ext_secret.push_str(&format!(
                "    - secretKey: KEY_{i:03}\n      remoteRef:\n        key: vault/prod/{secret_sentinel}_{i:03}\n"
            ));
        }

        let mut k8s_sealed_secret = String::from(
            "\
apiVersion: bitnami.com/v1alpha1
kind: SealedSecret
metadata:
  name: billing-sealed
  namespace: prod
spec:
  encryptedData:
",
        );
        for i in 0..170 {
            k8s_sealed_secret.push_str(&format!(
                "    SEALED_{i:03}: \"{secret_sentinel}_sealed_cipher_{i:03}\"\n"
            ));
        }

        let k8s_mixed_with_secret = format!("{k8s_stack}\n---\n{k8s_secret}");
        let k8s_secret_guttered: String = k8s_secret
            .lines()
            .enumerate()
            .map(|(i, l)| format!("{:>4}→{l}\n", i + 1))
            .collect();
        let k8s_secret_flow = format!(
            "{{apiVersion: v1, kind: Secret, metadata: {{name: flow-creds}}, stringData: {{{}}}}}",
            (0..185)
                .map(|i| format!("K_{i:03}: \"{secret_sentinel}_flow_{i:03}\""))
                .collect::<Vec<_>>()
                .join(", ")
        );
        let k8s_secret_envelope = serde_json::to_string(&json!({
            "file_path": "k8s/app-creds.yaml",
            "content": k8s_secret
        }))
        .unwrap();
        let mut k8s_secret_json_data = serde_json::Map::new();
        for i in 0..185 {
            k8s_secret_json_data.insert(
                format!("SECRET_KEY_{i:03}"),
                json!(format!("{secret_sentinel}_json_{i:03}")),
            );
        }
        let k8s_secret_json_obj = json!({
            "apiVersion": "v1",
            "kind": "Secret",
            "metadata": {"name": "billing-db-creds", "namespace": "prod"},
            "stringData": Value::Object(k8s_secret_json_data.clone())
        });
        let k8s_secret_json_str = serde_json::to_string_pretty(&k8s_secret_json_obj).unwrap();

        for (label, s) in [
            ("Makefile", &makefile),
            ("package.json", &package_json),
            ("k8s_stack", &k8s_stack),
            ("k8s_secret", &k8s_secret),
            ("k8s_ext_secret", &k8s_ext_secret),
            ("k8s_sealed_secret", &k8s_sealed_secret),
            ("k8s_secret_flow", &k8s_secret_flow),
            ("k8s_secret_json_str", &k8s_secret_json_str),
        ] {
            assert!(s.len() > 8_192, "{label} too small: {}", s.len());
        }

        // Defense-in-depth: direct outline calls on K8s secret payloads MUST return None.
        assert!(compact_source_outline("k8s/secret.yaml", &k8s_secret, 4096, &ws.root).is_none());
        assert!(compact_source_outline("k8s/ext.yaml", &k8s_ext_secret, 4096, &ws.root).is_none());
        assert!(
            compact_source_outline("k8s/sealed.yaml", &k8s_sealed_secret, 4096, &ws.root).is_none()
        );
        assert!(
            compact_source_outline("k8s/mixed.yaml", &k8s_mixed_with_secret, 4096, &ws.root)
                .is_none()
        );

        // Turn 1: 5 safe Wave 34 outlines + 8 K8s Secret variants in one Anthropic request.
        let t1 = json!({
            "model": "claude-opus-5-5",
            "messages": [
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "tu_mk", "name": "Read", "input": {"file_path": "Makefile"}},
                    {"type": "tool_use", "id": "tu_gmk", "name": "Read", "input": {"file_path": "mk/rules.mk"}},
                    {"type": "tool_use", "id": "tu_pkg", "name": "Read", "input": {"file_path": "package.json"}},
                    {"type": "tool_use", "id": "tu_pkg_g", "name": "Read", "input": {"file_path": "apps/web/package.json"}},
                    {"type": "tool_use", "id": "tu_k8s", "name": "Read", "input": {"file_path": "k8s/stack.yaml"}},
                    {"type": "tool_use", "id": "tu_sec_1", "name": "Read", "input": {"file_path": "k8s/db-secret.yaml"}},
                    {"type": "tool_use", "id": "tu_sec_2", "name": "Read", "input": {"file_path": "k8s/ext-secret.yaml"}},
                    {"type": "tool_use", "id": "tu_sec_3", "name": "Read", "input": {"file_path": "k8s/sealed-secret.yaml"}},
                    {"type": "tool_use", "id": "tu_sec_4", "name": "Read", "input": {"file_path": "k8s/mixed.yaml"}},
                    {"type": "tool_use", "id": "tu_sec_5", "name": "Read", "input": {"file_path": "k8s/gutter-secret.yaml"}},
                    {"type": "tool_use", "id": "tu_sec_6", "name": "Read", "input": {"file_path": "k8s/flow-secret.yaml"}},
                    {"type": "tool_use", "id": "tu_sec_7", "name": "Read", "input": {"file_path": "k8s/app-creds.yaml"}},
                    {"type": "tool_use", "id": "tu_sec_8", "name": "Bash", "input": {"command": "cat k8s/db-secret.json"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "tu_mk", "content": makefile},
                    {"type": "tool_result", "tool_use_id": "tu_gmk", "content": makefile},
                    {"type": "tool_result", "tool_use_id": "tu_pkg", "content": package_json},
                    {"type": "tool_result", "tool_use_id": "tu_pkg_g", "content": package_json_guttered},
                    {"type": "tool_result", "tool_use_id": "tu_k8s", "content": k8s_stack},
                    {"type": "tool_result", "tool_use_id": "tu_sec_1", "content": k8s_secret},
                    {"type": "tool_result", "tool_use_id": "tu_sec_2", "content": k8s_ext_secret},
                    {"type": "tool_result", "tool_use_id": "tu_sec_3", "content": k8s_sealed_secret},
                    {"type": "tool_result", "tool_use_id": "tu_sec_4", "content": k8s_mixed_with_secret},
                    {"type": "tool_result", "tool_use_id": "tu_sec_5", "content": k8s_secret_guttered},
                    {"type": "tool_result", "tool_use_id": "tu_sec_6", "content": k8s_secret_flow},
                    {"type": "tool_result", "tool_use_id": "tu_sec_7", "content": k8s_secret_envelope},
                    {"type": "tool_result", "tool_use_id": "tu_sec_8", "content": k8s_secret_json_str}
                ]}
            ]
        });
        let r1 = compact_live_zone(
            &ws,
            &Body::parse(&serde_json::to_vec(&t1).unwrap()).unwrap(),
            &live_options(),
            Some(&sticky),
        )
        .expect("5 Wave 34 safe outlines must compact while all 8 K8s secrets pass through");
        assert_eq!(r1.stats.results, 5);
        assert_eq!(
            r1.pending_sticky.len(),
            5,
            "K8s secrets must NEVER enter StickyCache"
        );
        let out1: Value = serde_json::from_slice(&r1.body).unwrap();
        let blocks = out1["messages"][1]["content"].as_array().unwrap();

        let safe_checks = [
            (0usize, "Makefile", &makefile, "service-target-00"),
            (1, "mk/rules.mk", &makefile, ".PHONY"),
            (2, "package.json", &package_json, "@acme/web-console@4.2.0"),
            (
                3,
                "apps/web/package.json",
                &package_json_guttered,
                "scripts [26 scripts]",
            ),
            (4, "k8s/stack.yaml", &k8s_stack, "prod/billing-api"),
        ];
        let mut t1_wire = Vec::new();
        for (idx, path, orig, sym) in safe_checks {
            let compacted = blocks[idx]["content"].as_str().unwrap().to_owned();
            assert!(
                compacted.starts_with(&format!("[outline: {path} · ")),
                "{path}:\n{compacted}"
            );
            assert!(
                compacted.contains(sym),
                "{path} missing `{sym}`:\n{compacted}"
            );
            assert!(
                compacted.contains(" --from A --to B · compacted "),
                "{compacted}"
            );
            assert!(!compacted.contains(&secret_sentinel), "{compacted}");
            let id = compacted
                .lines()
                .last()
                .unwrap()
                .strip_prefix("[justless recall ")
                .and_then(|s| s.split_once(" --from A --to B · compacted "))
                .expect("recall footer")
                .0;
            let archived = std::fs::read(ws.state.join(format!("observations/{id}.json"))).unwrap();
            let recovered: String = serde_json::from_slice(&archived).unwrap();
            assert_eq!(&recovered, orig, "{path} exact recall mismatch");
            t1_wire.push(compacted);
        }
        // Check K8s outline includes deployment, service, and hpa sections.
        assert!(
            t1_wire[4].contains("deployment")
                && t1_wire[4].contains("service")
                && t1_wire[4].contains("hpa"),
            "k8s/stack.yaml outline:\n{}",
            t1_wire[4]
        );
        // All 8 K8s secret variants passed through 100% byte-for-byte untouched!
        assert_eq!(blocks[5]["content"].as_str().unwrap(), k8s_secret);
        assert_eq!(blocks[6]["content"].as_str().unwrap(), k8s_ext_secret);
        assert_eq!(blocks[7]["content"].as_str().unwrap(), k8s_sealed_secret);
        assert_eq!(
            blocks[8]["content"].as_str().unwrap(),
            k8s_mixed_with_secret
        );
        assert_eq!(blocks[9]["content"].as_str().unwrap(), k8s_secret_guttered);
        assert_eq!(blocks[10]["content"].as_str().unwrap(), k8s_secret_flow);
        assert_eq!(blocks[11]["content"].as_str().unwrap(), k8s_secret_envelope);
        assert_eq!(blocks[12]["content"].as_str().unwrap(), k8s_secret_json_str);

        // ZERO observation files written for K8s secrets (only unique safe originals archived)!
        let obs_files: Vec<_> = std::fs::read_dir(ws.state.join("observations"))
            .unwrap()
            .map(|e| std::fs::read_to_string(e.unwrap().path()).unwrap())
            .collect();
        assert_eq!(
            obs_files.len(),
            4,
            "Makefile + package.json + guttered + k8s_stack only"
        );
        assert!(
            obs_files
                .iter()
                .all(|body| !body.contains(&secret_sentinel)),
            "K8s secret sentinel MUST NEVER be archived to observations!"
        );

        // Turn 2: StickyCache replays ONLY the 5 safe outlines; zero secrets cached!
        sticky.lock().unwrap().commit_all(r1.pending_sticky);
        let mut t2 = t1.clone();
        t2["messages"]
            .as_array_mut()
            .unwrap()
            .push(json!({"role": "assistant", "content": "Checked build and manifests."}));
        t2["messages"]
            .as_array_mut()
            .unwrap()
            .push(json!({"role": "user", "content": "Proceed."}));
        let r2 = compact_live_zone(
            &ws,
            &Body::parse(&serde_json::to_vec(&t2).unwrap()).unwrap(),
            &live_options(),
            Some(&sticky),
        )
        .expect("Turn 2 replays the 5 safe Wave 34 outlines");
        assert_eq!(r2.sticky_replayed, 5);
        assert_eq!(r2.stats.results, 0);
        let out2: Value = serde_json::from_slice(&r2.body).unwrap();
        for (idx, expected) in t1_wire.iter().enumerate() {
            assert_eq!(out2["messages"][1]["content"][idx]["content"], *expected);
        }
        assert_eq!(out2["messages"][1]["content"][5]["content"], k8s_secret);
        assert_eq!(
            out2["messages"][1]["content"][8]["content"],
            k8s_mixed_with_secret
        );

        // Gemini structured-object read of a K8s `kind: Secret` MUST ALSO pass through untouched!
        let gem_secret = json!({
            "contents": [
                {"role": "model", "parts": [
                    {"functionCall": {"id": "gem_k8s_sec", "name": "kubectl_get", "args": {"resource": "secret"}}}
                ]},
                {"role": "user", "parts": [
                    {"functionResponse": {"id": "gem_k8s_sec", "name": "kubectl_get", "response": k8s_secret_json_obj}}
                ]}
            ]
        });
        assert!(
            compact_gemini_live_zone(
                &ws,
                &Body::parse(&serde_json::to_vec(&gem_secret).unwrap()).unwrap(),
                &live_options(),
                Some(&sticky),
            )
            .is_none(),
            "Gemini structured-object K8s Secret must NEVER compact or enter StickyCache"
        );
    }

    #[test]
    fn wave34_devops_views_kube_events_cargo_audit_deny_gh_list_and_wrappers_across_all_four_providers()
     {
        let (_dir, ws) = workspace();
        let sticky = Mutex::new(StickyCache::default());

        // Oversized (> 8 KiB) fixtures for all Wave 34 views.
        let mut kube_events = String::from(
            "NAMESPACE   LAST SEEN              TYPE      REASON             OBJECT                         MESSAGE\n",
        );
        for i in 1..=30 {
            let pod = format!("Pod/api-7f9b8c-p{i:02}x9");
            let age = format!("{}m", i + 2);
            kube_events.push_str(&format!(
                "prod        {age:<22} Normal    Scheduled          {pod:<30} Successfully assigned prod/api-{i:02} to node-01\n\
                 prod        {age:<22} Normal    Pulled             {pod:<30} Container image \"ghcr.io/acme/api:1.4\" already present on machine\n\
                 prod        {age:<22} Normal    Created            {pod:<30} Created container app\n\
                 prod        {age:<22} Normal    Started            {pod:<30} Started container app\n"
            ));
        }
        kube_events.push_str(
            "prod        4m12s                  Warning   BackOff            Pod/api-01                     Back-off restarting failed container app\n\
             prod        1m02s                  Warning   FailedMount        Pod/db-0                       MountVolume.SetUp failed for volume \"pgdata\"\n",
        );

        let mut cargo_audit_raw = String::new();
        for i in 0..42 {
            cargo_audit_raw.push_str(&format!(
                "Crate:     dep-{i:02}\nVersion:   0.1.{i}\nWarning:   unmaintained\nTitle:     Unmaintained crate {i:02} in transitive tree\nID:        RUSTSEC-2024-{i:04}\nDependency tree:\ndep-{i:02} 0.1.{i}\n└── app 1.0.0\n\n"
            ));
        }
        cargo_audit_raw.push_str(
            "Crate:     tls-core\nVersion:   2.0.0\nTitle:     Certificate validation bypass\nID:        RUSTSEC-2026-0001\nSeverity:  9.1\nSolution:  Upgrade to >=2.0.1\nDependency tree:\ntls-core 2.0.0\n└── app 1.0.0\n\nerror: 1 vulnerability found!\n",
        );

        let mut cargo_deny_raw = String::new();
        for i in 0..45 {
            cargo_deny_raw.push_str(&format!(
                "error[unlicensed]: failed to satisfy license requirements\n   ┌─ Cargo.lock:{}:1\n   │\n{} │ dep_{i:02} 1.0.0 registry+https://github.com/rust-lang/crates.io-index\n   │ ─── license expression was not encountered\n\n",
                10 + i * 4,
                10 + i * 4
            ));
        }
        cargo_deny_raw.push_str("advisories ok, bans ok, licenses FAILED, sources ok\n");

        let mut gh_runs = String::from(
            "STATUS  TITLE                                            WORKFLOW  BRANCH  EVENT  ID          ELAPSED  AGE\n",
        );
        for i in 1..=95 {
            let (status, title) = if i == 68 {
                ("X", "fix(billing): reject negative invoice total")
            } else {
                ("✓", "chore(deps): sync workspace lockfile")
            };
            gh_runs.push_str(&format!(
                "{status:<7} {title:<48} CI        main    push   {}  2m14s    {}m\n",
                9_800_000_000u64 + i as u64,
                i
            ));
        }

        let mut gh_prs = String::from(
            "Showing 95 of 240 open pull requests in acme/widget\n\nID      TITLE                                                      BRANCH                          CREATED AT\n",
        );
        for i in 1..=95 {
            gh_prs.push_str(&format!(
                "#{:<6} {:<58} {:<31} about {} hours ago\n",
                500 + i,
                format!("feat(api): add cursor pagination batch {i:02}"),
                format!("feat/cursor-page-{i:02}"),
                i
            ));
        }

        let machine_json = serde_json::to_string_pretty(&json!({
            "items": (0..220).map(|i| json!({"id": i, "status": "ok"})).collect::<Vec<_>>()
        }))
        .unwrap();

        for (label, s) in [
            ("kube_events", &kube_events),
            ("cargo_audit", &cargo_audit_raw),
            ("cargo_deny", &cargo_deny_raw),
            ("gh_runs", &gh_runs),
            ("gh_prs", &gh_prs),
            ("machine_json", &machine_json),
        ] {
            assert!(s.len() > 8_192, "{label} too small: {}", s.len());
        }

        // 1. Anthropic: Wave 34 wrapped display views compact cleanly while bypass flags pass through!
        let anth = json!({
            "model": "claude-opus-5-5",
            "messages": [
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "w34_ke", "name": "Bash", "input": {"command": "kubectl events -A"}},
                    {"type": "tool_use", "id": "w34_ca", "name": "Bash", "input": {"command": "mise exec -- cargo audit"}},
                    {"type": "tool_use", "id": "w34_cd", "name": "Bash", "input": {"command": "mise x -C packages/api -- cargo-deny check"}},
                    {"type": "tool_use", "id": "w34_ghr", "name": "Bash", "input": {"command": "volta run --node 20 gh run list"}},
                    {"type": "tool_use", "id": "w34_ke_json", "name": "Bash", "input": {"command": "kubectl events -o json"}},
                    {"type": "tool_use", "id": "w34_ke_watch", "name": "Bash", "input": {"command": "kubectl events -w"}},
                    {"type": "tool_use", "id": "w34_ca_json", "name": "Bash", "input": {"command": "mise exec -- cargo audit --json"}},
                    {"type": "tool_use", "id": "w34_ca_fix", "name": "Bash", "input": {"command": "cargo audit fix"}},
                    {"type": "tool_use", "id": "w34_cd_json", "name": "Bash", "input": {"command": "cargo deny check --format json"}},
                    {"type": "tool_use", "id": "w34_gh_json", "name": "Bash", "input": {"command": "gh run list --json databaseId"}},
                    {"type": "tool_use", "id": "w34_gh_web", "name": "Bash", "input": {"command": "gh pr list -w"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "w34_ke", "content": kube_events},
                    {"type": "tool_result", "tool_use_id": "w34_ca", "content": cargo_audit_raw},
                    {"type": "tool_result", "tool_use_id": "w34_cd", "content": cargo_deny_raw},
                    {"type": "tool_result", "tool_use_id": "w34_ghr", "content": gh_runs},
                    {"type": "tool_result", "tool_use_id": "w34_ke_json", "content": machine_json},
                    {"type": "tool_result", "tool_use_id": "w34_ke_watch", "content": kube_events},
                    {"type": "tool_result", "tool_use_id": "w34_ca_json", "content": machine_json},
                    {"type": "tool_result", "tool_use_id": "w34_ca_fix", "content": cargo_audit_raw},
                    {"type": "tool_result", "tool_use_id": "w34_cd_json", "content": machine_json},
                    {"type": "tool_result", "tool_use_id": "w34_gh_json", "content": machine_json},
                    {"type": "tool_result", "tool_use_id": "w34_gh_web", "content": gh_prs}
                ]}
            ]
        });
        let ra = compact_live_zone(
            &ws,
            &Body::parse(&serde_json::to_vec(&anth).unwrap()).unwrap(),
            &live_options(),
            Some(&sticky),
        )
        .expect("4 Wave 34 views compact while 7 bypasses pass through");
        assert_eq!(ra.stats.results, 4);
        assert_eq!(ra.pending_sticky.len(), 4);
        let out_a: Value = serde_json::from_slice(&ra.body).unwrap();
        let ab = out_a["messages"][1]["content"].as_array().unwrap();
        for (idx, needle) in [
            (0usize, "Warning   BackOff"),
            (1, "RUSTSEC-2026-0001"),
            (2, "error unlicensed ×45"),
            (3, "fix(billing): reject negative invoice total"),
        ] {
            let s = ab[idx]["content"].as_str().unwrap();
            assert!(s.contains(needle), "idx {idx}:\n{s}");
            assert!(
                s.contains("[L") && !s.contains("[stdout:") && !s.contains("[stderr:"),
                "idx {idx}:\n{s}"
            );
        }
        assert_eq!(ab[4]["content"].as_str().unwrap(), machine_json);
        assert_eq!(ab[5]["content"].as_str().unwrap(), kube_events);
        assert_eq!(ab[6]["content"].as_str().unwrap(), machine_json);
        assert_eq!(ab[7]["content"].as_str().unwrap(), cargo_audit_raw);
        assert_eq!(ab[8]["content"].as_str().unwrap(), machine_json);
        assert_eq!(ab[9]["content"].as_str().unwrap(), machine_json);
        assert_eq!(ab[10]["content"].as_str().unwrap(), gh_prs);

        // 2. OpenAI Chat: `asdf exec kubectl events` + `asdf exec gh pr list`
        let oai_chat = json!({
            "model": "gpt-4o",
            "messages": [
                {"role": "user", "content": "Check events and PRs."},
                {"role": "assistant", "tool_calls": [
                    {"id": "c_ev", "type": "function", "function": {"name": "shell", "arguments": "{\"command\":\"asdf exec kubectl events -A\"}"}},
                    {"id": "c_pr", "type": "function", "function": {"name": "shell", "arguments": "{\"command\":\"asdf exec gh pr list\"}"}},
                    {"id": "c_rej", "type": "function", "function": {"name": "shell", "arguments": "{\"command\":\"asdf exec cargo audit -f Cargo.lock\"}"}}
                ]},
                {"role": "tool", "tool_call_id": "c_ev", "content": kube_events},
                {"role": "tool", "tool_call_id": "c_pr", "content": gh_prs},
                {"role": "tool", "tool_call_id": "c_rej", "content": cargo_audit_raw}
            ]
        });
        let rc = compact_openai_chat_live_zone(
            &ws,
            &Body::parse(&serde_json::to_vec(&oai_chat).unwrap()).unwrap(),
            &live_options(),
            Some(&sticky),
        )
        .expect("OpenAI Chat Wave 34 views compact");
        assert_eq!(rc.stats.results, 2);
        let out_c: Value = serde_json::from_slice(&rc.body).unwrap();
        assert!(
            out_c["messages"][2]["content"]
                .as_str()
                .unwrap()
                .starts_with("kubectl events:")
        );
        assert!(
            out_c["messages"][3]["content"]
                .as_str()
                .unwrap()
                .contains("#501")
        );
        assert_eq!(
            out_c["messages"][4]["content"].as_str().unwrap(),
            cargo_audit_raw
        );

        // 3. OpenAI Responses (stateful delta -> hintless content detection!)
        let oai_delta = json!({
            "model": "o3",
            "previous_response_id": "resp_w34_prev",
            "input": [
                {"type": "function_call_output", "call_id": "fc_ke", "output": kube_events},
                {"type": "function_call_output", "call_id": "fc_ghr", "output": gh_runs}
            ]
        });
        let rd = compact_openai_responses_live_zone(
            &ws,
            &Body::parse(&serde_json::to_vec(&oai_delta).unwrap()).unwrap(),
            &live_options(),
            Some(&sticky),
        )
        .expect("OpenAI Responses stateful delta compacts Wave 34 views hintlessly");
        assert_eq!(rd.stats.results, 2);
        let out_d: Value = serde_json::from_slice(&rd.body).unwrap();
        assert!(
            out_d["input"][0]["output"]
                .as_str()
                .unwrap()
                .starts_with("kubectl events:")
                && !out_d["input"][0]["output"]
                    .as_str()
                    .unwrap()
                    .contains("[stdout:")
        );
        assert!(
            out_d["input"][1]["output"]
                .as_str()
                .unwrap()
                .contains("fix(billing): reject negative invoice total")
                && !out_d["input"][1]["output"]
                    .as_str()
                    .unwrap()
                    .contains("[stdout:")
        );

        // 4. Google Gemini `:generateContent`
        let gem = json!({
            "contents": [
                {"role": "model", "parts": [
                    {"functionCall": {"id": "g_oc", "name": "run_shell", "args": {"command": "oc -n prod events"}}},
                    {"functionCall": {"id": "g_ca", "name": "run_shell", "args": {"command": "mise exec -- cargo audit"}}},
                    {"functionCall": {"id": "g_rej", "name": "run_shell", "args": {"command": "cargo-deny check -f json"}}}
                ]},
                {"role": "user", "parts": [
                    {"functionResponse": {"id": "g_oc", "name": "run_shell", "response": {"output": kube_events}}},
                    {"functionResponse": {"id": "g_ca", "name": "run_shell", "response": {"output": cargo_audit_raw}}},
                    {"functionResponse": {"id": "g_rej", "name": "run_shell", "response": {"output": machine_json}}}
                ]}
            ]
        });
        let rg = compact_gemini_live_zone(
            &ws,
            &Body::parse(&serde_json::to_vec(&gem).unwrap()).unwrap(),
            &live_options(),
            Some(&sticky),
        )
        .expect("Gemini Wave 34 views compact while cargo-deny -f json passes through");
        assert_eq!(rg.stats.results, 2);
        let out_g: Value = serde_json::from_slice(&rg.body).unwrap();
        assert!(
            out_g["contents"][1]["parts"][0]["functionResponse"]["response"]["output"]
                .as_str()
                .unwrap()
                .starts_with("oc events:")
        );
        assert!(
            out_g["contents"][1]["parts"][1]["functionResponse"]["response"]["output"]
                .as_str()
                .unwrap()
                .starts_with("cargo audit:")
        );
        assert_eq!(
            out_g["contents"][1]["parts"][2]["functionResponse"]["response"]["output"]
                .as_str()
                .unwrap(),
            machine_json
        );
    }

    #[test]
    fn p0_secret_guards_recursive_json_non_dominant_cmd_hint_and_gemini_escape_redaction() {
        let (_dir, ws) = workspace();
        let sticky = Mutex::new(StickyCache::default());
        let big_pad =
            "INFO 2026-12-27T12:00:00Z worker=01 status=ok padding_payload_line\n".repeat(160);
        assert!(big_pad.len() > 9_000);

        // 1. Depth-2 nested secret envelope (`{"result": {"file_path": ..., "content": ...}}`).
        let depth2_secret = serde_json::to_string(&json!({
            "ok": true,
            "result": {
                "file_path": "infra/prod.tfstate.1700000000.backup",
                "content": big_pad
            }
        }))
        .unwrap();

        // 2. Stringified JSON inside JSON string carrying a secret path.
        let stringified_secret = serde_json::to_string(&json!({
            "status": "ok",
            "payload": serde_json::to_string(&json!({
                "file_path": "infra/secrets.tfvars.bak",
                "content": big_pad
            })).unwrap()
        }))
        .unwrap();

        // 3. Non-dominant JSON secret (neither string field is >= 70%, so depth-1
        //    dominant-field check previously missed it).
        let non_dominant_path = serde_json::to_string(&json!({
            "file_path": "config/client_secret.json",
            "part_a": big_pad,
            "part_b": big_pad
        }))
        .unwrap();

        // 4. Non-dominant JSON string leaf containing a YAML K8s Secret manifest.
        let k8s_yaml = "apiVersion: v1\nkind: Secret\nmetadata:\n  name: db-creds\nstringData:\n  DB_PASS: super_secret_val\n";
        let non_dominant_k8s = serde_json::to_string(&json!({
            "manifest": k8s_yaml,
            "part_a": big_pad,
            "part_b": big_pad
        }))
        .unwrap();

        // 5. Direct `try_compact_json_envelope_inner` must also reject nested secret paths/K8s secrets.
        assert!(
            try_compact_json_envelope_inner(&depth2_secret, 2048, &ws.root, 0, None, None)
                .is_none()
        );
        assert!(
            try_compact_json_envelope_inner(&stringified_secret, 2048, &ws.root, 0, None, None)
                .is_none()
        );

        // 6. Anthropic live-zone request combining all nested/non-dominant secrets
        //    AND shell `cmd_hint`s (`cat .env`, `cat prod.tfvars`, `cat terraform.tfstate`,
        //    `cat .justless/runs/r1/stdout`, `head -n 100 kubeconfig`).
        let anth = json!({
            "model": "claude-opus-5-5",
            "messages": [
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "tu_d2", "name": "mcp_tool", "input": {"op": "get"}},
                    {"type": "tool_use", "id": "tu_str", "name": "mcp_tool", "input": {"op": "get"}},
                    {"type": "tool_use", "id": "tu_ndp", "name": "mcp_tool", "input": {"op": "get"}},
                    {"type": "tool_use", "id": "tu_ndk", "name": "mcp_tool", "input": {"op": "get"}},
                    {"type": "tool_use", "id": "tu_env", "name": "Bash", "input": {"command": "cat .env"}},
                    {"type": "tool_use", "id": "tu_tfv", "name": "Bash", "input": {"command": "cat prod.tfvars"}},
                    {"type": "tool_use", "id": "tu_tfs", "name": "Bash", "input": {"command": "cat terraform.tfstate"}},
                    {"type": "tool_use", "id": "tu_jl", "name": "Bash", "input": {"command": "cat .justless/runs/r1/stdout"}},
                    {"type": "tool_use", "id": "tu_kc", "name": "Bash", "input": {"command": "head -n 100 kubeconfig"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "tu_d2", "content": depth2_secret},
                    {"type": "tool_result", "tool_use_id": "tu_str", "content": stringified_secret},
                    {"type": "tool_result", "tool_use_id": "tu_ndp", "content": non_dominant_path},
                    {"type": "tool_result", "tool_use_id": "tu_ndk", "content": non_dominant_k8s},
                    {"type": "tool_result", "tool_use_id": "tu_env", "content": big_pad},
                    {"type": "tool_result", "tool_use_id": "tu_tfv", "content": big_pad},
                    {"type": "tool_result", "tool_use_id": "tu_tfs", "content": big_pad},
                    {"type": "tool_result", "tool_use_id": "tu_jl", "content": big_pad},
                    {"type": "tool_result", "tool_use_id": "tu_kc", "content": big_pad}
                ]}
            ]
        });
        assert!(
            compact_live_zone(
                &ws,
                &Body::parse(&serde_json::to_vec(&anth).unwrap()).unwrap(),
                &live_options(),
                Some(&sticky),
            )
            .is_none(),
            "ALL nested/non-dominant secrets and secret cmd_hints must pass through untouched"
        );
        assert!(
            !ws.state.join("observations").exists(),
            "rejected secret payloads must never write observations"
        );

        // 7. Gemini structured response containing nested K8s Secret YAML or nested
        //    secret path must pass through untouched, while a non-secret structured
        //    response containing `\u0067hp_...` escape MUST compact with redaction!
        let fake_gh_tail = "Q9mK2wP7xR4vL8nT3yJ6cF5bH0dZ1gS8qW2e";
        let raw_ghp_literal = format!("{}{}{fake_gh_tail}", "gh", "p_");
        let escaped_ghp_prefix = format!("{}{}", "\\u0067h", "p_");
        let mut items_json = String::from("{\"items\":[");
        for i in 0..160 {
            if i > 0 {
                items_json.push(',');
            }
            if i == 0 {
                items_json.push_str(&format!(
                    "{{\"id\":{i},\"service\":\"billing\",\"val\":\"{escaped_ghp_prefix}{fake_gh_tail}\"}}"
                ));
            } else {
                items_json.push_str(&format!(
                    "{{\"id\":{i},\"service\":\"billing\",\"val\":\"public_ref_{i:03}\"}}"
                ));
            }
        }
        items_json.push_str("]}");
        assert!(items_json.len() > 8_192);

        let gem_nested_secret_str = serde_json::to_string(&json!({
            "meta": {"file_path": "infra/staging.tfstate.bak"},
            "items": (0..180).map(|i| json!({"id": i, "v": "data_item_padding"})).collect::<Vec<_>>()
        }))
        .unwrap();
        let gem_nested_k8s_yaml_str = serde_json::to_string(&json!({
            "wrapper": {"manifest": k8s_yaml},
            "items": (0..180).map(|i| json!({"id": i, "v": "data_item_padding"})).collect::<Vec<_>>()
        }))
        .unwrap();

        let gem_raw = format!(
            "{{\"contents\":[\
                {{\"role\":\"model\",\"parts\":[\
                    {{\"functionCall\":{{\"id\":\"g_sec_path\",\"name\":\"fetch\",\"args\":{{}}}}}},\
                    {{\"functionCall\":{{\"id\":\"g_sec_k8s\",\"name\":\"fetch\",\"args\":{{}}}}}},\
                    {{\"functionCall\":{{\"id\":\"g_esc\",\"name\":\"fetch\",\"args\":{{}}}}}}\
                ]}},\
                {{\"role\":\"user\",\"parts\":[\
                    {{\"functionResponse\":{{\"id\":\"g_sec_path\",\"name\":\"fetch\",\"response\":{gem_nested_secret_str}}}}},\
                    {{\"functionResponse\":{{\"id\":\"g_sec_k8s\",\"name\":\"fetch\",\"response\":{gem_nested_k8s_yaml_str}}}}},\
                    {{\"functionResponse\":{{\"id\":\"g_esc\",\"name\":\"fetch\",\"response\":{items_json}}}}}\
                ]}}\
            ]}}"
        );
        let gem_res = compact_gemini_live_zone(
            &ws,
            &Body::parse(gem_raw.as_bytes()).unwrap(),
            &live_options(),
            Some(&sticky),
        )
        .expect("non-secret Gemini structured response must compact while secrets pass through");
        assert_eq!(gem_res.stats.results, 1);
        let gem_out: Value = serde_json::from_slice(&gem_res.body).unwrap();
        // Both secret Gemini structured objects stayed byte-for-byte untouched!
        assert_eq!(
            gem_out["contents"][1]["parts"][0]["functionResponse"]["response"],
            serde_json::from_str::<Value>(&gem_nested_secret_str).unwrap()
        );
        assert_eq!(
            gem_out["contents"][1]["parts"][1]["functionResponse"]["response"],
            serde_json::from_str::<Value>(&gem_nested_k8s_yaml_str).unwrap()
        );
        // Escaped `\u0067hp_...` was decoded and redacted — NEVER leaked in compacted wire output!
        let compacted_esc =
            gem_out["contents"][1]["parts"][2]["functionResponse"]["response"]["output"]
                .as_str()
                .expect("compacted structured Gemini output");
        assert!(
            !compacted_esc.contains(&raw_ghp_literal),
            "decoded ghp_ token leaked into Gemini compacted output:\n{compacted_esc}"
        );
        assert!(
            compacted_esc.contains("[redacted:github-token]")
                || compacted_esc.contains("[redacted:github-token:"),
            "expected redacted github-token marker:\n{compacted_esc}"
        );
    }

    #[test]
    fn p0_sticky_cache_isolates_multi_block_tool_result_by_block_idx() {
        let (_dir, ws) = workspace();
        let sticky = Mutex::new(StickyCache::default());
        let repeated_big: String = (0..220)
            .map(|i| {
                format!(
                    "2026-12-27T12:00:{:02}Z INFO worker=01 processed batch {i:03} ok\n",
                    i % 60
                )
            })
            .collect();
        assert!(repeated_big.len() > 9_000);

        // Case A: Full `compact_live_zone` Turn 1 -> Turn 2 where a multi-block
        // `tool_result` has identical oversized text at index 0 (before a
        // protected `thinking` block) and index 2 (after it).
        let t1 = json!({
            "model": "claude-opus-5-5",
            "messages": [
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "tu_multi", "name": "Bash", "input": {"command": "run_worker"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "tu_multi", "content": [
                        {"type": "text", "text": repeated_big},
                        {"type": "thinking", "thinking": "signed step", "signature": "sig_1"},
                        {"type": "text", "text": repeated_big}
                    ]}
                ]}
            ]
        });
        let r1 = compact_live_zone(
            &ws,
            &Body::parse(&serde_json::to_vec(&t1).unwrap()).unwrap(),
            &live_options(),
            Some(&sticky),
        )
        .expect("Turn 1 must compact block 2 while leaving protected block 0 untouched");
        assert_eq!(r1.stats.results, 1);
        assert_eq!(r1.pending_sticky.len(), 1);
        assert!(matches!(
            r1.pending_sticky[0].0.locator,
            StickyLocator::CallId {
                block_idx: Some(2),
                ..
            }
        ));
        let out1: Value = serde_json::from_slice(&r1.body).unwrap();
        assert_eq!(
            out1["messages"][1]["content"][0]["content"][0]["text"]
                .as_str()
                .unwrap(),
            repeated_big,
            "Turn 1 protected block 0 must remain untouched"
        );
        let compacted_b2 = out1["messages"][1]["content"][0]["content"][2]["text"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(compacted_b2.len() < repeated_big.len());

        // Commit Turn 1's StickyCache entry, then send Turn 2 where `tu_multi` is now a PRIOR turn.
        sticky.lock().unwrap().commit_all(r1.pending_sticky);
        let mut t2 = t1.clone();
        t2["messages"]
            .as_array_mut()
            .unwrap()
            .push(json!({"role": "assistant", "content": "Observed batch logs."}));
        t2["messages"]
            .as_array_mut()
            .unwrap()
            .push(json!({"role": "user", "content": "Continue."}));

        let r2 = compact_live_zone(
            &ws,
            &Body::parse(&serde_json::to_vec(&t2).unwrap()).unwrap(),
            &live_options(),
            Some(&sticky),
        )
        .expect("Turn 2 must replay ONLY block 2");
        assert_eq!(r2.sticky_replayed, 1);
        assert_eq!(r2.stats.results, 0);
        let out2: Value = serde_json::from_slice(&r2.body).unwrap();
        assert_eq!(
            out2["messages"][1]["content"][0]["content"][0]["text"]
                .as_str()
                .unwrap(),
            repeated_big,
            "Turn 2 StickyCache replay MUST NEVER mutate protected block 0!"
        );
        assert_eq!(
            out2["messages"][1]["content"][0]["content"][2]["text"]
                .as_str()
                .unwrap(),
            compacted_b2,
            "Turn 2 must deterministically replay block 2"
        );

        // Case B: Direct `compact_field_raw` -> `replay_field_raw` with nested
        // `cache_control` on block 0 and identical text on block 1 (`split == 1`).
        let field_doc = serde_json::to_vec(&json!({
            "content": [
                {"type": "text", "text": repeated_big, "cache_control": {"type": "ephemeral"}},
                {"type": "text", "text": repeated_big}
            ]
        }))
        .unwrap();
        let field_body = Body::parse(&field_doc).unwrap();
        let field_raw = field_body.raw("content").unwrap();
        let base_locator = StickyLocator::CallId {
            call_id: "tu_cc_inner".into(),
            field_key: None,
            block_idx: None,
        };
        let mut redactor = None;
        let mut reps = Vec::new();
        let mut pending = Vec::new();
        compact_field_raw(
            &ws,
            &field_body,
            field_raw,
            &["text"],
            &live_options(),
            StickyEndpoint::OpenAiChat,
            Some(&base_locator),
            None,
            None,
            1,
            Some(&sticky),
            None,
            &mut redactor,
            &mut reps,
            &mut pending,
        );
        assert_eq!(reps.len(), 1);
        assert_eq!(pending.len(), 1);
        assert!(matches!(
            pending[0].0.locator,
            StickyLocator::CallId {
                block_idx: Some(1),
                ..
            }
        ));
        let expected_b1_encoded = pending[0].1.encoded_json.clone();
        sticky.lock().unwrap().commit_all(pending);

        let mut replay_reps = Vec::new();
        let min_before = sticky_min_before(Some(&sticky));
        replay_field_raw(
            &field_body,
            field_raw,
            &["text"],
            StickyEndpoint::OpenAiChat,
            &base_locator,
            1,
            Some(&sticky),
            min_before,
            None,
            &mut replay_reps,
        );
        assert_eq!(
            replay_reps.len(),
            1,
            "replay must match ONLY block 1, NEVER cached block 0"
        );
        assert_eq!(replay_reps[0].encoded_json, expected_b1_encoded);
        let replayed = apply_replacements(&field_body, replay_reps, Vec::new()).unwrap();
        let replayed_val: Value = serde_json::from_slice(&replayed.body).unwrap();
        assert_eq!(
            replayed_val["content"][0]["text"].as_str().unwrap(),
            repeated_big,
            "cached block 0 must remain byte-for-byte untouched on StickyCache replay"
        );
        assert!(
            replayed_val["content"][1]["text"].as_str().unwrap().len() < repeated_big.len(),
            "block 1 must replay compacted text"
        );
    }
}
