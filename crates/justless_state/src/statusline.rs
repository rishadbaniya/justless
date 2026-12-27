//! Claude Code status line: the current session's Justless savings on one line.
//!
//! The contract, from <https://code.claude.com/docs/en/statusline>:
//!
//! - Settings name it as `"statusLine": {"type": "command", "command": "…"}` in
//!   user or project settings. `padding`, `refreshInterval` and
//!   `hideVimModeIndicator` are optional.
//! - The command runs in a shell (Git Bash or PowerShell on Windows) when a
//!   session starts or resumes and again after each new assistant message, after
//!   `/compact` and on a few UI changes. Updates are debounced at 300 ms, and a
//!   new update cancels a command still running.
//! - The command receives session JSON on stdin, including `session_id`,
//!   `transcript_path`, `cwd`, `workspace.current_dir`, `workspace.project_dir`
//!   and `cost.total_duration_ms`. Fields can be absent or null early on.
//! - Claude Code shows what the command prints to stdout, one row per line, once
//!   it exits 0. A non-zero exit or empty output blanks the row. ANSI colors are
//!   allowed, but plain single-line text renders most reliably. `COLUMNS` holds
//!   the terminal width.
//!
//! Settings precedence, from <https://code.claude.com/docs/en/settings#settings-precedence>:
//! managed, command line, `.claude/settings.local.json`, `.claude/settings.json`,
//! then the user's `~/.claude/settings.json` (under `CLAUDE_CONFIG_DIR` when set).
//! A key set higher overrides the same key lower down. The local file holds
//! personal overrides for one project, and Claude Code skips a settings file with
//! invalid JSON after reporting it.
//!
//! Hooks, from <https://code.claude.com/docs/en/hooks>, run in the session's
//! current directory with `CLAUDE_PROJECT_DIR` set to the project root where the
//! session started.
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, IsTerminal, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use clap::Command;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::history::{net_bytes, now_ms, utc_date};
use justless_core::text::{
    open_regular, open_regular_nofollow, read_regular, read_regular_to_string,
};
use justless_core::tokens_core::Content;
use justless_core::workspace::{Workspace, lock_state, private_dir, write_json, write_text};

/// The command `init --statusline` installs. Other setup code matches it to tell
/// a Justless status line from the user's own.
pub const COMMAND: &str = "justless statusline";
/// What the status line prints when it cannot read the project.
const FALLBACK: &str = "justless";
/// Maximum session JSON bytes read from stdin.
const STDIN_SCAN: u64 = 1 << 20;
/// How much of a transcript is read to find when its session began.
const TRANSCRIPT_SCAN: u64 = 1 << 20;
/// Maximum bytes read from one run's `record.json`.
const RECORD_SCAN: u64 = 1 << 20;
/// A run record is written once, when its command finishes. Records modified
/// this long before the session began are skipped without being read.
const RECORD_SLACK_MS: u64 = 60_000;
/// Session ledgers and root lists untouched for this long are removed when a new
/// one starts.
const LEDGER_DAYS: u64 = 30;
/// The settings file `init --statusline` writes, relative to the project root.
const LOCAL: &str = ".claude/settings.local.json";
/// How much of a session's root list is read.
const ROOTS_SCAN: u64 = 64 << 10;
/// Maximum nested projects aggregated from a session's `.roots` list.
const MAX_NESTED_WORKSPACES: usize = 64;
/// Maximum bytes read from the tail of each monthly proxy ledger file.
const PROXY_SCAN: u64 = 8 << 20;
/// Maximum recent monthly proxy ledger files scanned per workspace.
const PROXY_MAX_FILES: usize = 6;
/// Setup record filename shared with `justless init --remove`.
const SETUP_RECORD: &str = "setup.json";

pub fn command() -> Command<'static> {
    Command::new("statusline").about(
        "Print this session's estimated savings for Claude Code's status line (reads session JSON on stdin)",
    )
}

/// Prints one line and never fails: Claude Code blanks the status line on a
/// non-zero exit, so any error or panic prints the bare fallback instead.
pub fn run(root: Option<&Path>) {
    let input = read_input();
    let width = std::env::var("COLUMNS")
        .ok()
        .and_then(|columns| columns.trim().parse::<usize>().ok())
        .filter(|&columns| columns > 0);
    let line = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        line(root, &input, now_ms(), width)
    }))
    .ok()
    .flatten()
    .map(single_line)
    .filter(|line| !line.is_empty())
    .unwrap_or_else(|| FALLBACK.into());
    let _ = writeln!(io::stdout().lock(), "{line}");
}

fn single_line(text: String) -> String {
    if !text.chars().any(char::is_control) {
        return text;
    }
    text.chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect::<String>()
        .trim()
        .to_owned()
}

fn read_input() -> Value {
    let stdin = io::stdin();
    // Run by hand in a terminal, there is no session JSON to wait for.
    if stdin.is_terminal() {
        return Value::Null;
    }
    parse_input(stdin.lock())
}

fn parse_input(reader: impl Read) -> Value {
    let mut bytes = Vec::new();
    if reader
        .take(STDIN_SCAN.saturating_add(1))
        .read_to_end(&mut bytes)
        .is_err()
        || bytes.len() as u64 > STDIN_SCAN
    {
        return Value::Null;
    }
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

fn is_real_state_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir())
}

/// What this session's hooks kept out of context, and what came back later.
#[derive(Default)]
struct Tally {
    runs: u64,
    run_raw: u64,
    run_shown: u64,
    /// Bytes that later `log`, `search`, `context --run` and excerpt requests
    /// printed from the counted runs, measured or estimated as in `stats`.
    run_replayed: u64,
    reads: u64,
    read_raw: u64,
    read_shown: u64,
    searches: u64,
    search_raw: u64,
    search_shown: u64,
    /// Bytes of archived tool results that `justless recall` printed during the
    /// session, such as the original of a grouped Grep result.
    recalled: u64,
    /// Tool results cleared or live-compacted for this session by `justless proxy`.
    proxy_results: u64,
    proxy_raw: u64,
    proxy_shown: u64,
    proxy_recalled: u64,
}

#[inline]
fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    let Some((&first, rest)) = needle.split_first() else {
        return true;
    };
    if needle.len() > haystack.len() {
        return false;
    }
    let mut pos = 0;
    let limit = haystack.len() - rest.len();
    while let Some(offset) = haystack[pos..limit].iter().position(|&b| b == first) {
        let start = pos + offset + 1;
        if &haystack[start..start + rest.len()] == rest {
            return true;
        }
        pos = start;
    }
    false
}

fn line(root: Option<&Path>, input: &Value, now: u64, width: Option<usize>) -> Option<String> {
    let raw_session = input["session_id"].as_str().filter(|id| !id.is_empty());
    let digest = raw_session.map(session_digest);
    let workspaces = workspaces(root, input, digest.as_deref());
    if workspaces.is_empty() {
        return None;
    }
    // Short-circuit cleanly when no discovered project has a `.justless/` state
    // directory: nothing can be tallied, so avoid reading transcripts or state.
    if !workspaces.iter().any(|(_, has_state)| *has_state) {
        return Some(render(&Tally::default(), width));
    }
    let start = session_start(input, now);
    let ledger_name = digest.as_deref().map(|d| format!("{d}.jsonl"));
    let mut tally = Tally::default();
    let mut path_buf = PathBuf::new();
    let mut read_buf = Vec::new();
    for (workspace, has_state) in &workspaces {
        if !has_state {
            continue;
        }
        let mut workspace_proxy_saved = false;
        if let (Some(raw_session), Some(digest)) = (raw_session, digest.as_deref()) {
            workspace_proxy_saved = tally.add_proxy(
                workspace,
                raw_session,
                digest,
                start,
                &mut path_buf,
                &mut read_buf,
            );
        }
        if let Some(start) = start {
            tally.add_runs(
                workspace,
                start,
                digest.as_deref(),
                &mut path_buf,
                &mut read_buf,
            );
            let recalls = crate::history::archive_recalls(&workspace.state, start);
            tally.recalled = tally
                .recalled
                .saturating_add(recalls.bytes.saturating_sub(recalls.proxy_bytes));
            if workspace_proxy_saved {
                tally.proxy_recalled = tally.proxy_recalled.saturating_add(recalls.proxy_bytes);
            }
        }
        if let Some(ledger_name) = &ledger_name {
            tally.add_tools(workspace, ledger_name, &mut path_buf, &mut read_buf);
        }
    }
    Some(render(&tally, width))
}

/// The projects whose runs this session may have recorded, paired with whether
/// their `.justless/` state directory exists. Hooks and routed commands store
/// runs in the project around their working directory, which can be a nested
/// repository the session moved into. So the session's current and launch
/// directories are read, and so is every nested project that this session's
/// runs and hooks listed in them, after the session has left it.
fn workspaces(root: Option<&Path>, input: &Value, digest: Option<&str>) -> Vec<(Workspace, bool)> {
    let mut starts: [&Path; 3] = [Path::new(""); 3];
    let mut start_count = 0;
    for raw in [
        &input["workspace"]["current_dir"],
        &input["cwd"],
        &input["workspace"]["project_dir"],
    ] {
        if let Some(dir) = raw.as_str().map(Path::new).filter(|dir| dir.is_absolute())
            && !starts[..start_count].contains(&dir)
        {
            starts[start_count] = dir;
            start_count += 1;
        }
    }
    let mut found: Vec<(Workspace, bool)> = Vec::new();
    if root.is_some() || start_count == 0 {
        if let Ok(workspace) = Workspace::discover(root) {
            let has_state = is_real_state_dir(&workspace.state);
            found.push((workspace, has_state));
        }
    } else {
        for &start in &starts[..start_count] {
            if let Ok(workspace) = Workspace::discover_from(start)
                && !found.iter().any(|(known, _)| known.root == workspace.root)
            {
                let has_state = is_real_state_dir(&workspace.state);
                found.push((workspace, has_state));
            }
        }
    }
    let Some(digest) = digest else {
        return found;
    };
    let initial = found.len();
    if !found[..initial].iter().any(|(_, has_state)| *has_state) {
        return found;
    }
    let roots_name = format!("{digest}.roots");
    let mut path_buf = PathBuf::new();
    let mut listed = String::new();
    for index in 0..initial {
        if !found[index].1 {
            continue;
        }
        path_buf.clear();
        path_buf.push(&found[index].0.state);
        path_buf.push("sessions");
        path_buf.push(&roots_name);
        let Ok(file) = open_regular_nofollow(&path_buf) else {
            continue;
        };
        listed.clear();
        if file.take(ROOTS_SCAN).read_to_string(&mut listed).is_err() {
            continue;
        }
        for line in listed.lines() {
            if found.len().saturating_sub(initial) >= MAX_NESTED_WORKSPACES {
                break;
            }
            if line.is_empty() {
                continue;
            }
            let nested = Path::new(line);
            let parent_root = &found[index].0.root;
            // A list names only projects strictly inside the one that holds it,
            // with no `..` traversal or symlink escape.
            if !nested.is_absolute()
                || nested
                    .components()
                    .any(|part| matches!(part, Component::ParentDir))
                || nested == parent_root
                || !nested.starts_with(parent_root)
                || found.iter().any(|(known, _)| known.root == nested)
            {
                continue;
            }
            if let Ok(workspace) = Workspace::discover(Some(nested))
                && workspace.root != *parent_root
                && workspace.root.starts_with(parent_root)
                && !found.iter().any(|(known, _)| known.root == workspace.root)
            {
                let has_state = is_real_state_dir(&workspace.state);
                found.push((workspace, has_state));
            }
        }
    }
    found
}

/// When the session began, in Unix milliseconds: the first timestamped record of
/// its transcript, else the transcript's creation time, else now minus the
/// session's running time. `None` when the input names none of them.
fn session_start(input: &Value, now: u64) -> Option<u64> {
    let transcript = input["transcript_path"]
        .as_str()
        .filter(|path| !path.is_empty())
        .map(Path::new);
    transcript.and_then(transcript_start).or_else(|| {
        let duration = &input["cost"]["total_duration_ms"];
        let running = duration.as_u64().or_else(|| {
            let ms = duration.as_f64()?;
            (ms.is_finite() && ms >= 0.0 && ms <= now as f64).then_some(ms as u64)
        })?;
        now.checked_sub(running)
    })
}

/// The first top-level `timestamp` in a Claude Code JSONL transcript, falling
/// back to the transcript file's creation time. Its first few records, such as
/// the permission mode, carry none.
fn transcript_start(path: &Path) -> Option<u64> {
    #[derive(Deserialize)]
    struct Stamp<'a> {
        #[serde(borrow)]
        timestamp: Option<Cow<'a, str>>,
    }
    let file = match open_regular_nofollow(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
        Err(_) => {
            let meta = fs::symlink_metadata(path).ok()?;
            if meta.file_type().is_symlink() || (!meta.is_file() && !meta.is_dir()) {
                return None;
            }
            return meta.created().ok().map(millis);
        }
    };
    let mut reader = BufReader::new(file.take(TRANSCRIPT_SCAN));
    let mut line = Vec::new();
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => break,
        }
        if !contains_bytes(&line, b"timestamp") {
            continue;
        }
        if let Ok(Stamp {
            timestamp: Some(text),
        }) = serde_json::from_slice::<Stamp<'_>>(&line)
            && let Some(ms) = parse_timestamp(&text)
        {
            return Some(ms);
        }
    }
    reader
        .into_inner()
        .into_inner()
        .metadata()
        .ok()?
        .created()
        .ok()
        .map(millis)
}

/// Parses an RFC 3339 timestamp such as `2026-11-17T15:42:21.427Z` into Unix
/// milliseconds.
fn parse_timestamp(text: &str) -> Option<u64> {
    let bytes = text.as_bytes();
    if bytes.len() < 20
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !matches!(bytes[10], b'T' | b't' | b' ')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let number = |from: usize, to: usize| -> Option<i64> {
        let digits = text.get(from..to)?;
        digits
            .bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| digits.parse().ok())?
    };
    let (year, month, day) = (number(0, 4)?, number(5, 7)?, number(8, 10)?);
    let (hour, minute, second) = (number(11, 13)?, number(14, 16)?, number(17, 19)?);
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return None,
    };
    if !(1..=max_day).contains(&day) || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let mut rest = &text[19..];
    let mut fraction = 0;
    if let Some(after) = rest.strip_prefix('.') {
        let digits = after.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return None;
        }
        let kept = &after[..digits.min(3)];
        fraction = kept.parse::<i64>().ok()? * 10_i64.pow(3 - kept.len() as u32);
        rest = &after[digits..];
    }
    let offset = match rest {
        "Z" | "z" => 0,
        _ => {
            let sign = match rest.as_bytes().first()? {
                b'+' => 1,
                b'-' => -1,
                _ => return None,
            };
            let zone = rest.get(1..)?;
            let zb = zone.as_bytes();
            if zb.len() != 5
                || zb[2] != b':'
                || !zb[0].is_ascii_digit()
                || !zb[1].is_ascii_digit()
                || !zb[3].is_ascii_digit()
                || !zb[4].is_ascii_digit()
            {
                return None;
            }
            let hours = i64::from((zb[0] - b'0') * 10 + (zb[1] - b'0'));
            let minutes = i64::from((zb[3] - b'0') * 10 + (zb[4] - b'0'));
            if hours > 23 || minutes > 59 {
                return None;
            }
            sign * (hours * 3600 + minutes * 60)
        }
    };
    // Days from the civil date, for the proleptic Gregorian calendar.
    let shifted = if month <= 2 { year - 1 } else { year };
    let era = shifted.div_euclid(400);
    let year_of_era = shifted - era * 400;
    let day_of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    let seconds = days * 86_400 + hour * 3600 + minute * 60 + second - offset;
    u64::try_from(seconds.checked_mul(1000)? + fraction).ok()
}

fn millis(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

impl Tally {
    /// Adds hook-routed runs that finished after `start` and belong to this
    /// session (`cost.session == digest`), falling back to timestamp-only only
    /// for legacy records that carry an empty `session` field.
    fn add_runs(
        &mut self,
        workspace: &Workspace,
        start: u64,
        digest: Option<&str>,
        path: &mut PathBuf,
        buf: &mut Vec<u8>,
    ) {
        /// The fields a savings total needs, read without decoding the whole record.
        #[derive(Deserialize)]
        struct Cost {
            #[serde(default)]
            completed_ms: u64,
            #[serde(default)]
            raw_bytes: u64,
            #[serde(default)]
            preview_bytes: u64,
            #[serde(default)]
            footer_bytes: u64,
            #[serde(default)]
            hook: bool,
            #[serde(default)]
            session: String,
        }
        path.clear();
        path.push(&workspace.state);
        path.push("runs");
        let Ok(entries) = fs::read_dir(&*path) else {
            return;
        };
        for entry in entries.flatten() {
            if !entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                continue;
            }
            path.push(entry.file_name());
            path.push("record.json");
            let matched = (|| {
                let metadata = fs::symlink_metadata(&*path).ok()?;
                if !metadata.is_file() || metadata.len() > RECORD_SCAN {
                    return None;
                }
                let modified = metadata.modified().map_or(0, millis);
                if modified.saturating_add(RECORD_SLACK_MS) < start {
                    return None;
                }
                buf.clear();
                open_regular_nofollow(&*path)
                    .ok()?
                    .take(RECORD_SCAN.saturating_add(1))
                    .read_to_end(buf)
                    .ok()?;
                if buf.len() as u64 > RECORD_SCAN {
                    return None;
                }
                let cost: Cost = serde_json::from_slice(buf).ok()?;
                // Records written before completion times existed use their modification time.
                let completed = if cost.completed_ms > 0 {
                    cost.completed_ms
                } else {
                    modified
                };
                let same_session =
                    cost.session.is_empty() || digest.is_none_or(|digest| cost.session == digest);
                (cost.hook && completed >= start && same_session).then_some(cost)
            })();
            path.pop();
            if let Some(cost) = matched {
                self.runs = self.runs.saturating_add(1);
                self.run_raw = self.run_raw.saturating_add(cost.raw_bytes);
                self.run_shown = self
                    .run_shown
                    .saturating_add(cost.preview_bytes.saturating_add(cost.footer_bytes));
                self.run_replayed = self
                    .run_replayed
                    .saturating_add(crate::history::replayed(path, true).bytes());
            }
            path.pop();
        }
    }

    /// Folds matching-session savings from `.justless/proxy/requests-*.jsonl`
    /// using a bounded, strictly read-only tail scan. Returns `true` if any
    /// matching-session proxy savings were added from `workspace`.
    fn add_proxy(
        &mut self,
        workspace: &Workspace,
        raw_session: &str,
        digest: &str,
        start: Option<u64>,
        path: &mut PathBuf,
        buf: &mut Vec<u8>,
    ) -> bool {
        #[derive(Deserialize)]
        struct ProxyCleared {
            #[serde(default)]
            results: u64,
            #[serde(default)]
            bytes: u64,
        }
        #[derive(Deserialize)]
        struct ProxyLiveCompacted {
            #[serde(default)]
            results: u64,
            #[serde(default)]
            bytes_before: u64,
            #[serde(default)]
            saved_bytes: u64,
        }
        #[derive(Deserialize)]
        struct ProxyRecord<'a> {
            #[serde(default)]
            ts: u64,
            #[serde(default, borrow)]
            session: Option<Cow<'a, str>>,
            #[serde(default, borrow)]
            path: Cow<'a, str>,
            #[serde(default)]
            status: u16,
            #[serde(default)]
            newly_cleared: Option<ProxyCleared>,
            #[serde(default)]
            live_compacted: Option<ProxyLiveCompacted>,
        }

        path.clear();
        path.push(&workspace.state);
        path.push("proxy");
        let Ok(listing) = fs::read_dir(&*path) else {
            return false;
        };
        let first_file = start.and_then(|ms| {
            let date = utc_date(ms);
            let (ym, _) = date.rsplit_once('-')?;
            Some(format!("requests-{ym}.jsonl"))
        });
        let mut files: Vec<String> = listing
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                (name.starts_with("requests-")
                    && name.ends_with(".jsonl")
                    && first_file
                        .as_deref()
                        .is_none_or(|first| name.as_str() >= first))
                .then_some(name)
            })
            .collect();
        if files.is_empty() {
            return false;
        }
        files.sort_unstable();
        let skip = files.len().saturating_sub(PROXY_MAX_FILES);
        let prefilter_raw = raw_session
            .bytes()
            .all(|byte| byte >= 0x20 && byte != b'"' && byte != b'\\');
        let mut added = false;
        for name in files.into_iter().skip(skip) {
            path.push(&name);
            let opened = open_regular_nofollow(&*path);
            path.pop();
            let Ok(mut file) = opened else {
                continue;
            };
            let len = file.metadata().map_or(0, |meta| meta.len());
            let mut skipped_partial = false;
            if len > PROXY_SCAN {
                if file.seek(SeekFrom::Start(len - PROXY_SCAN)).is_err() {
                    continue;
                }
                skipped_partial = true;
            }
            let mut reader = BufReader::new(file.take(PROXY_SCAN));
            if skipped_partial {
                buf.clear();
                if reader.read_until(b'\n', buf).is_err() {
                    continue;
                }
            }
            loop {
                buf.clear();
                match reader.read_until(b'\n', buf) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                if !(contains_bytes(buf, b"newly_cleared")
                    || contains_bytes(buf, b"live_compacted"))
                {
                    continue;
                }
                if prefilter_raw
                    && !contains_bytes(buf, raw_session.as_bytes())
                    && !contains_bytes(buf, digest.as_bytes())
                {
                    continue;
                }
                let Ok(record) = serde_json::from_slice::<ProxyRecord<'_>>(buf) else {
                    continue;
                };
                if start.is_some_and(|s| record.ts < s) {
                    continue;
                }
                if !record
                    .session
                    .as_deref()
                    .is_some_and(|s| s == raw_session || s == digest)
                {
                    continue;
                }
                if let Some(cleared) = record.newly_cleared
                    && (cleared.results > 0 || cleared.bytes > 0)
                {
                    self.proxy_results = self.proxy_results.saturating_add(cleared.results.max(1));
                    self.proxy_raw = self.proxy_raw.saturating_add(cleared.bytes);
                    added = true;
                }
                if let Some(live) = record.live_compacted
                    && (matches!(record.path.as_ref(), "messages" | "count_tokens")
                        || (200..300).contains(&record.status))
                    && (live.results > 0 || live.saved_bytes > 0)
                {
                    let raw = live.bytes_before.max(live.saved_bytes);
                    let shown = raw.saturating_sub(live.saved_bytes);
                    self.proxy_results = self.proxy_results.saturating_add(live.results.max(1));
                    self.proxy_raw = self.proxy_raw.saturating_add(raw);
                    self.proxy_shown = self.proxy_shown.saturating_add(shown);
                    added = true;
                }
            }
        }
        added
    }

    /// Adds the Read, Grep and Glob results this session's hooks replaced.
    fn add_tools(
        &mut self,
        workspace: &Workspace,
        ledger_name: &str,
        path: &mut PathBuf,
        buf: &mut Vec<u8>,
    ) {
        path.clear();
        path.push(&workspace.state);
        path.push("sessions");
        path.push(ledger_name);
        let Ok(file) = open_regular_nofollow(&*path) else {
            return;
        };
        let mut reader = BufReader::new(file.take(8 << 20));
        loop {
            buf.clear();
            match reader.read_until(b'\n', buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            if buf.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            let Ok(entry) = serde_json::from_slice::<Replacement<'_>>(buf) else {
                continue;
            };
            if entry.tool == "Read" {
                self.reads = self.reads.saturating_add(1);
                self.read_raw = self.read_raw.saturating_add(entry.raw);
                self.read_shown = self.read_shown.saturating_add(entry.shown);
            } else {
                self.searches = self.searches.saturating_add(1);
                self.search_raw = self.search_raw.saturating_add(entry.raw);
                self.search_shown = self.search_shown.saturating_add(entry.shown);
            }
        }
    }

    fn total_raw(&self) -> u64 {
        self.run_raw
            .saturating_add(self.read_raw)
            .saturating_add(self.search_raw)
            .saturating_add(self.proxy_raw)
    }

    /// Savings net of what came back later, as in `stats`: everything the agent
    /// received counts, footers, replays and recalls included. Negative when the
    /// replays cost more than the previews saved.
    fn net_bytes(&self) -> i64 {
        let runs = net_bytes(self.run_raw, self.run_shown, self.run_replayed);
        let reads = net_bytes(self.read_raw, self.read_shown, 0);
        let searches = net_bytes(self.search_raw, self.search_shown, self.recalled);
        let proxy = net_bytes(self.proxy_raw, self.proxy_shown, self.proxy_recalled);
        runs.saturating_add(reads)
            .saturating_add(searches)
            .saturating_add(proxy)
    }

    /// Estimated tokens saved at first preview, before replays and recalls:
    /// `Read` source bytes use the calibrated code ratio (2.57 B/tok) and
    /// command/search/proxy bytes use the logs ratio (2.21 B/tok), matching `stats`.
    fn initial_tokens(&self) -> i64 {
        let code = net_bytes(self.read_raw, self.read_shown, 0);
        let logs = net_bytes(self.run_raw, self.run_shown, 0)
            .saturating_add(net_bytes(self.search_raw, self.search_shown, 0))
            .saturating_add(net_bytes(self.proxy_raw, self.proxy_shown, 0));
        Content::Code
            .tokens_signed(code)
            .saturating_add(Content::Logs.tokens_signed(logs))
    }

    /// Estimated net tokens saved, after replays and recalls.
    fn net_tokens(&self) -> i64 {
        let code = net_bytes(self.read_raw, self.read_shown, 0);
        let logs = net_bytes(self.run_raw, self.run_shown, self.run_replayed)
            .saturating_add(net_bytes(self.search_raw, self.search_shown, self.recalled))
            .saturating_add(net_bytes(
                self.proxy_raw,
                self.proxy_shown,
                self.proxy_recalled,
            ));
        Content::Code
            .tokens_signed(code)
            .saturating_add(Content::Logs.tokens_signed(logs))
    }

    /// Rounded whole-percent net byte reduction when the session saved bytes.
    #[cfg(test)]
    fn net_saved_percent(&self) -> Option<u64> {
        self.net_saved_percent_with(self.net_tokens())
    }

    fn net_saved_percent_with(&self, net_tokens: i64) -> Option<u64> {
        let raw = self.total_raw();
        let net = self.net_bytes();
        if raw == 0 || net <= 0 || net_tokens < 0 {
            return None;
        }
        let pct = (net as f64 * 100.0 / raw as f64).round();
        Some((pct as u64).min(100))
    }
}

/// Writes `n` with the noun in the singular or plural into `out`.
fn write_count(out: &mut String, n: u64, one: &str, many: &str) {
    let _ = write!(out, "{n} {}", if n == 1 { one } else { many });
}

/// Writes `850`, `41.2k`, `1.3M`, or `1.2B` into `out` without extra allocations.
fn write_short_number(out: &mut String, n: u64) {
    let write_scaled = |out: &mut String, value: f64, unit: char| {
        let start = out.len();
        let _ = write!(out, "{value:.1}");
        if out[start..].ends_with(".0") {
            out.truncate(out.len() - 2);
        }
        out.push(unit);
    };
    match n {
        0..1000 => {
            let _ = write!(out, "{n}");
        }
        1000..999_950 => write_scaled(out, n as f64 / 1e3, 'k'),
        999_950..999_950_000 => write_scaled(out, n as f64 / 1e6, 'M'),
        _ => write_scaled(out, n as f64 / 1e9, 'B'),
    }
}

/// `850`, `41.2k` or `1.3M`.
#[cfg(test)]
fn short_number(n: u64) -> String {
    let mut out = String::new();
    write_short_number(&mut out, n);
    out
}

/// The status line, shortened from the end to fit `width` columns.
fn render(tally: &Tally, width: Option<usize>) -> String {
    if tally.runs == 0 && tally.reads == 0 && tally.searches == 0 && tally.proxy_results == 0 {
        return "justless · ready".into();
    }
    let net = tally.net_tokens();
    let mut saved_plain = String::with_capacity(32);
    saved_plain.push_str("net ≈");
    write_short_number(&mut saved_plain, net.unsigned_abs());
    saved_plain.push_str(if net < 0 {
        " extra tokens"
    } else {
        " tokens saved"
    });
    let saved_pct = tally
        .net_saved_percent_with(net)
        .map(|pct| format!("{saved_plain} ({pct}%)"));
    let saved = saved_pct.as_deref().unwrap_or(&saved_plain);

    let mut counts: [(u64, &str, &str); 4] = [(0, "", ""); 4];
    let mut count_len = 0;
    if tally.runs > 0 {
        counts[count_len] = (tally.runs, "run", "runs");
        count_len += 1;
    }
    if tally.reads > 0 {
        counts[count_len] = (tally.reads, "read", "reads");
        count_len += 1;
    }
    if tally.searches > 0 {
        counts[count_len] = (tally.searches, "search", "searches");
        count_len += 1;
    }
    if tally.proxy_results > 0 {
        counts[count_len] = (tally.proxy_results, "proxy result", "proxy results");
        count_len += 1;
    }

    let fits = |text: &str| width.is_none_or(|limit| text.chars().count() <= limit);
    let mut candidate = String::with_capacity(128);

    if tally.run_replayed > 0 || tally.recalled > 0 || tally.proxy_recalled > 0 {
        let initial = tally.initial_tokens();
        let mut initial_part = String::with_capacity(48);
        initial_part.push_str("justless · initially ≈");
        write_short_number(&mut initial_part, initial.unsigned_abs());
        initial_part.push_str(if initial < 0 {
            " tokens extra"
        } else {
            " tokens saved"
        });

        candidate.push_str(&initial_part);
        candidate.push_str(" · ");
        candidate.push_str(saved);
        let both_len = candidate.len();
        candidate.push_str(" this session");
        for &(n, one, many) in &counts[..count_len] {
            candidate.push_str(" · ");
            write_count(&mut candidate, n, one, many);
        }
        if fits(&candidate) {
            return candidate;
        }
        candidate.truncate(both_len);
        if fits(&candidate) {
            return candidate;
        }
        if saved_pct.is_some() {
            candidate.clear();
            candidate.push_str(&initial_part);
            candidate.push_str(" · ");
            candidate.push_str(&saved_plain);
            if fits(&candidate) {
                return candidate;
            }
        }
    }

    for kept in (0..=count_len).rev() {
        candidate.clear();
        candidate.push_str("justless · ");
        candidate.push_str(saved);
        candidate.push_str(" this session");
        for &(n, one, many) in &counts[..kept] {
            candidate.push_str(" · ");
            write_count(&mut candidate, n, one, many);
        }
        if fits(&candidate) {
            return candidate;
        }
    }
    if let Some(with_pct) = &saved_pct {
        candidate.clear();
        candidate.push_str("justless · ");
        candidate.push_str(with_pct);
        if fits(&candidate) {
            return candidate;
        }
    }
    candidate.clear();
    candidate.push_str("justless · ");
    candidate.push_str(&saved_plain);
    candidate
}

/// One Read, Grep or Glob result a hook replaced, as stored in a session ledger.
#[derive(Deserialize)]
struct Replacement<'a> {
    #[serde(borrow)]
    tool: Cow<'a, str>,
    raw: u64,
    shown: u64,
}

/// The digest that names a Claude Code session's files, the same one its hooks
/// pass to routed commands as `--session`.
fn session_digest(session: &str) -> String {
    justless_core::text::source_digest(session.as_bytes())[..24].to_owned()
}

/// Each session's replacements are appended to their own file, named by its
/// digest, so a reader never needs a lock.
fn ledger(state: &Path, digest: &str) -> PathBuf {
    state.join("sessions").join(format!("{digest}.jsonl"))
}

/// The nested projects where a session recorded runs or replacements, one root
/// per line, kept in the project the session started in.
fn roots_file(state: &Path, digest: &str) -> PathBuf {
    state.join("sessions").join(format!("{digest}.roots"))
}

/// Appends `bytes` to a file in a state directory, creating it but never
/// following a link. One short write per call, so concurrent writers do not
/// interleave lines.
pub fn append(path: &Path, bytes: &[u8]) -> Option<()> {
    if let Ok(meta) = fs::symlink_metadata(path)
        && !meta.is_file()
    {
        return None;
    }
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut file = options.open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    file.write_all(bytes).ok()
}

/// Records what a Claude Code hook kept out of context, so the status line can
/// count it toward the session that made the call. Errors are ignored: the
/// hook's answer matters more than the tally.
pub fn observe(workspace: &Workspace, mode: &str, input: &Value, output: &Value) {
    let Some(session) = input["session_id"].as_str().filter(|id| !id.is_empty()) else {
        return;
    };
    let digest = session_digest(session);
    match mode {
        "after-read" | "after-search" => {
            let _ = record(workspace, &digest, input, output);
        }
        // A routed command can record its run in a nested project, such as one it
        // enters with `cd`. Mark the session in the project it started in, where
        // that run then lists its project. Any rewrite marks it, whatever form the
        // routed command takes.
        "before-command" if output["hookSpecificOutput"]["updatedInput"]["command"].is_string() => {
            let launch = launch(workspace);
            let _ = mark(launch.as_ref().unwrap_or(workspace), &digest);
        }
        // A replaced Bash result is a hook-routed run, which the status line counts
        // from its record like any other. List the project that holds it where the
        // session started, as a routed command in a nested project does.
        "after-bash" if output["hookSpecificOutput"]["updatedToolOutput"].is_object() => {
            if let Some(launch) = launch(workspace) {
                let _ = mark(&launch, &digest);
            }
            register(&workspace.root, &digest);
        }
        _ => {}
    }
}

/// Logs one Read, Grep or Glob result that a hook replaced.
fn record(workspace: &Workspace, digest: &str, input: &Value, output: &Value) -> Option<()> {
    let tool = input["tool_name"].as_str()?;
    let hook = &output["hookSpecificOutput"];
    let updated = hook.get("updatedToolOutput")?;
    let raw = payload(tool, &input["tool_response"])?;
    let context = hook["additionalContext"].as_str().map_or(0, str::len) as u64;
    let shown = payload(tool, updated)?.saturating_add(context);
    if shown >= raw {
        return None;
    }
    let mut entry = json!({"tool":tool,"raw":raw,"shown":shown,"ms":now_ms()}).to_string();
    entry.push('\n');
    workspace.prepare_state().ok()?;
    let directory = workspace.state.join("sessions");
    private_dir(&directory).ok()?;
    let path = ledger(&workspace.state, digest);
    let new = fs::symlink_metadata(&path).is_err();
    append(&path, entry.as_bytes())?;
    if new {
        prune(&directory, &path);
    }
    // A hook that runs in a nested project logs there. List that project where
    // the session started, so the status line still finds it after a `cd` out.
    if let Some(launch) = launch(workspace) {
        let _ = mark(&launch, digest);
    }
    register(&workspace.root, digest);
    Some(())
}

/// The project the session started in, from the `CLAUDE_PROJECT_DIR` that
/// Claude Code gives its hooks, when it encloses `workspace` without being it.
fn launch(workspace: &Workspace) -> Option<Workspace> {
    let start = std::env::var_os("CLAUDE_PROJECT_DIR").filter(|dir| !dir.is_empty())?;
    Workspace::discover_from(Path::new(&start))
        .ok()
        .filter(|launch| launch.root != workspace.root && workspace.root.starts_with(&launch.root))
}

/// Creates the session's root list in the project it started in, so that runs
/// and hooks in nested projects can add themselves to it.
fn mark(launch: &Workspace, digest: &str) -> Option<()> {
    let path = roots_file(&launch.state, digest);
    if fs::symlink_metadata(&path).is_ok() {
        return Some(());
    }
    launch.prepare_state().ok()?;
    let directory = launch.state.join("sessions");
    private_dir(&directory).ok()?;
    append(&path, b"")?;
    prune(&directory, &path);
    Some(())
}

/// Adds `root` to the root list of this session in each enclosing project that
/// has one. Routed runs call it with their `--session` digest, so a run in a
/// nested repository counts for its session wherever the session moves next.
/// Errors are ignored: the run matters more than the tally.
pub fn register(root: &Path, digest: &str) {
    if digest.len() != 24 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return;
    }
    let Some(text) = root.to_str().filter(|text| !text.contains(['\n', '\r'])) else {
        return;
    };
    let roots_name = format!("{digest}.roots");
    let mut path = PathBuf::new();
    let mut listed = String::new();
    let mut entry_line = String::new();
    for ancestor in root.ancestors().skip(1) {
        path.clear();
        path.push(ancestor);
        path.push(".justless");
        path.push("sessions");
        path.push(&roots_name);
        if !fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_file()) {
            continue;
        }
        listed.clear();
        let read = open_regular(&path)
            .and_then(|file| file.take(ROOTS_SCAN).read_to_string(&mut listed))
            .is_ok();
        if read && !listed.lines().any(|line| line == text) {
            if entry_line.is_empty() {
                entry_line.reserve(text.len() + 1);
                entry_line.push_str(text);
                entry_line.push('\n');
            }
            let _ = append(&path, entry_line.as_bytes());
        }
    }
}

/// The text a tool result gives the model: a Read's file content, a Grep's
/// matching lines, or the paths a Grep or Glob listed.
fn payload(tool: &str, value: &Value) -> Option<u64> {
    let text = match tool {
        "Read" => value["file"]["content"].as_str(),
        "Grep" if value["mode"] == "content" => value["content"].as_str(),
        "Grep" | "Glob" => {
            let names = value["filenames"].as_array()?;
            let bytes: u64 = names
                .iter()
                .filter_map(Value::as_str)
                .fold(0u64, |acc, s| acc.saturating_add(s.len() as u64));
            return Some(bytes.saturating_add(names.len().saturating_sub(1) as u64));
        }
        _ => None,
    }?;
    Some(text.len() as u64)
}

fn prune(directory: &Path, keep: &Path) {
    let Some(cutoff) =
        SystemTime::now().checked_sub(std::time::Duration::from_secs(LEDGER_DAYS * 86_400))
    else {
        return;
    };
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path != keep
            && path
                .extension()
                .is_some_and(|ext| ext == "jsonl" || ext == "roots")
            && entry
                .metadata()
                .and_then(|meta| meta.modified())
                .is_ok_and(|modified| modified < cutoff)
        {
            let _ = fs::remove_file(path);
        }
    }
}

/// The user settings file Claude Code reads: `$CLAUDE_CONFIG_DIR/settings.json`,
/// else `~/.claude/settings.json`, where `~` is `%USERPROFILE%` on Windows.
fn user_settings() -> Option<PathBuf> {
    let variable = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
    variable("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| {
            let home = variable("HOME").or_else(|| variable("USERPROFILE"))?;
            Some(PathBuf::from(home).join(".claude"))
        })
        .map(|dir| dir.join("settings.json"))
}

/// A settings file as JSON, or `None` when it does not exist. A link is followed
/// only when `follow` is set: setup rewrites the local file, which would replace
/// a link with a copy.
fn read_settings(path: &Path, follow: bool) -> Result<Option<Value>> {
    let text = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() || (follow && metadata.file_type().is_symlink()) => {
            match read_regular_to_string(path) {
                Ok(text) => text,
                Err(error) if error.kind() == io::ErrorKind::InvalidInput => {
                    anyhow::bail!("{} must be a regular file", path.display());
                }
                Err(error) => {
                    return Err(error).with_context(|| format!("read {}", path.display()));
                }
            }
        }
        Ok(_) => anyhow::bail!("{} must be a regular file", path.display()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    if text.trim().is_empty() {
        return Ok(Some(json!({})));
    }
    let value: Value =
        serde_json::from_str(&text).with_context(|| format!("decode {}", path.display()))?;
    ensure!(
        value.is_object(),
        "{} must contain an object",
        path.display()
    );
    Ok(Some(value))
}

/// `path` with its longest existing ancestor resolved, so two spellings of a
/// file that does not exist yet still compare equal.
fn resolved(path: &Path) -> PathBuf {
    for ancestor in path.ancestors() {
        if let Ok(real) = ancestor.canonicalize() {
            return match path.strip_prefix(ancestor) {
                Ok(rest) => real.join(rest),
                Err(_) => real,
            };
        }
    }
    path.to_path_buf()
}

/// What `init --statusline` would do.
enum Plan {
    /// Files to write, with their new contents: the project's local settings, and
    /// `.gitignore` when it must list them.
    Write(Vec<(PathBuf, String)>),
    /// A Justless status line already applies here, from the named file.
    Present(String),
    /// Another status line applies here: the file that sets it, its `statusLine`
    /// value, and whether that file is the local one setup would write.
    Kept {
        label: String,
        existing: Value,
        local: bool,
    },
}

/// Read-only audit of Claude Code's `statusLine` setting for `workspace`,
/// checked in Claude Code's settings precedence order (local, project, user).
#[derive(Debug, PartialEq, Eq)]
pub enum Audit {
    /// A Justless status line applies, from `label`.
    Installed { label: String },
    /// Another status line in `label` takes precedence (optionally shadowing a
    /// lower-precedence Justless status line in `shadowed`).
    Shadowed {
        label: String,
        shadowed: Option<String>,
    },
    /// No local, project or user settings file configures `statusLine`.
    Unconfigured,
    /// A settings file ahead of any `statusLine` could not be read or decoded.
    Unreadable { label: String, error: String },
}

/// Checks Claude Code's local, project and user settings for `statusLine`
/// without writing anything.
pub fn audit(workspace: &Workspace) -> Audit {
    let directory = workspace.root.join(".claude");
    let project = directory.join("settings.json");
    let local = workspace.root.join(LOCAL);
    let mut sources = vec![
        (local, LOCAL.to_owned()),
        (project.clone(), ".claude/settings.json".to_owned()),
    ];
    if let Some(user) = user_settings()
        && resolved(&project) != resolved(&user)
    {
        let label = user.display().to_string();
        sources.push((user, label));
    }
    let mut winner: Option<(String, bool)> = None;
    let mut shadowed_justless: Option<String> = None;
    for (path, label) in sources {
        let settings = match read_settings(&path, true) {
            Ok(Some(settings)) => settings,
            Ok(None) => continue,
            Err(error) if winner.is_none() => {
                return Audit::Unreadable {
                    label,
                    error: format!("{error:#}"),
                };
            }
            Err(_) => continue,
        };
        let existing = &settings["statusLine"];
        if existing.is_null() {
            continue;
        }
        let is_justless = existing["command"]
            .as_str()
            .is_some_and(|command| command.contains(COMMAND));
        if winner.is_none() {
            if is_justless {
                return Audit::Installed { label };
            }
            winner = Some((label, false));
        } else if is_justless && shadowed_justless.is_none() {
            shadowed_justless = Some(label);
        }
    }
    match winner {
        Some((label, _)) => Audit::Shadowed {
            label,
            shadowed: shadowed_justless,
        },
        None => Audit::Unconfigured,
    }
}

/// Checks every file `init --statusline` reads, so that setup can stop before it
/// changes anything else.
pub fn check(workspace: &Workspace) -> Result<()> {
    plan(workspace).map(|_| ())
}

fn plan(workspace: &Workspace) -> Result<Plan> {
    let directory = workspace.root.join(".claude");
    match fs::symlink_metadata(&directory) {
        Ok(metadata) => ensure!(metadata.is_dir(), ".claude must be a directory"),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let project = directory.join("settings.json");
    let local = workspace.root.join(LOCAL);
    let user = user_settings();
    // In the home directory the project file is the user's own settings file,
    // and its local file would apply to every session started there.
    ensure!(
        user.as_deref()
            .is_none_or(|user| resolved(&project) != resolved(user)),
        "{} is your user settings file. Run `justless init --statusline` inside a project folder.",
        project.display()
    );
    let mut sources = vec![
        (local.clone(), LOCAL.to_owned()),
        (project, ".claude/settings.json".to_owned()),
    ];
    if let Some(user) = user {
        let label = user.display().to_string();
        sources.push((user, label));
    }
    // The highest-precedence file that sets a status line decides which one shows.
    // A file that cannot be read may set one, so setup stops rather than hide it.
    for (index, (path, label)) in sources.iter().enumerate() {
        let Some(settings) = read_settings(path, true).with_context(|| {
            format!("cannot tell whether {label} sets a status line, so nothing was changed")
        })?
        else {
            continue;
        };
        let existing = &settings["statusLine"];
        if existing.is_null() {
            continue;
        }
        if existing["command"]
            .as_str()
            .is_some_and(|command| command.contains(COMMAND))
        {
            return Ok(Plan::Present(label.clone()));
        }
        return Ok(Plan::Kept {
            label: label.clone(),
            existing: existing.clone(),
            local: index == 0,
        });
    }
    let created = read_settings(&local, false)?;
    let mut writes = Vec::new();
    if created.is_none()
        && let Some(ignore) = ignore_local(workspace)?
    {
        writes.push(ignore);
    }
    let mut settings = created.unwrap_or_else(|| json!({}));
    settings
        .as_object_mut()
        .context("settings must contain an object")?
        .insert(
            "statusLine".into(),
            json!({"type":"command","command":COMMAND}),
        );
    writes.insert(
        0,
        (
            local,
            format!("{}\n", serde_json::to_string_pretty(&settings)?),
        ),
    );
    Ok(Plan::Write(writes))
}

/// `.gitignore` with the local settings file added, when setup is about to create
/// that file in a Git repository that does not ignore it yet. Claude Code keeps
/// out of Git only the local file it creates itself. Nothing is changed outside
/// the project, such as Git's global excludes.
fn ignore_local(workspace: &Workspace) -> Result<Option<(PathBuf, String)>> {
    // `check-ignore` takes no pathspec magic, so `Workspace::git` cannot run it.
    let Ok(output) = std::process::Command::new("git")
        .args(["check-ignore", "-q", "--", LOCAL])
        .current_dir(&workspace.root)
        .output()
    else {
        return Ok(None);
    };
    // 0 means ignored already, and 128 outside a repository.
    if output.status.code() != Some(1) {
        return Ok(None);
    }
    let path = workspace.root.join(".gitignore");
    let original = match fs::symlink_metadata(&path) {
        Ok(metadata) => {
            ensure!(
                metadata.is_file(),
                "{} must be a regular file",
                path.display()
            );
            read_regular_to_string(&path).with_context(|| format!("read {}", path.display()))?
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    let separator = if original.is_empty() || original.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    Ok(Some((path, format!("{original}{separator}/{LOCAL}\n"))))
}

/// A command that prints the user's status line and then the Justless one, each
/// on its own row, from the same session JSON. A newline rather than `;` ends the
/// user's command, so one that ends in `;`, `&` or a `#` comment still parses.
fn combined(existing: Option<&str>) -> String {
    let existing = existing.unwrap_or("YOUR_COMMAND");
    format!(
        "input=$(cat); printf '%s' \"$input\" | {{\n{existing}\n}}; printf '%s' \"$input\" | {COMMAND}"
    )
}

/// Whether the Claude Code hooks that record savings are set in the local,
/// project or user settings. Unreadable files count as having none.
fn hooks_installed(workspace: &Workspace) -> bool {
    let directory = workspace.root.join(".claude");
    [
        Some(directory.join("settings.local.json")),
        Some(directory.join("settings.json")),
        user_settings(),
    ]
    .into_iter()
    .flatten()
    .any(|path| {
        read_settings(&path, true)
            .ok()
            .flatten()
            .is_some_and(|settings| {
                settings["hooks"]
                    .to_string()
                    .contains("justless hook-claude")
            })
    })
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct SetupRecord {
    files: BTreeMap<String, SetupWritten>,
    directories: BTreeSet<String>,
    readers: BTreeMap<String, BTreeSet<String>>,
}

#[derive(Clone, Serialize, Deserialize)]
struct SetupWritten {
    digest: String,
    before: Option<String>,
}

fn setup_key(root: &Path, path: &Path) -> Option<String> {
    let relative = path.strip_prefix(root).ok()?;
    let parts = relative
        .components()
        .map(|part| match part {
            Component::Normal(name) => name.to_str(),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;
    Some(parts.join("/"))
}

/// Records a file `init --statusline` is about to write, and any project
/// directories it is about to create, in `.justless/setup.json` using the same
/// schema as `justless_hooks::uninstall::remember`, so `init --remove` restores
/// or deletes everything cleanly. Call with `setup.lock` held before creating
/// parent directories.
fn remember_setup(workspace: &Workspace, path: &Path, contents: &str) {
    let root = &workspace.root;
    let Some(file) = setup_key(root, path) else {
        return;
    };
    let current = match read_regular_to_string(path) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(_) => return,
    };
    let record_path = workspace.state.join(SETUP_RECORD);
    let mut record: SetupRecord = read_regular(&record_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    for directory in path.ancestors().skip(1) {
        if directory == root.as_path() || !directory.starts_with(root) {
            break;
        }
        match fs::symlink_metadata(directory) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if let Some(key) = setup_key(root, directory) {
                    record.directories.insert(key);
                }
            }
            _ => break,
        }
    }
    let digest = |text: &str| justless_core::text::source_digest(text.as_bytes());
    let before = match (&current, record.files.get(&file)) {
        (None, _) => None,
        // Preserve the original `before` snapshot when another setup step (such
        // as `init --hooks` adding `/.justless/` to `.gitignore`) wrote the
        // current bytes.
        (Some(text), Some(entry)) if entry.digest == digest(text) => entry.before.clone(),
        // An unrecorded `.gitignore` that already holds `/.justless/` falls back
        // to in-place stripping on removal instead of restoring `/.justless/`.
        (Some(text), _)
            if file == ".gitignore" && text.lines().any(|line| line.trim() == "/.justless/") =>
        {
            let _ = write_json(&record_path, &record);
            return;
        }
        (Some(text), _) => Some(text.clone()),
    };
    record.files.insert(
        file,
        SetupWritten {
            digest: digest(contents),
            before,
        },
    );
    let _ = write_json(&record_path, &record);
}

/// Adds the Justless status line to the project's local Claude Code settings,
/// unless a status line already applies here. Then it leaves every file as it
/// was and says how to show both.
pub fn install(workspace: &Workspace) -> Result<()> {
    // Check the files before creating the state directory. A write is planned
    // again under the setup lock that `init` takes; anything else changes nothing.
    let mut planned = plan(workspace)?;
    let _guard = if matches!(planned, Plan::Write(..)) {
        workspace.prepare_state()?;
        let guard = lock_state(&workspace.state.join("setup.lock"))?;
        planned = plan(workspace)?;
        Some(guard)
    } else {
        None
    };
    match planned {
        Plan::Write(writes) => {
            for (path, contents) in writes {
                // Record before creating directories so `init --remove` undoes both.
                remember_setup(workspace, &path, &contents);
                if let Some(parent) = path.parent() {
                    private_dir(parent)?;
                }
                write_text(&path, &contents)?;
                println!("Updated {}", path.display());
            }
            println!(
                "Claude Code's status line now shows this session's Justless savings, for you in this project. It appears once the folder is trusted."
            );
        }
        Plan::Present(label) => {
            println!("{label} already shows Justless savings in the status line.");
        }
        Plan::Kept {
            label,
            existing,
            local: true,
        } => {
            eprintln!(
                "Kept the status line set in {label}. Claude Code shows each line a status line command prints as its own row, so to show both, set its \"command\" to:\n  {}",
                serde_json::to_string(&combined(existing["command"].as_str()))?
            );
        }
        // Changing a shared or user status line would add the Justless row for
        // everyone in the project or in every project, so suggest a copy for the
        // local file, which overrides it here only. Its other fields, such as
        // `padding` or `refreshInterval`, carry over.
        Plan::Kept {
            label,
            existing,
            local: false,
        } => {
            let mut setting = if existing.is_object() {
                existing.clone()
            } else {
                json!({"type":"command"})
            };
            setting["command"] = json!(combined(existing["command"].as_str()));
            eprintln!(
                "Kept the status line set in {label}. Claude Code shows each line a status line command prints as its own row, so to show both in this project, for you only, add this to {LOCAL}:\n  {}",
                json!({ "statusLine": setting })
            );
        }
    }
    if !hooks_installed(workspace) {
        println!(
            "Savings appear once the hooks route commands and reads: run `{} init --hooks --agent claude`.",
            workspace.justless()
        );
    }
    Ok(())
}

/// The project's Claude Code settings as stored, to tell whether setup changed them.
pub fn project_settings(workspace: &Workspace) -> Option<Vec<u8>> {
    read_regular(&workspace.root.join(".claude").join("settings.json")).ok()
}

/// Mentions the status line when setup has just changed the project's Claude Code
/// settings, given their contents before, unless the project configures one.
/// Setup that changes nothing stays silent.
pub fn hint(workspace: &Workspace, before: Option<Vec<u8>>) {
    if project_settings(workspace) == before {
        return;
    }
    let directory = workspace.root.join(".claude");
    let configured = ["settings.json", "settings.local.json"].iter().any(|file| {
        read_settings(&directory.join(file), true)
            .ok()
            .flatten()
            .is_some_and(|settings| !settings["statusLine"].is_null())
    });
    if !configured {
        println!(
            "Optional: `{} init --statusline` shows this session's savings in Claude Code's status line.",
            workspace.justless()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_parse_to_unix_milliseconds() {
        assert_eq!(parse_timestamp("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            parse_timestamp("2026-11-17T15:42:21.427Z"),
            Some(1_794_930_141_427)
        );
        assert_eq!(
            parse_timestamp("2026-11-17T17:42:21.4+02:00"),
            Some(1_794_930_141_400)
        );
        assert_eq!(
            parse_timestamp("2024-02-29T00:00:00Z"),
            Some(1_709_164_800_000)
        );
        for bad in [
            "",
            "2026-13-01T00:00:00Z",
            "2026-11-17 15:42",
            "2026-11-17T15:42:21",
        ] {
            assert_eq!(parse_timestamp(bad), None, "{bad}");
        }
    }

    #[test]
    fn lines_shorten_to_the_terminal_width() {
        let tally = Tally {
            runs: 23,
            run_raw: 200_000,
            run_shown: 35_200,
            reads: 1,
            searches: 2,
            ..Tally::default()
        };
        assert_eq!(
            render(&tally, None),
            "justless · net ≈74.7k tokens saved (82%) this session · 23 runs · 1 read · 2 searches"
        );
        assert_eq!(
            render(&tally, Some(72)),
            "justless · net ≈74.7k tokens saved (82%) this session · 23 runs · 1 read"
        );
        assert_eq!(
            render(&tally, Some(71)),
            "justless · net ≈74.7k tokens saved (82%) this session · 23 runs"
        );
        assert_eq!(
            render(&tally, Some(53)),
            "justless · net ≈74.7k tokens saved (82%) this session"
        );
        assert_eq!(
            render(&tally, Some(40)),
            "justless · net ≈74.7k tokens saved (82%)"
        );
        assert_eq!(
            render(&tally, Some(34)),
            "justless · net ≈74.7k tokens saved"
        );
        assert_eq!(
            render(&tally, Some(30)),
            "justless · net ≈74.7k tokens saved"
        );
        assert_eq!(render(&Tally::default(), Some(5)), "justless · ready");
        assert_eq!(short_number(999), "999");
        assert_eq!(short_number(3_000), "3k");
        assert_eq!(short_number(999_949), "999.9k");
        assert_eq!(short_number(1_260_000), "1.3M");
    }

    #[test]
    fn reads_use_code_token_ratio_and_searches_use_logs_ratio() {
        // 95,000 saved bytes of source code: 37,035 tokens at 2.57 B/tok (Code),
        // rather than 43,052 tokens at 2.21 B/tok (Logs, +16%).
        let read_only = Tally {
            reads: 2,
            read_raw: 100_000,
            read_shown: 5_000,
            ..Tally::default()
        };
        assert_eq!(read_only.net_tokens(), Content::Code.tokens_signed(95_000));
        assert_eq!(read_only.net_saved_percent(), Some(95));
        assert_eq!(
            render(&read_only, None),
            "justless · net ≈37k tokens saved (95%) this session · 2 reads"
        );

        // Mixed session splits Read bytes (Code) from run/search bytes (Logs).
        let mixed = Tally {
            runs: 3,
            run_raw: 50_000,
            run_shown: 10_000,
            reads: 1,
            read_raw: 40_000,
            read_shown: 4_000,
            searches: 2,
            search_raw: 10_000,
            search_shown: 2_000,
            ..Tally::default()
        };
        let expected_tokens =
            Content::Code.tokens_signed(36_000) + Content::Logs.tokens_signed(40_000 + 8_000);
        assert_eq!(mixed.net_tokens(), expected_tokens);
        assert_eq!(mixed.net_saved_percent(), Some(84));
        assert_eq!(
            render(&mixed, None),
            format!(
                "justless · net ≈{} tokens saved (84%) this session · 3 runs · 1 read · 2 searches",
                short_number(expected_tokens.unsigned_abs())
            )
        );

        // Zero net savings omits the percentage suffix cleanly.
        let verbatim = Tally {
            runs: 1,
            run_raw: 500,
            run_shown: 500,
            ..Tally::default()
        };
        assert_eq!(verbatim.net_saved_percent(), None);
        assert_eq!(
            render(&verbatim, None),
            "justless · net ≈0 tokens saved this session · 1 run"
        );
    }

    #[test]
    fn replays_and_recalls_come_off_the_session_savings() {
        // A 19,000-byte output shown in 364 bytes, then replayed whole: the
        // session received 364 bytes more than running the command directly.
        let replayed = Tally {
            runs: 1,
            run_raw: 19_000,
            run_shown: 364,
            run_replayed: 19_000,
            ..Tally::default()
        };
        assert_eq!(replayed.net_bytes(), -364);
        assert_eq!(replayed.net_saved_percent(), None);
        assert_eq!(
            render(&replayed, None),
            "justless · initially ≈8.4k tokens saved · net ≈165 extra tokens this session · 1 run"
        );
        // A grouped Grep result recalled in part keeps the rest of its saving.
        let recalled = Tally {
            searches: 1,
            search_raw: 10_000,
            search_shown: 1_000,
            recalled: 4_000,
            ..Tally::default()
        };
        assert_eq!(recalled.net_bytes(), 5_000);
        assert_eq!(recalled.net_saved_percent(), Some(50));
        assert_eq!(
            render(&recalled, None),
            "justless · initially ≈4.1k tokens saved · net ≈2.3k tokens saved (50%) this session · 1 search"
        );
    }

    #[test]
    fn audit_checks_local_and_project_settings_without_writing() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let workspace = Workspace::discover_from(&root).unwrap();
        assert_eq!(audit(&workspace), Audit::Unconfigured);
        assert!(!root.join(".justless").exists());

        let claude = root.join(".claude");
        fs::create_dir_all(&claude).unwrap();
        let project = claude.join("settings.json");
        let local = claude.join("settings.local.json");

        fs::write(
            &project,
            r#"{"statusLine":{"type":"command","command":"justless statusline"}}"#,
        )
        .unwrap();
        assert_eq!(
            audit(&workspace),
            Audit::Installed {
                label: ".claude/settings.json".into()
            }
        );

        // Local settings take precedence over project settings.
        fs::write(
            &local,
            r#"{"statusLine":{"type":"command","command":"echo custom"}}"#,
        )
        .unwrap();
        assert_eq!(
            audit(&workspace),
            Audit::Shadowed {
                label: LOCAL.into(),
                shadowed: Some(".claude/settings.json".into()),
            }
        );

        // Combined command in local settings counts as installed.
        fs::write(
            &local,
            r#"{"statusLine":{"type":"command","command":"input=$(cat); printf '%s' \"$input\" | justless statusline"}}"#,
        )
        .unwrap();
        assert_eq!(
            audit(&workspace),
            Audit::Installed {
                label: LOCAL.into()
            }
        );

        // Unreadable/malformed JSON ahead of project settings is flagged.
        fs::write(&local, "{").unwrap();
        assert!(matches!(
            audit(&workspace),
            Audit::Unreadable { label, .. } if label == LOCAL
        ));
        assert!(!root.join(".justless").exists());
    }

    #[test]
    fn single_pass_tally_short_circuits_without_state_and_aggregates_nested_projects() {
        let temp = tempfile::tempdir().unwrap();
        let launch = temp.path().canonicalize().unwrap();
        fs::write(launch.join("Cargo.toml"), "[package]\nname = \"a\"\n").unwrap();

        // 1. Without `.justless/`, `line()` short-circuits cleanly to ready
        //    without opening the transcript or creating any state files.
        let missing_transcript = launch.join("does-not-exist.jsonl");
        let input = json!({
            "session_id": "sess-1",
            "transcript_path": missing_transcript,
            "cwd": launch,
            "workspace": {"current_dir": launch, "project_dir": launch},
        });
        assert_eq!(
            line(None, &input, 2_000_000, None).as_deref(),
            Some("justless · ready")
        );
        assert!(!launch.join(".justless").exists());

        // 2. With launch + nested projects (one with state, one without) plus
        //    corrupt/empty lines in `.roots`, `.jsonl` ledgers, and `record.json`,
        //    single-pass aggregation totals every valid run and tool replacement.
        let nested_active = launch.join("pkg-active");
        let nested_empty = launch.join("pkg-empty");
        fs::create_dir_all(nested_active.join(".git")).unwrap();
        fs::create_dir_all(nested_empty.join(".git")).unwrap();

        let digest = session_digest("sess-1");
        let start = 1_767_323_045_678u64;
        let transcript = launch.join("transcript.jsonl");
        fs::write(
            &transcript,
            "{\"type\":\"permission-mode\"}\n\
             not json\n\
             {\"type\":\"user\",\"timestamp\":\"2026-01-02T03:04:05.678Z\"}\n",
        )
        .unwrap();

        // Launch project: one hook run + one corrupt run + one Read replacement.
        let launch_runs = launch.join(".justless/runs");
        fs::create_dir_all(launch_runs.join("run-1")).unwrap();
        fs::write(
            launch_runs.join("run-1/record.json"),
            json!({"completed_ms": start + 500, "raw_bytes": 20_000, "preview_bytes": 1_952, "footer_bytes": 48, "hook": true}).to_string(),
        )
        .unwrap();
        fs::create_dir_all(launch_runs.join("run-corrupt")).unwrap();
        fs::write(launch_runs.join("run-corrupt/record.json"), "{broken").unwrap();
        fs::write(launch_runs.join("stray-file"), "ignore").unwrap();

        let launch_sessions = launch.join(".justless/sessions");
        fs::create_dir_all(&launch_sessions).unwrap();
        fs::write(
            launch_sessions.join(format!("{digest}.jsonl")),
            "\nnot-json\n{\"tool\":\"Read\",\"raw\":50000,\"shown\":5000}\n   \n",
        )
        .unwrap();
        fs::write(
            launch_sessions.join(format!("{digest}.roots")),
            format!(
                "\n{}\n{}\n{}\n/outside/path\n",
                nested_active.display(),
                nested_active.display(),
                nested_empty.display()
            ),
        )
        .unwrap();

        // Active nested project: one hook run + one Grep replacement.
        let nested_runs = nested_active.join(".justless/runs/run-2");
        fs::create_dir_all(&nested_runs).unwrap();
        fs::write(
            nested_runs.join("record.json"),
            json!({"completed_ms": start + 900, "raw_bytes": 10_000, "preview_bytes": 952, "footer_bytes": 48, "hook": true}).to_string(),
        )
        .unwrap();
        let nested_sessions = nested_active.join(".justless/sessions");
        fs::create_dir_all(&nested_sessions).unwrap();
        fs::write(
            nested_sessions.join(format!("{digest}.jsonl")),
            "{\"tool\":\"Grep\",\"raw\":12000,\"shown\":2000}\n",
        )
        .unwrap();

        let active_input = json!({
            "session_id": "sess-1",
            "transcript_path": transcript,
            "cwd": launch,
            "workspace": {"current_dir": launch, "project_dir": launch},
        });
        let expected_tally = Tally {
            runs: 2,
            run_raw: 30_000,
            run_shown: 3_000,
            reads: 1,
            read_raw: 50_000,
            read_shown: 5_000,
            searches: 1,
            search_raw: 12_000,
            search_shown: 2_000,
            ..Tally::default()
        };
        assert_eq!(
            line(None, &active_input, start + 5_000, None).as_deref(),
            Some(render(&expected_tally, None).as_str())
        );
        // Never creates state in nested projects that had none.
        assert!(!nested_empty.join(".justless").exists());
        // Invalid timezone offsets are rejected cleanly.
        assert_eq!(parse_timestamp("2026-11-17T15:42:21+25:00"), None);
        assert_eq!(parse_timestamp("2026-11-17T15:42:21+-1:00"), None);
    }

    #[cfg(unix)]
    #[test]
    fn transcript_start_falls_back_to_created_on_read_error() {
        let temp = tempfile::tempdir().unwrap();
        // Opening a directory succeeds on Unix and `read_until` fails with EISDIR;
        // `transcript_start` must break into the file metadata `created()` fallback.
        let expected = fs::metadata(temp.path())
            .ok()
            .and_then(|meta| meta.created().ok())
            .map(millis);
        assert_eq!(transcript_start(temp.path()), expected);
    }

    #[cfg(unix)]
    #[test]
    fn session_files_append_and_symlinked_settings_refuse_named_pipes() {
        let temp = tempfile::tempdir().unwrap();
        let fifo = |path: &Path| {
            let status = std::process::Command::new("mkfifo")
                .arg(path)
                .status()
                .unwrap();
            assert!(status.success(), "mkfifo {}", path.display());
        };
        let state = temp.path().join(".justless");
        let sessions = state.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let digest = session_digest("fifo-session");
        let ledger_path = ledger(&state, &digest);
        let roots_path = roots_file(&state, &digest);
        fifo(&ledger_path);
        fifo(&roots_path);
        // Appending to a named pipe must fail immediately instead of blocking.
        assert!(append(&ledger_path, b"{\"tool\":\"Read\"}\n").is_none());
        assert!(append(&roots_path, b"/tmp/nested\n").is_none());
        // Registering a nested root against a parent whose `.roots` is a FIFO must not block.
        let nested = temp.path().join("nested");
        fs::create_dir_all(&nested).unwrap();
        register(&nested, &digest);
        // Computing the status line when both `.jsonl` and `.roots` are FIFOs must not block.
        let input = json!({
            "session_id": "fifo-session",
            "cwd": temp.path(),
            "workspace": {"current_dir": temp.path(), "project_dir": temp.path()},
            "cost": {"total_duration_ms": 1000}
        });
        assert!(line(Some(temp.path()), &input, now_ms(), None).is_some());
        // A symlink to a named pipe must be rejected even when `follow` is true.
        let pipe_target = temp.path().join("settings.fifo");
        fifo(&pipe_target);
        let link = temp.path().join("settings-link.json");
        std::os::unix::fs::symlink(&pipe_target, &link).unwrap();
        let err = read_settings(&link, true).unwrap_err().to_string();
        assert!(err.contains("must be a regular file"), "{err}");
    }

    #[test]
    fn concurrent_sessions_isolate_tagged_runs_keep_legacy_fallback_and_fold_proxy_savings() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        fs::write(root.join("Cargo.toml"), "[package]\nname = \"p\"\n").unwrap();
        let start = 1_767_323_045_678u64; // 2026-01-02T03:04:05.678Z
        let transcript = root.join("transcript.jsonl");
        fs::write(
            &transcript,
            "{\"type\":\"user\",\"timestamp\":\"2026-01-02T03:04:05.678Z\"}\n",
        )
        .unwrap();

        let d1 = session_digest("sess-a");
        let d2 = session_digest("sess-b");
        let runs = root.join(".justless/runs");
        fs::create_dir_all(runs.join("run-a")).unwrap();
        fs::create_dir_all(runs.join("run-b")).unwrap();
        fs::create_dir_all(runs.join("run-legacy")).unwrap();

        fs::write(
            runs.join("run-a/record.json"),
            json!({
                "completed_ms": start + 1_000,
                "raw_bytes": 20_000,
                "preview_bytes": 2_000,
                "footer_bytes": 0,
                "hook": true,
                "session": d1,
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            runs.join("run-b/record.json"),
            json!({
                "completed_ms": start + 1_500,
                "raw_bytes": 50_000,
                "preview_bytes": 5_000,
                "footer_bytes": 0,
                "hook": true,
                "session": d2,
            })
            .to_string(),
        )
        .unwrap();
        // Legacy record without `session` counts for both via timestamp fallback.
        fs::write(
            runs.join("run-legacy/record.json"),
            json!({
                "completed_ms": start + 2_000,
                "raw_bytes": 10_000,
                "preview_bytes": 1_000,
                "footer_bytes": 0,
                "hook": true,
            })
            .to_string(),
        )
        .unwrap();

        // Proxy ledger: sess-a gets a clearing move + a live compaction; sess-b gets
        // an unrelated clearing move; older month & corrupt lines are skipped cleanly.
        let proxy = root.join(".justless/proxy");
        fs::create_dir_all(&proxy).unwrap();
        fs::write(
            proxy.join("requests-2025-12.jsonl"),
            b"\xff corrupt old month\n",
        )
        .unwrap();
        let ledger_lines = [
            json!({
                "ts": start + 3_000,
                "session": "sess-a",
                "path": "messages",
                "status": 200,
                "newly_cleared": {"results": 3, "bytes": 15_000, "est_tokens": 3_750},
            })
            .to_string(),
            json!({
                "ts": start + 4_000,
                "session": "sess-a",
                "path": "messages",
                "status": 200,
                "live_compacted": {
                    "results": 2,
                    "bytes_before": 12_000,
                    "bytes_after": 2_000,
                    "saved_bytes": 10_000,
                    "est_tokens": 2_500,
                },
            })
            .to_string(),
            json!({
                "ts": start + 4_500,
                "session": "sess-b",
                "path": "messages",
                "status": 200,
                "newly_cleared": {"results": 5, "bytes": 40_000, "est_tokens": 10_000},
            })
            .to_string(),
            "{broken-json".to_owned(),
        ]
        .join("\n")
            + "\n";
        fs::write(proxy.join("requests-2026-01.jsonl"), ledger_lines).unwrap();

        let input_for = |session: &str| {
            json!({
                "session_id": session,
                "transcript_path": transcript,
                "cwd": root,
                "workspace": {"current_dir": root, "project_dir": root},
            })
        };

        // sess-a: run-a + run-legacy (2 runs: 30,000 -> 3,000) + proxy (5 results: 27,000 -> 2,000).
        let expected_a = Tally {
            runs: 2,
            run_raw: 30_000,
            run_shown: 3_000,
            proxy_results: 5,
            proxy_raw: 27_000,
            proxy_shown: 2_000,
            ..Tally::default()
        };
        assert_eq!(
            line(None, &input_for("sess-a"), start + 10_000, None).as_deref(),
            Some(render(&expected_a, None).as_str())
        );

        // sess-b: run-b + run-legacy (2 runs: 60,000 -> 6,000) + proxy (5 results: 40,000 -> 0).
        let expected_b = Tally {
            runs: 2,
            run_raw: 60_000,
            run_shown: 6_000,
            proxy_results: 5,
            proxy_raw: 40_000,
            proxy_shown: 0,
            ..Tally::default()
        };
        assert_eq!(
            line(None, &input_for("sess-b"), start + 10_000, None).as_deref(),
            Some(render(&expected_b, None).as_str())
        );

        // sess-c (concurrent session with no runs/proxy of its own) sees ONLY run-legacy.
        let expected_c = Tally {
            runs: 1,
            run_raw: 10_000,
            run_shown: 1_000,
            ..Tally::default()
        };
        assert_eq!(
            line(None, &input_for("sess-c"), start + 10_000, None).as_deref(),
            Some(render(&expected_c, None).as_str())
        );

        // Status line must remain strictly read-only (no lock files created).
        assert!(!proxy.join("ledger.lock").exists());
        assert!(!proxy.join("conversations.lock").exists());

        // A named pipe in `.justless/proxy/` must never block `statusline`.
        #[cfg(unix)]
        {
            let fifo = proxy.join("requests-2026-02.jsonl");
            assert!(
                std::process::Command::new("mkfifo")
                    .arg(&fifo)
                    .status()
                    .unwrap()
                    .success()
            );
            assert_eq!(
                line(None, &input_for("sess-a"), start + 10_000, None).as_deref(),
                Some(render(&expected_a, None).as_str())
            );
        }
    }

    #[test]
    fn parse_input_handles_empty_huge_truncated_deeply_nested_and_invalid_utf8() {
        assert_eq!(parse_input(&b""[..]), Value::Null);
        assert_eq!(parse_input(&b"\xff\xfe\xfd"[..]), Value::Null);
        assert_eq!(parse_input(&b"{\"session_id\":\"abc\""[..]), Value::Null);

        // Deeply nested JSON hits serde_json's recursion limit cleanly without panicking.
        let deep = format!("{}{}", "[".repeat(500), "]".repeat(500));
        assert_eq!(parse_input(deep.as_bytes()), Value::Null);

        // Huge stdin (> STDIN_SCAN) is capped and rejected cleanly instead of OOMing.
        let mut huge = Vec::with_capacity((STDIN_SCAN as usize) + 64);
        huge.extend_from_slice(b"{\"pad\":\"");
        huge.resize((STDIN_SCAN as usize) + 32, b'a');
        huge.extend_from_slice(b"\"}");
        assert_eq!(parse_input(huge.as_slice()), Value::Null);

        // Valid JSON within the cap decodes intact.
        let valid = br#"{"session_id":"s-ok","cost":{"total_duration_ms":500}}"#;
        let parsed = parse_input(&valid[..]);
        assert_eq!(parsed["session_id"], "s-ok");
        assert_eq!(parsed["cost"]["total_duration_ms"], 500);
    }

    #[test]
    fn line_resilience_on_malformed_inputs_oversized_records_traversal_roots_and_zero_writes() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let project = base.join("project");
        let outside = base.join("outside");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(project.join("Cargo.toml"), "[package]\nname = \"proj\"\n").unwrap();
        fs::write(outside.join("Cargo.toml"), "[package]\nname = \"out\"\n").unwrap();

        // Missing workspace returns `None` (which `run()` turns into bare `justless`).
        let missing = json!({"cwd": base.join("does-not-exist"), "session_id": "s-missing"});
        assert_eq!(line(None, &missing, 1_700_000_000_000, None), None);
        assert!(!project.join(".justless").exists());

        // Malformed / non-object JSON and non-finite / huge duration values never panic
        // and never create `.justless/`.
        for weird in [
            Value::Null,
            json!(42),
            json!(["array"]),
            json!({"session_id": 123, "cwd": project, "cost": {"total_duration_ms": -5}}),
            json!({"session_id": "", "cwd": project, "cost": {"total_duration_ms": 1e30}}),
            json!({"session_id": "secret-token-ghp_1234567890abcdef", "cwd": project}),
        ] {
            let out = line(Some(&project), &weird, 1_700_000_000_000, Some(80)).unwrap();
            assert!(
                !out.contains(['\n', '\r']),
                "must stay single-line: {out:?}"
            );
            assert!(
                !out.contains("ghp_"),
                "must never echo session/input text: {out:?}"
            );
        }
        assert!(!project.join(".justless").exists());

        // Invalid calendar dates fail cleanly while leap days parse.
        assert_eq!(parse_timestamp("2026-02-29T00:00:00Z"), None);
        assert_eq!(parse_timestamp("2026-04-31T00:00:00Z"), None);
        assert!(parse_timestamp("2024-02-29T00:00:00Z").is_some());

        // Set up state in `project` and an unrelated sibling `outside`:
        // 1) `.roots` path-traversal (`../outside`) and symlink escape must be ignored.
        // 2) An oversized `record.json` (> RECORD_SCAN) must be skipped without OOM.
        // 3) Sensitive strings in run records never appear in the status line.
        let now = 1_770_000_000_000u64;
        let start = now - 5_000;
        let secret_session = "sess-AKIAIOSFODNN7EXAMPLE";
        let digest = session_digest(secret_session);

        // Outside sibling has a big run that must NOT be counted via `../outside` traversal.
        fs::create_dir_all(outside.join(".justless/runs/run-outside")).unwrap();
        fs::write(
            outside.join(".justless/runs/run-outside/record.json"),
            json!({
                "completed_ms": start + 1_000,
                "raw_bytes": 999_000,
                "preview_bytes": 1_000,
                "footer_bytes": 0,
                "hook": true,
                "session": digest,
            })
            .to_string(),
        )
        .unwrap();

        fs::create_dir_all(project.join(".justless/runs/run-valid")).unwrap();
        fs::write(
            project.join(".justless/runs/run-valid/record.json"),
            json!({
                "completed_ms": start + 1_000,
                "raw_bytes": 22_100,
                "preview_bytes": 2_100,
                "footer_bytes": 0,
                "hook": true,
                "session": digest,
                "label": "secret-cmd-ghp_999999999999",
            })
            .to_string(),
        )
        .unwrap();

        // Oversized record (> 1 MiB) is skipped cleanly.
        fs::create_dir_all(project.join(".justless/runs/run-huge")).unwrap();
        let mut huge_record = String::with_capacity((RECORD_SCAN as usize) + 256);
        huge_record.push_str(r#"{"completed_ms":1770000000000,"raw_bytes":500000,"preview_bytes":100,"footer_bytes":0,"hook":true,"pad":""#);
        huge_record.extend(std::iter::repeat_n('x', (RECORD_SCAN as usize) + 64));
        huge_record.push_str("\"}");
        fs::write(
            project.join(".justless/runs/run-huge/record.json"),
            huge_record,
        )
        .unwrap();

        let mut roots_lines = format!("{}/../outside\n", project.display());
        #[cfg(unix)]
        {
            let escape_link = project.join("escape-link");
            std::os::unix::fs::symlink(&outside, &escape_link).unwrap();
            roots_lines.push_str(&format!("{}\n", escape_link.display()));
        }
        fs::create_dir_all(project.join(".justless/sessions")).unwrap();
        fs::write(
            project.join(format!(".justless/sessions/{digest}.roots")),
            roots_lines,
        )
        .unwrap();

        let input = json!({
            "session_id": secret_session,
            "cwd": project,
            "workspace": {"current_dir": project, "project_dir": project},
            "cost": {"total_duration_ms": 5_000},
        });
        let out = line(None, &input, now, None).expect("statusline output");
        assert!(!out.contains(['\n', '\r']), "{out:?}");
        assert!(!out.contains("AKIA"), "{out:?}");
        assert!(!out.contains("ghp_"), "{out:?}");
        assert!(
            out.contains("1 run") && !out.contains("2 runs"),
            "oversized record and outside traversal must both be skipped: {out}"
        );
        // Zero-write guarantee: no lock files created by `line()`.
        assert!(!project.join(".justless/capture.lock").exists());
        assert!(!project.join(".justless/setup.lock").exists());
    }

    #[test]
    fn install_records_setup_entries_before_writing_for_clean_removal() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        fs::write(root.join("package.json"), "{}\n").unwrap();
        // Run `remember_setup` directly on a new `.claude/settings.local.json` and
        // a pre-existing `.gitignore` to verify `.justless/setup.json` records
        // created directories and preserves `before` snapshots across chained writes.
        let ws = Workspace::discover_from(&root).unwrap();
        ws.prepare_state().unwrap();

        let local = root.join(LOCAL);
        let contents = "{\n  \"statusLine\": {\n    \"command\": \"justless statusline\",\n    \"type\": \"command\"\n  }\n}\n";
        remember_setup(&ws, &local, contents);
        fs::create_dir_all(local.parent().unwrap()).unwrap();
        write_text(&local, contents).unwrap();

        let record: SetupRecord =
            serde_json::from_slice(&read_regular(&ws.state.join(SETUP_RECORD)).unwrap()).unwrap();
        assert!(record.directories.contains(".claude"));
        assert_eq!(record.files[LOCAL].before, None);
        assert_eq!(
            record.files[LOCAL].digest,
            justless_core::text::source_digest(contents.as_bytes())
        );

        // Chained `.gitignore` write preserves the original pre-Justless `before`.
        let gitignore = root.join(".gitignore");
        let original = "target/\n";
        let after_hooks = "target/\n\n/.justless/\n";
        let after_statusline = "target/\n\n/.justless/\n/.claude/settings.local.json\n";
        fs::write(&gitignore, original).unwrap();
        remember_setup(&ws, &gitignore, after_hooks);
        write_text(&gitignore, after_hooks).unwrap();
        remember_setup(&ws, &gitignore, after_statusline);
        write_text(&gitignore, after_statusline).unwrap();

        let record: SetupRecord =
            serde_json::from_slice(&read_regular(&ws.state.join(SETUP_RECORD)).unwrap()).unwrap();
        assert_eq!(record.files[".gitignore"].before.as_deref(), Some(original));
        assert_eq!(
            record.files[".gitignore"].digest,
            justless_core::text::source_digest(after_statusline.as_bytes())
        );
    }

    #[test]
    fn formatting_edge_cases_zero_runs_nested_workspaces_long_session_ids_and_huge_figures() {
        // 1. Billion-scale token formatting (`B` tier) and extreme overflow immunity.
        assert_eq!(short_number(999_949_999), "999.9M");
        assert_eq!(short_number(999_950_000), "1B");
        assert_eq!(short_number(1_260_000_000), "1.3B");
        assert_eq!(short_number(10_000_000_000), "10B");

        let huge_positive = Tally {
            runs: u64::MAX,
            run_raw: u64::MAX,
            run_shown: 1_000,
            reads: 500,
            read_raw: 10_000_000_000,
            read_shown: 100_000,
            searches: 1_000,
            search_raw: 5_000_000_000,
            search_shown: 50_000,
            proxy_results: 250,
            proxy_raw: 5_000_000_000,
            proxy_shown: 25_000,
            ..Tally::default()
        };
        for width in [None, Some(80), Some(1)] {
            let rendered = render(&huge_positive, width);
            assert!(
                !rendered.is_empty() && !rendered.contains(['\n', '\r']),
                "{rendered:?}"
            );
            assert!(
                !rendered.contains("NaN") && !rendered.contains("inf"),
                "{rendered:?}"
            );
            assert!(rendered.contains("B tokens saved"), "{rendered:?}");
        }

        let huge_negative = Tally {
            runs: 2,
            run_raw: 10_000,
            run_shown: 500,
            run_replayed: u64::MAX,
            ..Tally::default()
        };
        let neg_rendered = render(&huge_negative, Some(100));
        assert!(
            neg_rendered.contains("extra tokens")
                && !neg_rendered.contains(['\n', '\r'])
                && !neg_rendered.contains("NaN"),
            "{neg_rendered:?}"
        );

        // 2. Very long session ID (64 KiB with newlines, quotes, Unicode, and fake
        //    secrets) hashes to 24-hex digest, stays single-line, and writes nothing.
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        fs::write(root.join("Cargo.toml"), "[package]\nname = \"sl-edge\"\n").unwrap();
        let mut long_session = "sess-\n\"ghp_1234567890abcdef\"-é-".to_owned();
        long_session.push_str(&"x".repeat(65_536));
        let digest = session_digest(&long_session);
        assert_eq!(digest.len(), 24);
        assert!(digest.bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(!contains_bytes(b"short-line", long_session.as_bytes()));

        // Zero runs with no `.justless/`: ready line, zero writes.
        let zero_input = json!({
            "session_id": long_session,
            "cwd": root,
            "workspace": {"current_dir": root, "project_dir": root},
        });
        assert_eq!(
            line(None, &zero_input, 1_770_000_000_000, Some(60)).as_deref(),
            Some("justless · ready")
        );
        assert!(!root.join(".justless").exists());

        // 3. Nested workspaces cap cleanly at `MAX_NESTED_WORKSPACES` (64) and never write.
        let now = 1_770_000_000_000u64;
        let start = now - 5_000;
        let sessions_dir = root.join(".justless/sessions");
        fs::create_dir_all(&sessions_dir).unwrap();
        let mut roots_listing = String::new();
        for i in 0..(MAX_NESTED_WORKSPACES + 6) {
            let sub = root.join(format!("pkg-{i:03}"));
            fs::create_dir_all(sub.join(".git")).unwrap();
            let run_dir = sub.join(".justless/runs/run-1");
            fs::create_dir_all(&run_dir).unwrap();
            fs::write(
                run_dir.join("record.json"),
                json!({
                    "completed_ms": start + 500,
                    "raw_bytes": 10_000,
                    "preview_bytes": 1_000,
                    "footer_bytes": 0,
                    "hook": true,
                    "session": digest,
                })
                .to_string(),
            )
            .unwrap();
            roots_listing.push_str(&format!("{}\n", sub.display()));
        }
        fs::write(sessions_dir.join(format!("{digest}.roots")), &roots_listing).unwrap();
        let nested_input = json!({
            "session_id": long_session,
            "cwd": root,
            "workspace": {"current_dir": root, "project_dir": root},
            "cost": {"total_duration_ms": 5_000},
        });
        let out = line(None, &nested_input, now, None).expect("nested statusline");
        assert!(!out.contains(['\n', '\r']), "{out:?}");
        assert!(!out.contains("ghp_"), "{out:?}");
        assert!(
            out.contains(&format!("{MAX_NESTED_WORKSPACES} runs")),
            "expected cap at {MAX_NESTED_WORKSPACES} runs: {out}"
        );
        assert!(!root.join(".justless/setup.lock").exists());
    }

    #[test]
    fn edge_case_hardening_rejects_oversized_valid_prefix_absurd_durations_and_symlinks() {
        // 1. Valid JSON followed by trailing padding pushing stdin past STDIN_SCAN is rejected cleanly.
        let mut over_cap = Vec::with_capacity((STDIN_SCAN as usize) + 64);
        over_cap.extend_from_slice(br#"{"session_id":"s1"}"#);
        over_cap.resize((STDIN_SCAN as usize) + 16, b' ');
        assert_eq!(parse_input(over_cap.as_slice()), Value::Null);

        // 2. `single_line` strips control characters (newlines, tabs, NUL, ANSI ESC) cleanly.
        assert_eq!(
            single_line("justless\r\n·\tready\x00\x1b".into()),
            "justless  · ready"
        );

        // 3. Absurd duration > `now` yields `None` instead of saturating to epoch 0 and sweeping history.
        let now = 1_770_000_000_000u64;
        assert_eq!(
            session_start(&json!({"cost": {"total_duration_ms": 1e30}}), now),
            None
        );
        assert_eq!(
            session_start(&json!({"cost": {"total_duration_ms": u64::MAX}}), now),
            None
        );
        assert_eq!(
            session_start(&json!({"cost": {"total_duration_ms": 5_000}}), now),
            Some(now - 5_000)
        );

        // 4. Symlinked `.justless`, run dir, `record.json`, session ledger, and proxy ledger are skipped
        //    with zero writes and single-line output.
        #[cfg(unix)]
        {
            let temp = tempfile::tempdir().unwrap();
            let base = temp.path().canonicalize().unwrap();
            let project = base.join("proj");
            let decoy = base.join("decoy");
            fs::create_dir_all(&project).unwrap();
            fs::create_dir_all(decoy.join("runs/run-decoy")).unwrap();
            fs::write(project.join("Cargo.toml"), "[package]\nname = \"p\"\n").unwrap();
            let digest = session_digest("sess-sym");
            fs::write(
                decoy.join("runs/run-decoy/record.json"),
                json!({
                    "completed_ms": now - 1_000,
                    "raw_bytes": 99_000,
                    "preview_bytes": 1_000,
                    "footer_bytes": 0,
                    "hook": true,
                    "session": digest,
                })
                .to_string(),
            )
            .unwrap();

            // Symlinked `.justless/` dir is ignored cleanly.
            std::os::unix::fs::symlink(&decoy, project.join(".justless")).unwrap();
            let input = json!({
                "session_id": "sess-sym",
                "cwd": project,
                "workspace": {"current_dir": project, "project_dir": project},
                "cost": {"total_duration_ms": 5_000},
            });
            assert_eq!(
                line(None, &input, now, None).as_deref(),
                Some("justless · ready")
            );
            fs::remove_file(project.join(".justless")).unwrap();

            // Real `.justless/` containing symlinked run dir and symlinked `record.json` ignores both.
            fs::create_dir_all(project.join(".justless/runs/run-sym-file")).unwrap();
            std::os::unix::fs::symlink(
                decoy.join("runs/run-decoy"),
                project.join(".justless/runs/run-sym-dir"),
            )
            .unwrap();
            std::os::unix::fs::symlink(
                decoy.join("runs/run-decoy/record.json"),
                project.join(".justless/runs/run-sym-file/record.json"),
            )
            .unwrap();
            assert_eq!(
                line(None, &input, now, None).as_deref(),
                Some("justless · ready")
            );
            assert!(!project.join(".justless/setup.lock").exists());
        }
    }

    #[test]
    fn statusline_bounds_archive_recalls_and_rejects_symlinked_transcript_and_recalls() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let project = base.join("proj");
        fs::create_dir_all(project.join(".justless/sessions")).unwrap();
        fs::write(project.join("Cargo.toml"), "[package]\nname = \"sl-p0\"\n").unwrap();

        let now = 1_770_000_000_000u64;
        let start = now - 10_000;
        let digest = session_digest("sess-recalls");
        fs::write(
            project.join(format!(".justless/sessions/{digest}.jsonl")),
            format!(
                "{}\n",
                json!({"tool": "Grep", "raw": 20_000, "shown": 2_000})
            ),
        )
        .unwrap();

        // 1. Oversized (> 256 KiB) `archive-recalls.jsonl` containing invalid UTF-8 bytes
        //    and a giant 64 KiB line before valid tail recalls must not hang, OOM, or drop
        //    the valid recalls at the tail.
        let mut raw = Vec::new();
        for _ in 0..6_000 {
            raw.extend_from_slice(
                format!(
                    "{{\"ms\":{},\"bytes\":10,\"proxy\":false}}\n",
                    start - 5_000
                )
                .as_bytes(),
            );
        }
        assert!(raw.len() > 260_000);
        raw.extend_from_slice(b"\xff\xfeinvalid-utf8-line\n");
        raw.extend_from_slice(&vec![b'a'; 64 * 1024]);
        raw.push(b'\n');
        raw.extend_from_slice(
            format!(
                "{{\"ms\":{},\"bytes\":1500,\"proxy\":false}}\n",
                start + 500
            )
            .as_bytes(),
        );
        fs::write(project.join(".justless/archive-recalls.jsonl"), &raw).unwrap();

        let input = json!({
            "session_id": "sess-recalls",
            "cwd": project,
            "workspace": {"current_dir": project, "project_dir": project},
            "cost": {"total_duration_ms": 10_000},
        });
        let out = line(None, &input, now, None).expect("statusline with oversized recalls");
        assert!(!out.contains(['\n', '\r']), "{out:?}");
        // Raw 20,000 - shown 2,000 - recalled 1,500 = 16,500 B (~16.1 KB) saved.
        assert!(out.contains("saved"), "{out}");

        // 2. Symlinked `transcript_path` and symlinked `archive-recalls.jsonl` are rejected cleanly.
        #[cfg(unix)]
        {
            let outside_transcript = base.join("outside-transcript.jsonl");
            fs::write(
                &outside_transcript,
                "{\"timestamp\":\"2026-01-01T00:00:00.000Z\"}\n",
            )
            .unwrap();
            let sym_transcript = base.join("sym-transcript.jsonl");
            std::os::unix::fs::symlink(&outside_transcript, &sym_transcript).unwrap();
            assert_eq!(transcript_start(&sym_transcript), None);

            let outside_recalls = base.join("outside-recalls.jsonl");
            fs::write(
                &outside_recalls,
                format!(
                    "{{\"ms\":{},\"bytes\":18000,\"proxy\":false}}\n",
                    start + 500
                ),
            )
            .unwrap();
            let recalls_path = project.join(".justless/archive-recalls.jsonl");
            fs::remove_file(&recalls_path).unwrap();
            std::os::unix::fs::symlink(&outside_recalls, &recalls_path).unwrap();
            let after_sym = line(None, &input, now, None).expect("statusline ignores symlink");
            // Symlinked recalls (18,000 B) must NOT subtract from the 18,000 B savings!
            assert!(after_sym.contains("saved"), "{after_sym}");
            assert!(!after_sym.contains("0 B"), "{after_sym}");
        }
    }
}
