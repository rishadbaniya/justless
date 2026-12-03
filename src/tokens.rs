//! Claude Code session-transcript token usage reporting.
//!
//! Pure byte-to-token conversion ratios and content classification live in
//! [`crate::tokens_core`], re-exported here for callers in analytics.
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Provider-reported token counts.
#[derive(Default, Clone, Serialize)]
pub(crate) struct Usage {
    /// Responses billed to the model: one per request, plus one per advisor call.
    pub requests: u64,
    pub input_tokens: u64,
    pub cache_creation_input_tokens: u64,
    pub cache_read_input_tokens: u64,
    pub output_tokens: u64,
}

/// Transcripts are not ours, so their counts are added without overflowing.
impl Usage {
    fn add(&mut self, counts: &Counts) {
        let add = |total: &mut u64, count: Option<u64>| {
            *total = total.saturating_add(count.unwrap_or(0));
        };
        add(&mut self.input_tokens, counts.input_tokens);
        add(
            &mut self.cache_creation_input_tokens,
            counts.cache_creation_input_tokens,
        );
        add(
            &mut self.cache_read_input_tokens,
            counts.cache_read_input_tokens,
        );
        add(&mut self.output_tokens, counts.output_tokens);
    }

    fn merge(&mut self, other: &Usage) {
        self.requests = self.requests.saturating_add(other.requests);
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.cache_creation_input_tokens = self
            .cache_creation_input_tokens
            .saturating_add(other.cache_creation_input_tokens);
        self.cache_read_input_tokens = self
            .cache_read_input_tokens
            .saturating_add(other.cache_read_input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
    }

    fn tokens(&self) -> u64 {
        self.input_tokens
            .saturating_add(self.cache_creation_input_tokens)
            .saturating_add(self.cache_read_input_tokens)
            .saturating_add(self.output_tokens)
    }
}

#[derive(Serialize)]
pub(crate) struct ModelUsage {
    pub model: String,
    #[serde(flatten)]
    pub usage: Usage,
}

/// What Claude Code's sessions for a workspace recorded.
#[derive(Default, Serialize)]
pub(crate) struct Sessions {
    #[serde(skip)]
    pub directory: PathBuf,
    pub sessions: u64,
    /// Requests that subagents made, their advisor calls included, part of
    /// `requests`.
    pub subagent_requests: u64,
    #[serde(flatten)]
    pub total: Usage,
    /// Most tokens first.
    pub models: Vec<ModelUsage>,
}

/// The fields read from a transcript line. The rest, content included, is
/// skipped without being kept.
#[derive(Deserialize)]
struct Line<'a> {
    #[serde(borrow)]
    timestamp: Option<Cow<'a, str>>,
    #[serde(rename = "requestId", borrow)]
    request_id: Option<Cow<'a, str>>,
    #[serde(rename = "isSidechain", default)]
    sidechain: bool,
    #[serde(borrow)]
    message: Option<Message<'a>>,
}

#[derive(Deserialize)]
struct Message<'a> {
    #[serde(borrow)]
    id: Option<Cow<'a, str>>,
    #[serde(borrow)]
    model: Option<Cow<'a, str>>,
    #[serde(borrow)]
    usage: Option<Counts<'a>>,
}

#[derive(Deserialize)]
struct Counts<'a> {
    #[serde(rename = "type", borrow)]
    kind: Option<Cow<'a, str>>,
    #[serde(borrow)]
    model: Option<Cow<'a, str>>,
    input_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
    cache_read_input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    #[serde(borrow)]
    iterations: Option<Vec<Counts<'a>>>,
}

#[inline]
fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    let Some((&first, rest)) = needle.split_first() else {
        return true;
    };
    let mut pos = 0;
    while let Some(offset) = haystack[pos..].iter().position(|&b| b == first) {
        let start = pos + offset + 1;
        if haystack.get(start..start + rest.len()) == Some(rest) {
            return true;
        }
        pos = start;
    }
    false
}

fn with_model(models: &mut BTreeMap<String, Usage>, model: &str, update: impl FnOnce(&mut Usage)) {
    if let Some(usage) = models.get_mut(model) {
        update(usage);
    } else {
        let mut usage = Usage::default();
        update(&mut usage);
        models.insert(model.to_owned(), usage);
    }
}

/// An RFC 3339 UTC timestamp with milliseconds, as Claude Code writes them, so
/// that the two compare as strings.
fn iso(ms: u64) -> String {
    let day = ms % 86_400_000;
    format!(
        "{}T{:02}:{:02}:{:02}.{:03}Z",
        crate::text::utc_date(ms),
        day / 3_600_000,
        day / 60_000 % 60,
        day / 1000 % 60,
        day % 1000
    )
}

/// Usage that Claude Code recorded at or after `since_ms` in the sessions it keeps
/// for `root`, subagent transcripts included. A response is written once per
/// content block and a resumed session copies earlier ones, so each message counts
/// once. When a response lists `iterations`, they are its billed parts: the
/// model's own and those of an advisor, each under its model. `None` when the
/// Claude Code configuration directory cannot be located.
pub(crate) fn sessions(root: &Path, since_ms: u64) -> Option<Sessions> {
    Some(sessions_in(
        crate::discover::transcript_dir(root)?,
        since_ms,
    ))
}

/// [`sessions`] for the transcripts under `directory`.
fn sessions_in(directory: PathBuf, since_ms: u64) -> Sessions {
    let mut files = Vec::new();
    let since = UNIX_EPOCH + Duration::from_millis(since_ms);
    crate::discover::transcripts(&directory, since, 6, &mut files);
    files.sort();
    let since_iso = iso(since_ms);
    let mut seen: HashSet<String> = HashSet::new();
    let mut models: BTreeMap<String, Usage> = BTreeMap::new();
    let mut sessions = BTreeSet::new();
    let mut subagent_requests = 0u64;
    let mut bytes = Vec::new();
    for file in &files {
        let Ok(handle) = File::open(file) else {
            continue;
        };
        let mut reader = BufReader::new(handle);
        let mut file_counted = false;
        loop {
            bytes.clear();
            // The end of the file or a read error; `read_until` retries interruptions.
            if !matches!(reader.read_until(b'\n', &mut bytes), Ok(1..)) {
                break;
            }
            if !contains_bytes(&bytes, b"\"usage\"") {
                continue;
            }
            // A tool result may hold bytes that are not UTF-8; they affect only
            // their own line.
            let line = String::from_utf8_lossy(&bytes);
            let Ok(entry) = serde_json::from_str::<Line<'_>>(&line) else {
                continue;
            };
            let Some(Message {
                id,
                model,
                usage: Some(usage),
            }) = entry.message
            else {
                continue;
            };
            let model = model.as_deref().unwrap_or("unknown");
            if model == "<synthetic>"
                || entry
                    .timestamp
                    .as_deref()
                    .is_some_and(|time| time < since_iso.as_str())
            {
                continue;
            }
            if let Some(key) = id.or(entry.request_id) {
                if seen.contains(key.as_ref()) {
                    continue;
                }
                seen.insert(key.into_owned());
            }
            // <session>.jsonl and everything under <session>/ belong to one session.
            if !file_counted {
                file_counted = true;
                if let Some(first) = file
                    .strip_prefix(&directory)
                    .ok()
                    .and_then(|relative| relative.components().next())
                {
                    let name = first.as_os_str().to_string_lossy();
                    let session = name.strip_suffix(".jsonl").unwrap_or(&name);
                    if !sessions.contains(session) {
                        sessions.insert(session.to_owned());
                    }
                }
            }
            let mut calls = 1u64;
            match usage.iterations.as_deref() {
                Some(parts) if !parts.is_empty() => {
                    with_model(&mut models, model, |u| {
                        u.requests = u.requests.saturating_add(1);
                    });
                    for part in parts {
                        let owner = part.model.as_deref().unwrap_or(model);
                        with_model(&mut models, owner, |u| {
                            u.add(part);
                            if part.kind.as_deref() == Some("advisor_message") {
                                u.requests = u.requests.saturating_add(1);
                                calls = calls.saturating_add(1);
                            }
                        });
                    }
                }
                _ => with_model(&mut models, model, |u| {
                    u.requests = u.requests.saturating_add(1);
                    u.add(&usage);
                }),
            }
            if entry.sidechain {
                subagent_requests = subagent_requests.saturating_add(calls);
            }
        }
    }
    let mut report = Sessions {
        directory,
        sessions: sessions.len() as u64,
        subagent_requests,
        ..Sessions::default()
    };
    for usage in models.values() {
        report.total.merge(usage);
    }
    report.models = models
        .into_iter()
        .map(|(model, usage)| ModelUsage { model, usage })
        .collect();
    report.models.sort_by(|a, b| {
        b.usage
            .tokens()
            .cmp(&a.usage.tokens())
            .then(a.model.cmp(&b.model))
    });
    report
}

/// `stats --sessions` in JSON.
pub(crate) fn sessions_json(found: Option<&Sessions>, days: u64) -> Value {
    let Some(found) = found else {
        return Value::Null;
    };
    let mut value = serde_json::to_value(found).unwrap_or(Value::Null);
    if let Value::Object(map) = &mut value {
        map.insert("days".into(), json!(days));
        map.insert(
            "note".into(),
            json!("provider-reported usage of every request, not Justless savings"),
        );
    }
    value
}

fn short(n: u64) -> String {
    match n {
        0..1000 => n.to_string(),
        1000..1_000_000 => format!("{:.1}k", n as f64 / 1e3),
        1_000_000..1_000_000_000 => format!("{:.1}M", n as f64 / 1e6),
        _ => format!("{:.2}B", n as f64 / 1e9),
    }
}

/// `stats --sessions` as text: a block apart from the savings.
pub(crate) fn print_sessions(found: Option<&Sessions>, days: u64) {
    println!(
        "\nClaude Code usage in this workspace's sessions, last {days} day(s), as the provider reported it. This is total usage, not savings."
    );
    let Some(found) = found else {
        println!("  Cannot locate the Claude Code configuration directory.");
        return;
    };
    if found.total.requests == 0 {
        println!(
            "  No requests recorded under {}.",
            found.directory.display()
        );
        return;
    }
    println!(
        "  {} session(s) · {} request(s), {} from subagents",
        found.sessions, found.total.requests, found.subagent_requests
    );
    let wide = found
        .models
        .iter()
        .map(|m| m.model.chars().count().min(28))
        .max()
        .unwrap_or(0)
        .max(5);
    println!(
        "  {:<wide$}  {:>8}  {:>8}  {:>11}  {:>10}  {:>8}",
        "model", "requests", "input", "cache write", "cache read", "output"
    );
    let rows = found
        .models
        .iter()
        .map(|m| (crate::text::short(&m.model, 28), &m.usage))
        .chain(std::iter::once(("total".to_owned(), &found.total)));
    for (label, u) in rows {
        println!(
            "  {label:<wide$}  {:>8}  {:>8}  {:>11}  {:>10}  {:>8}",
            u.requests,
            short(u.input_tokens),
            short(u.cache_creation_input_tokens),
            short(u.cache_read_input_tokens),
            short(u.output_tokens)
        );
    }
}

#[cfg(test)]
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_usage_counts_each_response_once_by_model_and_skips_content() {
        let home = tempfile::TempDir::new().unwrap();
        let dir = home.path().join("-work-shop");
        std::fs::create_dir_all(dir.join("s1/subagents")).unwrap();
        let line = |id: &str, time: &str, sidechain: bool, usage: Value| {
            json!({"type": "assistant", "timestamp": time, "isSidechain": sidechain,
                   "requestId": format!("req-{id}"),
                   "message": {"id": id, "model": "claude-opus-5-5", "usage": usage,
                               "content": [{"type": "text", "text": "SECRET-CONTENT"}]}})
            .to_string()
        };
        let plain = json!({"input_tokens": 2, "cache_creation_input_tokens": 100,
                           "cache_read_input_tokens": 1000, "output_tokens": 50});
        let advised = json!({"input_tokens": 4, "cache_creation_input_tokens": 10,
            "cache_read_input_tokens": 500, "output_tokens": 30, "iterations": [
                {"type": "message", "input_tokens": 4, "cache_creation_input_tokens": 10,
                 "cache_read_input_tokens": 500, "output_tokens": 30},
                {"type": "advisor_message", "model": "claude-fable-5-2", "input_tokens": 600,
                 "output_tokens": 70}]});
        let main = [
            line("m1", "2026-11-19T10:00:00.000Z", false, plain.clone()),
            // The same response again, for its second content block.
            line("m1", "2026-11-19T10:00:00.000Z", false, plain.clone()),
            line("m2", "2026-11-19T10:01:00.000Z", false, advised),
            line("old", "2020-01-01T00:00:00.000Z", false, plain.clone()),
            line("syn", "2026-11-19T10:02:00.000Z", false, plain.clone())
                .replace("claude-opus-5-5", "<synthetic>"),
            r#"{"type":"user","message":{"role":"user","content":"usage"}}"#.to_owned(),
        ];
        std::fs::write(dir.join("s1.jsonl"), main.join("\n")).unwrap();
        std::fs::write(
            dir.join("s1/subagents/agent-a.jsonl"),
            line("a1", "2026-11-19T10:03:00.000Z", true, plain.clone()),
        )
        .unwrap();
        // A resumed session copies the first response.
        std::fs::write(
            dir.join("s2.jsonl"),
            line("m1", "2026-11-19T10:00:00.000Z", false, plain),
        )
        .unwrap();

        let since = 1_763_000_000_000; // 2025-11-13
        let found = sessions_in(dir, since);
        assert_eq!((found.sessions, found.subagent_requests), (1, 1));
        let usage = |model: &str| {
            &found
                .models
                .iter()
                .find(|m| m.model == model)
                .unwrap()
                .usage
        };
        let opus = usage("claude-opus-5-5");
        assert_eq!(
            (
                opus.requests,
                opus.input_tokens,
                opus.cache_creation_input_tokens
            ),
            (3, 2 + 4 + 2, 100 + 10 + 100)
        );
        assert_eq!(
            (opus.cache_read_input_tokens, opus.output_tokens),
            (2500, 130)
        );
        let fable = usage("claude-fable-5-2");
        assert_eq!(
            (fable.requests, fable.input_tokens, fable.output_tokens),
            (1, 600, 70)
        );
        assert_eq!(found.total.requests, 4);
        let json = sessions_json(Some(&found), 7).to_string();
        assert!(!json.contains("SECRET") && json.contains("\"cache_read_input_tokens\":2500"));
    }

    fn response(id: &str, model: &str, usage: Value) -> String {
        json!({"type": "assistant", "timestamp": "2026-11-19T10:00:00.000Z",
               "message": {"id": id, "model": model, "usage": usage,
                           "content": [{"type": "text", "text": "TEXT"}]}})
        .to_string()
    }

    #[test]
    fn session_usage_reads_past_lines_that_are_not_utf8() {
        let home = tempfile::TempDir::new().unwrap();
        let dir = home.path().join("-work-shop");
        std::fs::create_dir_all(&dir).unwrap();
        let usage = json!({"input_tokens": 10, "output_tokens": 5});
        let mut bytes = Vec::new();
        for (id, text) in [
            ("m1", &b"TEXT"[..]),
            ("m2", b"bad \xff byte"),
            ("m3", b"TEXT"),
        ] {
            let line = response(id, "claude-opus-5-5", usage.clone());
            let (before, after) = line.split_once("TEXT").unwrap();
            bytes.extend_from_slice(before.as_bytes());
            bytes.extend_from_slice(text);
            bytes.extend_from_slice(after.as_bytes());
            bytes.push(b'\n');
            // A tool result that is not UTF-8 between two responses.
            bytes.extend_from_slice(b"{\"type\":\"user\",\"content\":\"\xfe\xff\"}\n");
        }
        bytes.extend_from_slice(b"not json, \"usage\"\n");
        std::fs::write(dir.join("s1.jsonl"), bytes).unwrap();
        let found = sessions_in(dir, 0);
        assert_eq!(
            (found.total.requests, found.total.input_tokens),
            (3, 30),
            "every response counts"
        );
    }

    #[test]
    fn session_usage_saturates_instead_of_overflowing() {
        let home = tempfile::TempDir::new().unwrap();
        let dir = home.path().join("-work-shop");
        std::fs::create_dir_all(&dir).unwrap();
        let huge = json!({"input_tokens": u64::MAX, "cache_read_input_tokens": u64::MAX,
                          "output_tokens": 1});
        let lines = [
            response("m1", "claude-opus-5-5", huge.clone()),
            response("m2", "claude-opus-5-5", huge.clone()),
            response("m3", "claude-fable-5-2", huge),
        ];
        std::fs::write(dir.join("s1.jsonl"), lines.join("\n")).unwrap();
        let found = sessions_in(dir, 0);
        assert_eq!(found.total.requests, 3);
        assert_eq!(found.total.input_tokens, u64::MAX);
        assert_eq!(found.total.output_tokens, 3);
        assert_eq!(found.total.tokens(), u64::MAX);
        assert_eq!(found.models[0].usage.tokens(), u64::MAX);
    }
}
