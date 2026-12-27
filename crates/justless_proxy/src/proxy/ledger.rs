//! The request ledger and the tool-result archive. A background worker archives
//! results and appends one JSON line per completed request, so neither can delay or
//! fail a request. `justless stats` reads the ledger back.

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub use super::plan::PrefixDrift;
use super::plan::{self, Request};
use justless_core::workspace::{Workspace, lock_state};
use justless_state::history::{human_bytes, now_ms, utc_date};
use justless_state::observations::{ToolCall, archive_tool_use, valid_tool_use_id};

/// Results larger than this are not archived.
const MAX_ARCHIVED: u64 = 32 * 1024 * 1024;
const MAX_LOG: u64 = 1024 * 1024;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Cleared {
    pub results: u64,
    pub bytes: u64,
    pub est_tokens: u64,
}

/// Newest `tool_result` text blocks compacted in the uncached live zone.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveCompacted {
    pub results: u64,
    pub bytes_before: u64,
    pub bytes_after: u64,
    pub saved_bytes: u64,
    pub est_tokens: u64,
}

/// One completed request. It holds no content and no header values; the only
/// identifiers are Claude Code's session, agent and request-class hints.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Record {
    pub ts: u64,
    pub session: Option<String>,
    pub agent: Option<String>,
    pub class: Option<String>,
    pub role: Option<String>,
    pub path: String,
    pub model: Option<String>,
    pub status: u16,
    pub mode: String,
    pub reason: Option<String>,
    pub uses: Option<u64>,
    pub boundary: Option<u64>,
    pub trigger: Option<u64>,
    pub keep: Option<u64>,
    #[serde(rename = "move")]
    pub movement: Option<String>,
    pub newly_cleared: Option<Cleared>,
    pub rewrite_est: Option<u64>,
    pub rewrite_api: Option<u64>,
    pub api_cleared_uses: Option<u64>,
    pub api_cleared_tokens: Option<u64>,
    pub mismatch: bool,
    pub repeats: u64,
    pub observed: Option<bool>,
    pub input: Option<u64>,
    pub cache_read: Option<u64>,
    pub cache_write: Option<u64>,
    pub output: Option<u64>,
    pub archived: u64,
    pub archived_bytes: u64,
    pub archive_skipped: u64,
    /// Newest `tool_result` text blocks compacted in the uncached live zone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_compacted: Option<LiveCompacted>,
    /// Prompt-cache prefix drift relative to the prior request for `(endpoint, model)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix_drift: Option<PrefixDrift>,
    /// Set on the request that first left a conversation to the client's clearing.
    pub client_managed_new: bool,
    pub ms: u64,
}

impl Record {
    /// Whether the request went to Anthropic's Messages API, whose results the
    /// proxy archives by tool_use ID. `path` holds the endpoint's name.
    fn is_messages_api(&self) -> bool {
        matches!(self.path.as_str(), "messages" | "count_tokens")
    }
}

/// Running totals for the summary `wrap` prints at exit.
#[derive(Clone, Debug, Default)]
pub struct Totals {
    /// Every request, probes included. None means the client bypassed the proxy.
    pub seen: u64,
    /// Requests to an endpoint the proxy plans: Messages, token counts, Chat
    /// Completions, Responses and Gemini `generateContent`.
    pub requests: u64,
    pub moves: u64,
    pub cold_moves: u64,
    /// Results the proxy's moves asked the API to clear.
    pub cleared_results: u64,
    pub tokens_not_sent: u64,
    /// Requests where the API cleared a different number of calls than planned.
    pub mismatches: u64,
    /// Results newly archived by tool_use ID from accepted Messages requests, and
    /// on the OpenAI and Gemini endpoints the originals live-zone compaction
    /// archived for accepted requests.
    pub archived: u64,
    pub client_managed: u64,
    /// Newest `tool_result` text blocks compacted in the live zone and bytes saved.
    /// On the OpenAI and Gemini endpoints only accepted requests count.
    pub live_compacted: u64,
    pub live_saved_bytes: u64,
}

pub enum Job {
    Done(Box<(Record, Option<Request>)>),
    Flush(Sender<()>),
}

/// Appends startup lines, fallbacks and errors to `.justless/proxy/proxy.log`. It
/// never holds bodies or header values.
#[derive(Clone)]
pub struct Log(Arc<Mutex<PathBuf>>);

impl Log {
    pub fn open(path: PathBuf) -> Self {
        // Keep only the last megabyte from earlier runs, refusing symlinks and
        // non-regular files on both read and rewrite.
        let trimmed_tail = justless_core::text::open_regular_nofollow(&path)
            .ok()
            .and_then(|mut file| {
                let meta = file.metadata().ok()?;
                if meta.len() <= MAX_LOG {
                    return None;
                }
                file.seek(SeekFrom::Start(meta.len() - MAX_LOG)).ok()?;
                let mut tail = Vec::new();
                file.read_to_end(&mut tail).ok()?;
                let start = tail.iter().position(|&b| b == b'\n').map_or(0, |i| i + 1);
                Some(tail[start..].to_vec())
            });
        if let Some(tail) = trimmed_tail
            && let Ok(mut out) = justless_core::text::open_regular_write_nofollow(&path)
            && out.set_len(0).is_ok()
        {
            let _ = out.write_all(&tail);
        }
        Self(Arc::new(Mutex::new(path)))
    }

    pub fn line(&self, text: &str) {
        let path = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let entry = format!("{} {text}\n", now_ms());
        let _ = justless_state::statusline::append(&path, entry.as_bytes());
    }
}

/// The call summary kept with an archived result, on one line of at most 160
/// characters: `PATTERN in PATH` for searches, `FILE:OFFSET+LIMIT` for partial
/// reads, else the first path, command or query in the input, else its JSON.
pub fn call_summary(tool: &str, input: &Value) -> String {
    const FIELDS: [&str; 9] = [
        "file_path",
        "path",
        "command",
        "pattern",
        "url",
        "query",
        "notebook_path",
        "description",
        "prompt",
    ];
    let text = |key: &str| input.get(key).and_then(Value::as_str);
    let number = |key: &str| input.get(key).and_then(Value::as_u64);
    let specific = match tool {
        "Grep" | "Glob" => text("pattern").map(|pattern| match text("path") {
            Some(path) => format!("{pattern} in {path}"),
            None => pattern.to_owned(),
        }),
        "Read" => text("file_path").map(|file| {
            let mut summary = file.to_owned();
            if let Some(offset) = number("offset") {
                summary.push_str(&format!(":{offset}"));
            }
            if let Some(limit) = number("limit") {
                summary.push_str(&format!("+{limit}"));
            }
            summary
        }),
        _ => None,
    };
    let text = specific
        .or_else(|| FIELDS.iter().find_map(|key| text(key)).map(str::to_owned))
        .unwrap_or_else(|| {
            if input.is_null() {
                String::new()
            } else {
                serde_json::to_string(input).unwrap_or_default()
            }
        });
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match collapsed.char_indices().nth(160) {
        Some((cut, _)) => format!("{}…", &collapsed[..cut]),
        None => collapsed,
    }
}

pub struct Worker {
    ws: Workspace,
    archive: bool,
    seen: HashSet<String>,
    log: Log,
    totals: Arc<Mutex<Totals>>,
}

impl Worker {
    pub fn new(ws: Workspace, archive: bool, log: Log, totals: Arc<Mutex<Totals>>) -> Self {
        Self {
            ws,
            archive,
            seen: HashSet::new(),
            log,
            totals,
        }
    }

    pub fn run(mut self, jobs: Receiver<Job>) {
        for job in jobs {
            match job {
                Job::Done(done) => {
                    let (mut record, request) = *done;
                    if self.archive
                        && let Some(request) = request
                    {
                        self.archive(&request, &mut record);
                    }
                    self.count(&record);
                    if let Err(error) = append(&self.ws, &record) {
                        self.log.line(&format!("ledger: {error:#}"));
                    }
                }
                Job::Flush(done) => {
                    let _ = done.send(());
                }
            }
        }
    }

    fn archive(&mut self, request: &Request, record: &mut Record) {
        for tool_use in &request.uses {
            let Some(at) = tool_use.result else {
                continue;
            };
            if self.seen.contains(&tool_use.id) || !valid_tool_use_id(&tool_use.id) {
                continue;
            }
            if tool_use.result_bytes > MAX_ARCHIVED {
                record.archive_skipped += 1;
                self.seen.insert(tool_use.id.clone());
                continue;
            }
            let block = request.block(at);
            let content = block.get("content").unwrap_or(&Value::Null);
            let input = &request.block(tool_use.call)["input"];
            let call = ToolCall {
                id: &tool_use.id,
                tool: &tool_use.name,
                summary: &call_summary(&tool_use.name, input),
                input,
            };
            match archive_tool_use(&self.ws, &call, content, block["is_error"] == true) {
                Ok(created) => {
                    self.seen.insert(tool_use.id.clone());
                    if created {
                        record.archived += 1;
                        record.archived_bytes += tool_use.result_bytes;
                    }
                }
                Err(error) => self.log.line(&format!("archive: {error:#}")),
            }
        }
    }

    fn count(&self, record: &Record) {
        let mut totals = self.totals.lock().unwrap_or_else(|e| e.into_inner());
        totals.seen += 1;
        totals.requests += u64::from(record.path != "other");
        totals.mismatches += u64::from(record.mismatch);
        if let Some(cleared) = &record.newly_cleared {
            totals.moves += 1;
            totals.cold_moves += u64::from(record.movement.as_deref() == Some("cold"));
            totals.cleared_results += cleared.results;
        }
        totals.tokens_not_sent += record.api_cleared_tokens.unwrap_or(0);
        totals.archived += record.archived;
        totals.client_managed += u64::from(record.client_managed_new);
        if let Some(live) = &record.live_compacted {
            // A Messages request counts what was sent, as it always has. The
            // OpenAI and Gemini endpoints have no tool_use index: the originals
            // compaction archived before sending are their archive, and only a
            // request the API accepted counts, so a retry is not counted twice.
            let messages = record.is_messages_api();
            let accepted = (200..300).contains(&record.status);
            if messages || accepted {
                totals.live_compacted += live.results;
                totals.live_saved_bytes += live.saved_bytes;
            }
            if !messages && accepted {
                totals.archived += live.results;
            }
        }
    }
}

fn ledger_dir(ws: &Workspace) -> PathBuf {
    ws.state.join("proxy")
}

fn append(ws: &Workspace, record: &Record) -> Result<()> {
    let dir = ledger_dir(ws);
    let _guard = lock_state(&dir.join("ledger.lock"))?;
    let month = &utc_date(record.ts)[..7];
    let path = dir.join(format!("requests-{month}.jsonl"));
    if let Ok(meta) = fs::symlink_metadata(&path)
        && !meta.is_file()
    {
        return Err(io::Error::new(ErrorKind::InvalidInput, "not a regular file").into());
    }
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut file = options.open(&path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(ErrorKind::InvalidInput, "not a regular file").into());
    }
    let mut line = serde_json::to_vec(record)?;
    line.push(b'\n');
    file.write_all(&line)?;
    Ok(())
}

fn is_zero_u64(n: &u64) -> bool {
    *n == 0
}

/// Aggregated count for one `(section, reason)` prompt-cache prefix drift cause.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DriftCause {
    pub section: String,
    pub reason: String,
    pub count: u64,
}

/// Totals over the ledger since a time, for `justless stats`.
#[derive(Debug, Default, Serialize)]
pub struct Report {
    requests: u64,
    cleared_requests: u64,
    client_managed_conversations: u64,
    fallbacks: u64,
    moves: Moves,
    newly_cleared: Cleared,
    recalled_bytes: u64,
    net_cleared_bytes: i64,
    warm_rewrite_tokens: u64,
    tokens_not_sent: u64,
    mismatches: u64,
    repeats: u64,
    unobserved: u64,
    archived_results: u64,
    archived_bytes: u64,
    live_compacted: LiveCompacted,
    #[serde(skip_serializing_if = "is_zero_u64")]
    prefix_drifts: u64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    prefix_drift_causes: Vec<DriftCause>,
    usage: Usage,
    token_estimate: &'static str,
    token_source: &'static str,
}

#[derive(Debug, Default, Serialize)]
struct Moves {
    cold: u64,
    payback: u64,
}

#[derive(Debug, Default, Serialize)]
struct Usage {
    input: u64,
    cache_read: u64,
    cache_write: u64,
    output: u64,
}

fn ledger_files(dir: &Path) -> Result<Option<Vec<PathBuf>>> {
    let listing = match fs::read_dir(dir) {
        Ok(listing) => listing,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let mut files = Vec::new();
    for entry in listing {
        let path = entry?.path();
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if name.starts_with("requests-") && name.ends_with(".jsonl") {
            files.push(path);
        }
    }
    files.sort();
    Ok((!files.is_empty()).then_some(files))
}

/// `None` when the proxy never ran in this project.
pub fn report(ws: &Workspace, since_ms: u64, recalled_bytes: u64) -> Result<Option<Report>> {
    let Some(files) = ledger_files(&ledger_dir(ws))? else {
        return Ok(None);
    };
    let mut report = Report {
        token_estimate: "UTF-8 bytes / 4",
        token_source: "API usage",
        ..Default::default()
    };
    // Monthly files that end before the window are skipped unread.
    let first = format!("requests-{}.jsonl", &utc_date(since_ms)[..7]);
    for path in files {
        if path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name < first.as_str())
        {
            continue;
        }
        // A named pipe or a device in a ledger's place is skipped rather than read
        // forever, and a line that is not UTF-8 is skipped like any other bad line.
        let mut file = match justless_state::history::open_regular(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::InvalidInput => continue,
            Err(error) => return Err(error.into()),
        };
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        for record in bytes
            .split(|&b| b == b'\n')
            .filter_map(|line| serde_json::from_slice::<Record>(line).ok())
            .filter(|record| record.ts >= since_ms)
        {
            report.add(&record);
        }
    }
    report.prefix_drift_causes.truncate(5);
    report.recalled_bytes = recalled_bytes;
    report.net_cleared_bytes =
        justless_state::history::net_bytes(report.newly_cleared.bytes, 0, recalled_bytes);
    Ok(Some(report))
}

impl Report {
    fn add(&mut self, record: &Record) {
        self.requests += 1;
        self.cleared_requests += u64::from(record.mode == "cleared");
        self.client_managed_conversations += u64::from(record.client_managed_new);
        self.fallbacks += u64::from(record.mode == "fallback");
        if let Some(cleared) = &record.newly_cleared {
            self.newly_cleared.results += cleared.results;
            self.newly_cleared.bytes += cleared.bytes;
            self.newly_cleared.est_tokens += cleared.est_tokens;
            match record.movement.as_deref() {
                Some("cold") => self.moves.cold += 1,
                _ => {
                    self.moves.payback += 1;
                    self.warm_rewrite_tokens += record.rewrite_api.unwrap_or(0);
                }
            }
        }
        self.tokens_not_sent += record.api_cleared_tokens.unwrap_or(0);
        self.mismatches += u64::from(record.mismatch);
        self.repeats += record.repeats;
        self.unobserved += u64::from(record.observed == Some(false));
        self.archived_results += record.archived;
        self.archived_bytes += record.archived_bytes;
        if let Some(live) = &record.live_compacted
            && (record.is_messages_api() || (200..300).contains(&record.status))
        {
            self.live_compacted.results += live.results;
            self.live_compacted.bytes_before += live.bytes_before;
            self.live_compacted.bytes_after += live.bytes_after;
            self.live_compacted.saved_bytes += live.saved_bytes;
            self.live_compacted.est_tokens += live.est_tokens;
        }
        if let Some(drift) = &record.prefix_drift {
            self.prefix_drifts += 1;
            if let Some(cause) = self
                .prefix_drift_causes
                .iter_mut()
                .find(|c| c.section == drift.section && c.reason == drift.reason)
            {
                cause.count += 1;
            } else {
                self.prefix_drift_causes.push(DriftCause {
                    section: drift.section.clone(),
                    reason: drift.reason.clone(),
                    count: 1,
                });
            }
            self.prefix_drift_causes.sort_by(|a, b| {
                b.count
                    .cmp(&a.count)
                    .then_with(|| a.section.cmp(&b.section))
                    .then_with(|| a.reason.cmp(&b.reason))
            });
        }
        self.usage.input += record.input.unwrap_or(0);
        self.usage.cache_read += record.cache_read.unwrap_or(0);
        self.usage.cache_write += record.cache_write.unwrap_or(0);
        self.usage.output += record.output.unwrap_or(0);
    }

    pub fn json(&self) -> Value {
        serde_json::to_value(self).unwrap_or_else(|_| json!(null))
    }

    /// `justless` starts the commands it names. See [`Workspace::justless`].
    pub fn print(&self, days: u64, justless: &str) {
        let plural = |n: u64, one: &str, many: &str| {
            format!("{} {}", thousands(n), if n == 1 { one } else { many })
        };
        println!("\nRequest boundary (justless proxy), last {days} day(s)");
        println!(
            "  {} · clearing requested on {} · {} left to Claude Code's own clearing · {}",
            plural(self.requests, "request", "requests"),
            thousands(self.cleared_requests),
            plural(
                self.client_managed_conversations,
                "conversation",
                "conversations"
            ),
            plural(self.fallbacks, "refusal", "refusals"),
        );
        let moves = self.moves.cold + self.moves.payback;
        if moves == 0 {
            println!("  No old tool results cleared yet");
        } else {
            let mut kinds = Vec::new();
            if self.moves.cold > 0 {
                kinds.push(format!(
                    "{} on an expired cache",
                    thousands(self.moves.cold)
                ));
            }
            if self.moves.payback > 0 {
                kinds.push(format!(
                    "{} on a warm cache ({} tokens written to cache on {}, reported by the API)",
                    thousands(self.moves.payback),
                    short(self.warm_rewrite_tokens),
                    if self.moves.payback == 1 {
                        "that request"
                    } else {
                        "those requests"
                    }
                ));
            }
            println!(
                "  {} ({}, about {} tokens estimated) in {}: {}",
                plural(
                    self.newly_cleared.results,
                    "old tool result marked for clearing",
                    "old tool results marked for clearing"
                ),
                human_bytes(self.newly_cleared.bytes),
                short(self.newly_cleared.est_tokens),
                plural(moves, "clear", "clears"),
                kinds.join(", ")
            );
        }
        println!(
            "  {} initially marked for clearing · {} returned by proxy archive recalls · {} net",
            human_bytes(self.newly_cleared.bytes),
            human_bytes(self.recalled_bytes),
            justless_state::history::signed_bytes(self.net_cleared_bytes)
        );
        println!(
            "  {} input tokens not sent to the model, summed over requests as reported by the API",
            short(self.tokens_not_sent)
        );
        if self.repeats > 0 {
            println!(
                "  {} a cleared call with no file change in between",
                plural(self.repeats, "read repeated", "reads repeated")
            );
        }
        if self.mismatches > 0 {
            println!(
                "  {} where the API cleared a different number of calls than planned",
                plural(self.mismatches, "request", "requests")
            );
        }
        if self.unobserved > 0 {
            println!(
                "  {} relayed without being counted",
                plural(
                    self.unobserved,
                    "compressed response",
                    "compressed responses"
                )
            );
        }
        println!(
            "  {} ({}). `{justless} recall --list TEXT` finds one.",
            plural(
                self.archived_results,
                "tool result archived",
                "tool results archived"
            ),
            human_bytes(self.archived_bytes)
        );
        if self.live_compacted.results > 0 {
            println!(
                "  {} in the uncached live zone ({} → {}, {} saved, about {} tokens estimated)",
                plural(
                    self.live_compacted.results,
                    "newest tool result compacted",
                    "newest tool results compacted"
                ),
                human_bytes(self.live_compacted.bytes_before),
                human_bytes(self.live_compacted.bytes_after),
                human_bytes(self.live_compacted.saved_bytes),
                short(self.live_compacted.est_tokens),
            );
        }
        if self.prefix_drifts > 0 {
            let causes: Vec<String> = self
                .prefix_drift_causes
                .iter()
                .take(3)
                .map(|c| format!("{} {} ({})", c.section, c.reason, thousands(c.count)))
                .collect();
            println!(
                "  {} detected (prompt cache prefix diverged: {})",
                plural(self.prefix_drifts, "prefix drift", "prefix drifts"),
                causes.join(", ")
            );
        }
    }
}

/// 1204 as `1,204`.
pub fn thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// A token count with three significant digits: `812`, `81.2K`, `100K`, `2.91M`.
pub fn short(n: u64) -> String {
    let scaled = |value: f64, suffix: &str| {
        let text = if value >= 100.0 {
            format!("{value:.0}")
        } else if value >= 10.0 {
            format!("{value:.1}")
        } else {
            format!("{value:.2}")
        };
        let text = if text.contains('.') {
            text.trim_end_matches('0').trim_end_matches('.').to_owned()
        } else {
            text
        };
        format!("{text}{suffix}")
    };
    match n {
        0..1000 => n.to_string(),
        1000..999_500 => scaled(n as f64 / 1e3, "K"),
        _ => scaled(n as f64 / 1e6, "M"),
    }
}

impl From<&plan::Move> for Cleared {
    fn from(movement: &plan::Move) -> Self {
        Self {
            results: movement.results,
            bytes: movement.bytes,
            est_tokens: movement.tokens,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_counts() {
        assert_eq!(thousands(0), "0");
        assert_eq!(thousands(1204), "1,204");
        assert_eq!(thousands(1_234_567), "1,234,567");
        assert_eq!(short(812), "812");
        assert_eq!(short(81_233), "81.2K");
        assert_eq!(short(100_000), "100K");
        assert_eq!(short(2_910_000), "2.91M");
        assert_eq!(short(1_500_000), "1.5M");
        assert_eq!(short(999_999), "1M");
    }

    #[test]
    fn reports_skip_months_before_the_window() {
        let dir = tempfile::tempdir().unwrap();
        let ws = Workspace {
            root: dir.path().to_owned(),
            cwd: dir.path().to_owned(),
            state: dir.path().join(".justless"),
            origin: dir.path().to_owned(),
        };
        let proxy = ledger_dir(&ws);
        fs::create_dir_all(&proxy).unwrap();
        let line = |ts: u64| {
            let record = Record {
                ts,
                path: "messages".into(),
                ..Default::default()
            };
            serde_json::to_string(&record).unwrap() + "\n"
        };
        let january = 1_767_571_200_000;
        let november = 1_793_836_800_000;
        fs::write(proxy.join("requests-2026-01.jsonl"), line(january)).unwrap();
        // An unreadable older month is never opened.
        fs::write(proxy.join("requests-2025-12.jsonl"), b"\xff not json").unwrap();
        fs::write(proxy.join("requests-2026-11.jsonl"), line(november)).unwrap();
        assert_eq!(report(&ws, november - 1, 0).unwrap().unwrap().requests, 1);
        assert_eq!(report(&ws, january - 1, 0).unwrap().unwrap().requests, 2);
    }

    #[test]
    fn reports_skip_corrupt_lines_and_ledgers_that_are_not_regular_files() {
        let dir = tempfile::tempdir().unwrap();
        let ws = Workspace {
            root: dir.path().to_owned(),
            cwd: dir.path().to_owned(),
            state: dir.path().join(".justless"),
            origin: dir.path().to_owned(),
        };
        let proxy = ledger_dir(&ws);
        fs::create_dir_all(&proxy).unwrap();
        let november = 1_793_836_800_000;
        let mut text = serde_json::to_vec(&Record {
            ts: november,
            path: "messages".into(),
            ..Default::default()
        })
        .unwrap();
        // A torn line that is not UTF-8 costs that line, never the report.
        let good = text.clone();
        text.extend_from_slice(b"\n{\"ts\":\xe2\x80\n");
        text.extend_from_slice(&good);
        text.push(b'\n');
        fs::write(proxy.join("requests-2026-11.jsonl"), text).unwrap();
        #[cfg(unix)]
        {
            // A named pipe in a ledger's place is skipped, not read forever.
            let made = std::process::Command::new("mkfifo")
                .arg(proxy.join("requests-2026-12.jsonl"))
                .status()
                .unwrap();
            assert!(made.success());
        }
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let requests = report(&ws, november - 1, 0)
                .map(|report| report.map(|report| report.requests))
                .map_err(|error| error.to_string());
            let _ = sender.send(requests);
        });
        let requests = receiver
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the report blocked on a named pipe");
        assert_eq!(requests, Ok(Some(2)));
    }

    #[test]
    fn totals_count_openai_and_gemini_compaction_only_when_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let ws = Workspace {
            root: dir.path().to_owned(),
            cwd: dir.path().to_owned(),
            state: dir.path().join(".justless"),
            origin: dir.path().to_owned(),
        };
        let totals = Arc::new(Mutex::new(Totals::default()));
        let log = Log::open(dir.path().join("proxy.log"));
        let worker = Worker::new(ws, true, log, totals.clone());
        let live = LiveCompacted {
            results: 2,
            bytes_before: 90_000,
            bytes_after: 6_000,
            saved_bytes: 84_000,
            est_tokens: 21_000,
        };
        let record = |path: &str, status: u16, archived: u64| Record {
            path: path.into(),
            status,
            archived,
            live_compacted: Some(live.clone()),
            ..Default::default()
        };
        // An accepted request counts its compacted originals as archived; a
        // rejected one, such as a rate-limited try that the client repeats,
        // counts nothing. Messages requests count as they always have.
        for (path, status, archived) in [
            ("responses", 200, 0),
            ("chat_completions", 429, 0),
            ("gemini", 200, 0),
            ("messages", 500, 0),
            ("messages", 200, 5),
        ] {
            worker.count(&record(path, status, archived));
        }
        let totals = totals.lock().unwrap();
        assert_eq!((totals.seen, totals.requests), (5, 5));
        assert_eq!(totals.live_compacted, 8);
        assert_eq!(totals.live_saved_bytes, 4 * 84_000);
        assert_eq!(totals.archived, 2 + 2 + 5);
    }

    #[test]
    fn stats_report_ignores_failed_openai_and_gemini_live_compaction_retries() {
        let live = LiveCompacted {
            results: 2,
            bytes_before: 90_000,
            bytes_after: 6_000,
            saved_bytes: 84_000,
            est_tokens: 21_000,
        };
        let mut report = Report::default();
        for (path, status) in [
            ("responses", 429),
            ("responses", 200),
            ("chat_completions", 502),
            ("gemini", 503),
            ("gemini", 200),
            ("messages", 500),
        ] {
            report.add(&Record {
                path: path.into(),
                status,
                live_compacted: Some(live.clone()),
                ..Default::default()
            });
        }
        // Only the two accepted OpenAI/Gemini requests plus Messages count.
        assert_eq!(report.live_compacted.results, 6);
        assert_eq!(report.live_compacted.saved_bytes, 3 * 84_000);
    }

    #[cfg(unix)]
    #[test]
    fn log_and_append_refuse_named_pipes() {
        let dir = tempfile::tempdir().unwrap();
        let ws = Workspace {
            root: dir.path().to_owned(),
            cwd: dir.path().to_owned(),
            state: dir.path().join(".justless"),
            origin: dir.path().to_owned(),
        };
        let proxy_dir = ledger_dir(&ws);
        fs::create_dir_all(&proxy_dir).unwrap();
        let log_fifo = proxy_dir.join("proxy.log");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&log_fifo)
                .status()
                .unwrap()
                .success()
        );
        let month = &utc_date(1_793_836_800_000)[..7];
        let ledger_fifo = proxy_dir.join(format!("requests-{month}.jsonl"));
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&ledger_fifo)
                .status()
                .unwrap()
                .success()
        );
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let log = Log::open(log_fifo);
            log.line("hello");
            let res = append(
                &ws,
                &Record {
                    ts: 1_793_836_800_000,
                    path: "responses".into(),
                    ..Default::default()
                },
            );
            let _ = tx.send(res.is_err());
        });
        let append_errored = rx
            .recv_timeout(std::time::Duration::from_secs(3))
            .expect("log or ledger append blocked on a named pipe");
        assert!(append_errored);
    }

    #[test]
    fn summarizes_calls_on_one_short_line() {
        assert_eq!(
            call_summary("Bash", &json!({"command":"cargo  test\n --locked"})),
            "cargo test --locked"
        );
        assert_eq!(
            call_summary("Edit", &json!({"description":"d","file_path":"src/a.rs"})),
            "src/a.rs"
        );
        assert_eq!(call_summary("x", &json!({"n":1})), "{\"n\":1}");
        let long = call_summary("Task", &json!({"prompt":"é".repeat(300)}));
        assert_eq!(long.chars().count(), 161);
        // Searches lead with their pattern; partial reads show their range.
        assert_eq!(
            call_summary("Grep", &json!({"pattern":"parse_trade","path":"/repo/src"})),
            "parse_trade in /repo/src"
        );
        assert_eq!(
            call_summary("Glob", &json!({"pattern":"**/*_test.rs"})),
            "**/*_test.rs"
        );
        assert_eq!(
            call_summary(
                "Read",
                &json!({"file_path":"/repo/src/lib.rs","offset":900,"limit":200})
            ),
            "/repo/src/lib.rs:900+200"
        );
        assert_eq!(
            call_summary("Read", &json!({"file_path":"/repo/src/lib.rs"})),
            "/repo/src/lib.rs"
        );
    }

    #[cfg(unix)]
    #[test]
    fn log_open_refuses_symlinks_even_when_target_exceeds_max_log() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("outside-target.txt");
        let mut original = b"SENTINEL_FIRST_LINE\n".to_vec();
        original.extend(std::iter::repeat_n(b'x', (MAX_LOG as usize) + 4096));
        original.push(b'\n');
        fs::write(&target, &original).unwrap();

        let link = dir.path().join("proxy.log");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let log = Log::open(link);
        log.line("should-not-write-through-symlink");

        // Target file must remain 100% untouched (neither truncated nor appended).
        assert_eq!(fs::read(&target).unwrap(), original);

        // Normal regular file exceeding MAX_LOG is still trimmed safely.
        let regular = dir.path().join("regular.log");
        fs::write(&regular, &original).unwrap();
        let _ = Log::open(regular.clone());
        let trimmed = fs::read(&regular).unwrap();
        assert!(trimmed.len() <= MAX_LOG as usize);
        assert!(!trimmed.starts_with(b"SENTINEL_FIRST_LINE"));
    }
}
