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
//!   parts in the final `user` or `function` entry of `contents[]`.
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
//!    (JSON envelope unwrapping, `jsonview`, unified diff index, `buildkit`,
//!    `tableview`, `csvview`, `logview`, `stacktrace`, `floor` + failure-preserving
//!    bounded preview).
//! 3. Replaced **only** when the compacted text plus its exact recall footer fits
//!    within `compact_live_budget` and saves at least 30% of the original bytes.
//! 4. Archived verbatim via `justless_state::observations::archive` *before* replacement so
//!    `justless recall <id>` always reproduces 100% exact original bytes.
//!
//! All bytes outside the replaced string spans are copied byte-for-byte untouched.
//! Any parse, archive, or format error fails open and forwards the original block.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{LazyLock, Mutex};

use regex::Regex;
use serde_json::Value;
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};

use super::diff;
use super::ledger::LiveCompacted;
use super::plan::{self, Body, Options};
use justless_core::workspace::Workspace;
use justless_state::history::human_bytes;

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

static LOG_ISO_TS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^\[?\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(?:[.,]\d+)?(?:Z|[+-]\d{2}:?\d{2})?\]?(?:\s+|$)",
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
        r"^(?:\[(?i:trace|trc|debug|dbg|info|inf|notice|warn|warning|wrn|error|err|erro|fatal|fata|crit|critical|severe)\]|(?:TRACE|TRC|DEBUG|DBG|INFO|INF|NOTICE|WARN|WARNING|WRN|ERROR|ERR|ERRO|FATAL|FATA|CRIT|CRITICAL|SEVERE)(?:\s*[:|\-]\s*|\s+))",
    )
    .expect("log level prefix pattern")
});
static LOG_LOGFMT_LEVEL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:^|\s)(?:level|lvl|severity)=[A-Za-z]+").expect("logfmt level pattern")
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
    /// Gemini `functionResponse.response`.
    CallId {
        call_id: String,
        field_key: Option<String>,
    },
    /// Unkeyed Gemini `functionResponse` (absent `id`): keyed by `(fn_name, field_key)`.
    GeminiUnkeyed { fn_name: String, field_key: String },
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
        StickyLocator::CallId { call_id, field_key } => {
            call_id.len() + field_key.as_ref().map_or(0, String::len)
        }
        StickyLocator::GeminiUnkeyed { fn_name, field_key } => fn_name.len() + field_key.len(),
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
        let eligible_len = after_last_cache_control(&blocks).len();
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
        let retrieval_ids = anthropic_retrieval_ids(&messages[..last_idx]);
        let mut redactor: Option<Option<&'static justless_core::redact::Redactor>> = None;

        for raw_block in live_blocks {
            let Some(block_members) = plan::parse_members(raw_block.get()) else {
                continue;
            };
            if !member_str_eq(&block_members, "type", "tool_result")
                || has_non_null_member(&block_members, "cache_control")
                || is_retrieval_result(&block_members, "tool_use_id", &retrieval_ids)
            {
                continue;
            }
            let Some(content_raw) = member(&block_members, "content") else {
                continue;
            };
            let locator =
                member_str(&block_members, "tool_use_id").map(|call_id| StickyLocator::CallId {
                    call_id,
                    field_key: None,
                });
            compact_field_raw(
                ws,
                body,
                content_raw,
                &["text"],
                options,
                StickyEndpoint::Anthropic,
                locator.as_ref(),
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
        let retrieval_ids = openai_chat_retrieval_ids(&messages[..run_start]);
        let mut redactor: Option<Option<&'static justless_core::redact::Redactor>> = None;

        for (offset, raw_msg) in messages[live_start..].iter().enumerate() {
            let Some(msg_members) = plan::parse_members(raw_msg.get()) else {
                continue;
            };
            if has_non_null_member(&msg_members, "cache_control")
                || is_retrieval_result(&msg_members, "tool_call_id", &retrieval_ids)
            {
                continue;
            }
            let Some(content_raw) = member(&msg_members, "content") else {
                continue;
            };
            let locator =
                member_str(&msg_members, "tool_call_id").map(|call_id| StickyLocator::CallId {
                    call_id,
                    field_key: None,
                });
            compact_field_raw(
                ws,
                body,
                content_raw,
                &["text"],
                options,
                StickyEndpoint::OpenAiChat,
                locator.as_ref(),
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
        .is_some_and(|raw| raw.get().trim() != "null");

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
        let retrieval_ids = openai_responses_retrieval_ids(&items[..run_start]);
        let mut redactor: Option<Option<&'static justless_core::redact::Redactor>> = None;

        for (offset, raw_item) in items[live_start..].iter().enumerate() {
            let Some(item_members) = plan::parse_members(raw_item.get()) else {
                continue;
            };
            if has_non_null_member(&item_members, "cache_control")
                || is_retrieval_result(&item_members, "call_id", &retrieval_ids)
            {
                continue;
            }
            let Some(output_raw) = member(&item_members, "output") else {
                continue;
            };
            let locator =
                member_str(&item_members, "call_id").map(|call_id| StickyLocator::CallId {
                    call_id,
                    field_key: None,
                });
            compact_field_raw(
                ws,
                body,
                output_raw,
                &["input_text", "text"],
                options,
                StickyEndpoint::OpenAiResponses,
                locator.as_ref(),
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
        && member_str(&last_members, "role")
            .is_some_and(|role| matches!(role.as_str(), "user" | "function"))
        && !has_non_null_member(&last_members, "cache_control")
        && let Some(raw_parts) = member(&last_members, "parts")
        && raw_parts.get().trim_start().starts_with('[')
        && let Ok(parts) = serde_json::from_str::<Vec<&RawValue>>(raw_parts.get())
    {
        prior_content_count = last_idx;
        let eligible_len = after_last_cache_control(&parts).len();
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
            let is_tool_turn = member_str(&entry_members, "role")
                .is_some_and(|role| matches!(role.as_str(), "user" | "function"));
            if !is_tool_turn {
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
        let guard = gemini_retrieval_guard(&contents[..last_idx]);
        let mut redactor: Option<Option<&'static justless_core::redact::Redactor>> = None;

        for raw_part in live_parts {
            let Some(part_members) = plan::parse_members(raw_part.get()) else {
                continue;
            };
            if has_non_null_member(&part_members, "cache_control") {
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
            if has_non_null_member(&fr_members, "cache_control") || guard.is_skipped(&fr_members) {
                continue;
            }
            let Some(resp_raw) = member(&fr_members, "response") else {
                continue;
            };
            let Some(resp_members) = plan::parse_members(resp_raw.get()) else {
                continue;
            };
            if has_non_null_member(&resp_members, "cache_control") {
                continue;
            }
            let call_id = member_str(&fr_members, "id");
            let fn_name = member_str(&fr_members, "name").unwrap_or_default();
            let has_binary_mime = member_str(&resp_members, "mimeType")
                .or_else(|| member_str(&resp_members, "mime_type"))
                .is_some_and(|m| {
                    let lower = m.to_ascii_lowercase();
                    !lower.starts_with("text/") && lower != "application/json"
                });
            for (key, val_raw) in &resp_members {
                if key == "cache_control" || (has_binary_mime && key == "data") {
                    continue;
                }
                let locator = match &call_id {
                    Some(id) => Some(StickyLocator::CallId {
                        call_id: id.clone(),
                        field_key: Some(key.clone()),
                    }),
                    None if !fn_name.is_empty() => Some(StickyLocator::GeminiUnkeyed {
                        fn_name: fn_name.clone(),
                        field_key: key.clone(),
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
                    last_idx,
                    sticky,
                    Some(&earlier_raw_unkeyed),
                    &mut redactor,
                    &mut replacements,
                    &mut pending_sticky,
                );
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
    for raw_part in parts {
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
        let Some(resp_raw) = member(&fr_members, "response") else {
            continue;
        };
        let Some(resp_members) = plan::parse_members(resp_raw.get()) else {
            continue;
        };
        let call_id = member_str(&fr_members, "id");
        let fn_name = member_str(&fr_members, "name").unwrap_or_default();
        for (key, val_raw) in &resp_members {
            if key == "cache_control" {
                continue;
            }
            let (locator, track_unkeyed) = match &call_id {
                Some(id) => (
                    StickyLocator::CallId {
                        call_id: id.clone(),
                        field_key: Some(key.clone()),
                    },
                    false,
                ),
                None if !fn_name.is_empty() => (
                    StickyLocator::GeminiUnkeyed {
                        fn_name: fn_name.clone(),
                        field_key: key.clone(),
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

/// Collects tool-call IDs from prior Anthropic assistant messages that invoke
/// `justless recall|log|expand|search` (shell or MCP), preventing recall loops.
fn anthropic_retrieval_ids(messages: &[&RawValue]) -> HashSet<String> {
    let mut ids = HashSet::new();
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
            let name = member_str(&bm, "name").unwrap_or_default();
            let is_mcp_justless_retrieval = block_type.as_deref() == Some("mcp_tool_use")
                && member_str(&bm, "server_name")
                    .is_some_and(|server| server.to_ascii_lowercase().contains("justless"))
                && is_retrieval_op_name(&name);
            if (is_mcp_justless_retrieval || is_retrieval_call(&name, member(&bm, "input")))
                && let Some(id) = member_str(&bm, "id")
            {
                ids.insert(id);
            }
        }
    }
    ids
}

/// Collects `tool_calls[].id` values from prior OpenAI Chat assistant messages
/// that invoke `justless recall|log|expand|search`.
fn openai_chat_retrieval_ids(messages: &[&RawValue]) -> HashSet<String> {
    let mut ids = HashSet::new();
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
            let Some(fn_raw) = member(&cm, "function") else {
                continue;
            };
            let Some(fm) = plan::parse_members(fn_raw.get()) else {
                continue;
            };
            let name = member_str(&fm, "name").unwrap_or_default();
            if is_retrieval_call(&name, member(&fm, "arguments"))
                && let Some(id) = member_str(&cm, "id")
            {
                ids.insert(id);
            }
        }
    }
    ids
}

/// Collects `call_id` values from prior OpenAI Responses `function_call` items
/// that invoke `justless recall|log|expand|search`.
fn openai_responses_retrieval_ids(items: &[&RawValue]) -> HashSet<String> {
    let mut ids = HashSet::new();
    for raw_item in items {
        let Some(im) = plan::parse_members(raw_item.get()) else {
            continue;
        };
        if !member_str_eq(&im, "type", "function_call") {
            continue;
        }
        let name = member_str(&im, "name").unwrap_or_default();
        if is_retrieval_call(&name, member(&im, "arguments"))
            && let Some(id) = member_str(&im, "call_id")
        {
            ids.insert(id);
        }
    }
    ids
}

struct GeminiRetrievalGuard {
    ids: HashSet<String>,
    last_model_names: HashSet<String>,
    last_model_unkeyed_names: HashSet<String>,
}

impl GeminiRetrievalGuard {
    fn is_skipped(&self, resp_members: &[(String, &RawValue)]) -> bool {
        let name = member_str(resp_members, "name").unwrap_or_default();
        if is_retrieval_tool_name(&name) {
            return true;
        }
        match member_str(resp_members, "id") {
            Some(id) => self.ids.contains(&id) || self.last_model_unkeyed_names.contains(&name),
            None => self.last_model_names.contains(&name),
        }
    }
}

/// Collects Gemini `functionCall` retrieval identifiers from prior `model` turns
/// (matching by `id` when present and by `name` on the latest prior `model` turn).
fn gemini_retrieval_guard(contents: &[&RawValue]) -> GeminiRetrievalGuard {
    let mut guard = GeminiRetrievalGuard {
        ids: HashSet::new(),
        last_model_names: HashSet::new(),
        last_model_unkeyed_names: HashSet::new(),
    };
    let last_model_idx = contents.iter().rposition(|raw| {
        plan::parse_members(raw.get()).is_some_and(|m| member_str_eq(&m, "role", "model"))
    });
    for (idx, raw_entry) in contents.iter().enumerate() {
        let Some(entry_members) = plan::parse_members(raw_entry.get()) else {
            continue;
        };
        if !member_str_eq(&entry_members, "role", "model") {
            continue;
        }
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
            let Some(fc_raw) = member(&pm, "functionCall").or_else(|| member(&pm, "function_call"))
            else {
                continue;
            };
            let Some(fc_members) = plan::parse_members(fc_raw.get()) else {
                continue;
            };
            let name = member_str(&fc_members, "name").unwrap_or_default();
            if !is_retrieval_call(&name, member(&fc_members, "args")) {
                continue;
            }
            if let Some(id) = member_str(&fc_members, "id") {
                guard.ids.insert(id);
                if is_last_model {
                    guard.last_model_names.insert(name);
                }
            } else if is_last_model {
                guard.last_model_unkeyed_names.insert(name.clone());
                guard.last_model_names.insert(name);
            }
        }
    }
    guard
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
        for inner in inner_blocks {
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
            let sub_track = track_unkeyed.as_mut().map(|(min, set)| (*min, &mut **set));
            replay_string_raw(
                body,
                text_raw,
                endpoint,
                locator,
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
        // Only compact plain text parts; images, documents, files, and other
        // block types stay byte-for-byte untouched.
        for inner in inner_blocks {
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
            if let Some(rep) = compact_string_raw(
                ws,
                body,
                text_raw,
                options,
                endpoint,
                locator,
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
    turn_idx: usize,
    sticky: Option<&Mutex<StickyCache>>,
    earlier_raw_unkeyed: Option<&HashSet<StickyKey>>,
    redactor: &mut Option<Option<&'static justless_core::redact::Redactor>>,
    pending_sticky: &mut Vec<(StickyKey, StickyEntry)>,
) -> Option<Replacement> {
    let raw_text: String = serde_json::from_str(raw_string.get()).ok()?;
    let before = raw_text.len();
    if before < options.compact_live_min_bytes {
        return None;
    }
    if already_justless_payload(&raw_text) || raw_text.contains('\0') {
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
    let final_text = if let Some(envelope_json) =
        compact_json_envelope_for_live(ws, &raw_text, safe.as_ref(), options, effective_target)
    {
        envelope_json
    } else {
        // Exact upper bound on the footer length so compacted body + footer fits cleanly.
        let max_footer_len = footer_len_upper_bound(before, effective_target);
        let body_budget = effective_target.saturating_sub(max_footer_len);
        if body_budget < 128 {
            return None;
        }

        let compacted_body = compact_payload(safe.as_ref(), body_budget, &ws.root)?;
        let compacted_body = compacted_body.trim_end_matches('\n');
        if compacted_body.is_empty() {
            return None;
        }

        // Verify exact total size & >= 30% reduction BEFORE writing to the archive so
        // non-qualifying blocks never touch disk.
        let expected_total = exact_total_len(compacted_body.len(), before)?;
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

        let text = format!(
            "{compacted_body}\n[justless recall {id} · compacted {expected_total} of {before} bytes]"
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

/// Exact byte length of `"\n[justless recall <64-hex> · compacted <total> of <before> bytes]"`
/// excluding the decimal digits of `<total>`.
fn footer_fixed_len(before: usize) -> usize {
    "\n[justless recall  · compacted  of  bytes]".len()
        + OBSERVATION_ID_LEN
        + before.to_string().len()
}

fn footer_len_upper_bound(before: usize, target: usize) -> usize {
    footer_fixed_len(before) + target.max(1).to_string().len()
}

/// Solves `total == body_len + footer_fixed_len(before) + digits(total)` exactly.
fn exact_total_len(body_len: usize, before: usize) -> Option<usize> {
    let base = body_len.checked_add(footer_fixed_len(before))?;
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
fn compact_json_envelope_for_live(
    ws: &Workspace,
    raw_text: &str,
    safe: &str,
    options: &Options,
    effective_target: usize,
) -> Option<String> {
    let env = find_json_envelope(safe)?;
    let before = raw_text.len();
    let empty_envelope = encode_json_envelope(&env.members, env.dominant_idx, "")?;
    // `\n` inside JSON encodes as `\\n` (+1 byte over raw footer length).
    let footer_json_reserve = footer_len_upper_bound(before, effective_target) + 4;
    let json_content_budget =
        effective_target.saturating_sub(empty_envelope.len() + footer_json_reserve);
    if json_content_budget < 128 {
        return None;
    }

    let dummy_id = "0".repeat(OBSERVATION_ID_LEN);
    let mut try_budget = (json_content_budget * 85 / 100).max(128);
    let mut accepted: Option<(String, usize)> = None;

    for _ in 0..3 {
        let Some(compacted_inner) = compact_payload_depth(&env.inner, try_budget, &ws.root, 1)
        else {
            break;
        };
        let compacted_inner = compacted_inner.trim_end_matches('\n');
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
) -> Option<String> {
    if depth >= MAX_ENVELOPE_DEPTH {
        return None;
    }
    let env = find_json_envelope(text)?;
    let empty_envelope = encode_json_envelope(&env.members, env.dominant_idx, "")?;
    let json_content_budget = budget.saturating_sub(empty_envelope.len());
    if json_content_budget < 128 {
        return None;
    }

    let mut try_budget = (json_content_budget * 85 / 100).max(128);
    for _ in 0..3 {
        let compacted_inner =
            compact_payload_depth(&env.inner, try_budget, workspace_root, depth + 1)?;
        let compacted_inner = compacted_inner.trim_end_matches('\n');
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

/// Runs Justless's content-aware compaction pipeline on `text` within `budget`:
/// 1. NDJSON structured logs → `logview::format` (error-first folding)
/// 2. JSON objects/arrays/JSONL → `jsonview::views` (lossless table/compact), with
///    JSON tool-output envelope unwrapping before `bound_json_view`
/// 3. Unified diffs (`diff --git` / `--- ` + `+++ ` + `@@ `) → per-file + hunk index with `[LA-LB]`
/// 4. BuildKit / Docker / Podman build logs → `buildkit::format`
/// 5. ASCII/Markdown/CLI tables → `tableview::format`
/// 6. RFC 4180 CSV/TSV → `csvview::format`
/// 7. Structured text logs → `logview::format`
/// 8. Multi-language stack traces → `stacktrace::collapse` (failure-preserving bounded if over budget)
/// 9. Compaction floor (`justless_views::floor`) + failure-preserving diagnostic head/tail preview
fn compact_payload(text: &str, budget: usize, workspace_root: &Path) -> Option<String> {
    compact_payload_depth(text, budget, workspace_root, 0)
}

fn compact_payload_depth(
    text: &str,
    budget: usize,
    workspace_root: &Path,
    depth: usize,
) -> Option<String> {
    if text.is_empty() || budget < 128 {
        return None;
    }

    // 1. JSON (NDJSON logs, lossless jsonview, and JSON tool-output envelope
    //    unwrapping BEFORE `bound_json_view` so envelopes stay valid JSON).
    if could_be_json_prefix(text.as_bytes()) {
        if text.len() <= MAX_STRUCTURED_BYTES
            && looks_like_json_logs(text)
            && let Some(folded) = justless_views::logview::format(text, "", budget)
            && folded.len() <= budget
        {
            return Some(folded);
        }
        if text.len() <= justless_views::jsonview::LIMIT {
            let views = justless_views::jsonview::views(text, true);
            if let Some(best) = views.into_iter().next() {
                if best.len() <= budget {
                    return Some(best);
                }
                if let Some(unwrapped) =
                    try_compact_json_envelope_inner(text, budget, workspace_root, depth)
                {
                    return Some(unwrapped);
                }
                if let Some(clipped) = bound_json_view(&best, budget) {
                    return Some(clipped);
                }
            }
        }
        if let Some(unwrapped) =
            try_compact_json_envelope_inner(text, budget, workspace_root, depth)
        {
            return Some(unwrapped);
        }
    }

    // 2. Unified diffs (`diff --git` or `--- ` + `+++ ` + `@@ `).
    if text.len() <= MAX_STRUCTURED_BYTES
        && let Some(summary) = diff::compact_unified_diff(text, budget, depth == 0)
        && summary.len() <= budget
    {
        return Some(summary);
    }

    // 3. BuildKit / classic Docker / Podman image build logs.
    if text.len() <= MAX_STRUCTURED_BYTES
        && let Some(build) = justless_views::buildkit::format(text, "", None, budget)
        && build.len() <= budget
    {
        return Some(build);
    }

    // 4. CLI / ASCII / Markdown tables (`psql`, `mysql`, `aws --output table`, etc.).
    if text.len() <= justless_views::tableview::LIMIT {
        if let Some(table) = justless_views::tableview::format(text, budget)
            && table.len() <= budget
        {
            return Some(table);
        }
        if text.contains('\x1b') {
            let stripped = justless_core::text::ANSI.replace_all(text, "");
            if let Some(table) = justless_views::tableview::format(&stripped, budget)
                && table.len() <= budget
            {
                return Some(table);
            }
        }
    }

    // 5. RFC 4180 CSV / TSV tables (run before structured logs so timestamped CSV
    //    keeps its column schema and sample rows).
    if text.len() <= justless_views::csvview::LIMIT
        && let Some(csv) = justless_views::csvview::format(text, budget)
        && csv.len() <= budget
    {
        return Some(csv);
    }

    // 6. Structured container / timestamped / level-prefixed logs.
    if text.len() <= MAX_STRUCTURED_BYTES
        && looks_like_structured_logs(text)
        && let Some(folded) = justless_views::logview::format(text, "", budget)
        && folded.len() <= budget
    {
        return Some(folded);
    }

    // 7. Multi-language stack traces / tracebacks (Python, Node, Rust, Go, Java).
    if text.len() <= MAX_STRUCTURED_BYTES
        && let Some(collapsed) =
            justless_views::stacktrace::collapse(text, Some(workspace_root), None)
    {
        if collapsed.len() <= budget {
            return Some(collapsed);
        }
        if let Some(bounded) = bounded_diagnostic_head_tail(&collapsed, budget) {
            return Some(bounded);
        }
    }

    // 8. Generic compaction floor (progress frames, hex/base64 runs, repeat folding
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
        return Some(source.to_owned());
    }
    bounded_diagnostic_head_tail(source, budget)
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
    let has_level = ["level", "lvl", "severity", "levelname", "log.level"]
        .iter()
        .any(|k| has_json_key(candidate, k));
    if has_level {
        return true;
    }
    let has_ts = ["ts", "timestamp", "time", "@timestamp", "datetime"]
        .iter()
        .any(|k| has_json_key(candidate, k));
    let has_msg = ["msg", "message", "event", "error", "err"]
        .iter()
        .any(|k| has_json_key(candidate, k));
    has_ts && has_msg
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
                || LOG_LOGFMT_LEVEL.is_match(body);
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
        for body_len in [100usize, 895, 896, 897, 898, 999, 1000, 3900] {
            for before in [8192usize, 10_000, 99_999, 1_234_567] {
                let total = exact_total_len(body_len, before).unwrap();
                let id = "a".repeat(OBSERVATION_ID_LEN);
                let footer =
                    format!("\n[justless recall {id} · compacted {total} of {before} bytes]");
                assert_eq!(body_len + footer.len(), total);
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
            ("buildkit", &bk_text, "[stdout:"),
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
}
