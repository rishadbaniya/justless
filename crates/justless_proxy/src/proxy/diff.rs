//! Compact, line-referenced summary for unified diffs (`diff --git` and `diff -u`).
//!
//! Emits per-file `+A/-D` statistics and `@@` hunk headers annotated with exact
//! 1-based archive line spans (`[L120-L185]`) so an agent can retrieve any file
//! or hunk verbatim via `justless recall <id> --from A --to B`.
//!
//! Fails closed (`None`) on non-diff text, prose containing a quoted diff snippet,
//! binary/NUL payloads, or when the summary cannot fit strictly smaller within `budget`.

use std::borrow::Cow;
use std::fmt::Write as _;

use justless_core::text::ANSI;

/// Upper bound on diff payload inspected (matches `compact::MAX_STRUCTURED_BYTES`).
const MAX_DIFF_BYTES: usize = 2 * 1024 * 1024;
/// Maximum displayed characters for one hunk header line.
const MAX_HUNK_HEADER_BYTES: usize = 140;
/// Maximum commit preamble lines preserved before the first file header.
const MAX_PREAMBLE_LINES: usize = 3;

#[derive(Clone, Debug)]
struct DiffHunk {
    header: String,
    start_line: usize,
    end_line: usize,
    added: usize,
    removed: usize,
}

#[derive(Clone, Debug)]
struct DiffFile {
    path: String,
    status: Option<&'static str>,
    start_line: usize,
    end_line: usize,
    added: usize,
    removed: usize,
    hunks: Vec<DiffHunk>,
}

struct ParsedDiff {
    preamble: Vec<String>,
    files: Vec<DiffFile>,
    total_added: usize,
    total_removed: usize,
    total_hunks: usize,
    saw_diff_git: bool,
    covered_lines: usize,
    total_lines: usize,
}

/// Attempts to compact a unified diff (`diff --git` or `--- `/`+++ ` + `@@ `)
/// into a per-file `+A/-D` and `@@` hunk index with exact 1-based line spans
/// `[LA-LB]` fitting strictly within `budget` bytes.
///
/// When `direct_recall` is true, the header notes `--from A --to B` retrieval.
pub(super) fn compact_unified_diff(
    text: &str,
    budget: usize,
    direct_recall: bool,
) -> Option<String> {
    if text.is_empty() || text.len() > MAX_DIFF_BYTES || budget < 128 || text.contains('\0') {
        return None;
    }
    // Fast rejection before line scanning.
    if !text.contains("@@ ") && !text.contains("@@@") && !text.contains("diff --git ") {
        return None;
    }

    let parsed = parse_diff(text)?;
    let rendered = render_diff(&parsed, budget, direct_recall)?;
    (rendered.len() <= budget && rendered.len() < text.len()).then_some(rendered)
}

fn strip_ansi(line: &str) -> Cow<'_, str> {
    let trimmed = line.trim_end_matches(['\r', '\n']);
    if trimmed.contains('\x1b') {
        ANSI.replace_all(trimmed, "")
    } else {
        Cow::Borrowed(trimmed)
    }
}

fn parse_diff(text: &str) -> Option<ParsedDiff> {
    let raw_lines: Vec<&str> = text.split_inclusive('\n').collect();
    let total_lines = raw_lines.len();
    if total_lines < 4 {
        return None;
    }
    let plain: Vec<Cow<'_, str>> = raw_lines.iter().map(|l| strip_ansi(l)).collect();

    let mut preamble: Vec<String> = Vec::new();
    let mut preamble_lines = 0usize;
    let mut files: Vec<DiffFile> = Vec::new();
    let mut saw_diff_git = false;

    // Active hunk remaining expected line counts (0, 0 when outside a hunk or counts satisfied).
    let mut in_hunk = false;
    let mut old_rem: usize = 0;
    let mut new_rem: usize = 0;

    let mut i = 0usize;
    while i < total_lines {
        let line_no = i + 1;
        let line = plain[i].as_ref();

        // 1. Git diff header (`diff --git a/... b/...` or `diff --cc ...`) never starts with
        //    ' ', '+', or '-', so it always begins a new file section.
        if let Some(path) = parse_diff_git_header(line) {
            saw_diff_git = true;
            in_hunk = false;
            old_rem = 0;
            new_rem = 0;
            files.push(DiffFile {
                path,
                status: None,
                start_line: line_no,
                end_line: line_no,
                added: 0,
                removed: 0,
                hunks: Vec::new(),
            });
            i += 1;
            continue;
        }

        // 2. Non-git `Index: path` followed by `===...` + `--- ` + `+++ `.
        if !in_hunk
            && line.starts_with("Index: ")
            && i + 3 < total_lines
            && plain[i + 1].starts_with("===")
            && plain[i + 2].starts_with("--- ")
            && plain[i + 3].starts_with("+++ ")
        {
            let path = parse_plus_minus_pair(plain[i + 2].as_ref(), plain[i + 3].as_ref())
                .unwrap_or_else(|| line["Index: ".len()..].trim().to_owned());
            let status = file_status_from_headers(plain[i + 2].as_ref(), plain[i + 3].as_ref());
            files.push(DiffFile {
                path,
                status,
                start_line: line_no,
                end_line: line_no + 3,
                added: 0,
                removed: 0,
                hunks: Vec::new(),
            });
            i += 4;
            continue;
        }

        // 3. Standalone `diff -u ...` / `diff -ru ...` header preceding `--- ` + `+++ `.
        if !in_hunk
            && line.starts_with("diff -")
            && i + 2 < total_lines
            && plain[i + 1].starts_with("--- ")
            && plain[i + 2].starts_with("+++ ")
        {
            let path = parse_plus_minus_pair(plain[i + 1].as_ref(), plain[i + 2].as_ref())
                .unwrap_or_else(|| "file".to_owned());
            let status = file_status_from_headers(plain[i + 1].as_ref(), plain[i + 2].as_ref());
            files.push(DiffFile {
                path,
                status,
                start_line: line_no,
                end_line: line_no + 2,
                added: 0,
                removed: 0,
                hunks: Vec::new(),
            });
            i += 3;
            continue;
        }

        // 4. Hunk header (`@@ -a[,b] +c[,d] @@` or combined `@@@ ... @@@`).
        if let Some((o_cnt, n_cnt)) = parse_hunk_header(line)
            && let Some(file) = files.last_mut()
        {
            in_hunk = true;
            old_rem = o_cnt;
            new_rem = n_cnt;
            file.end_line = line_no;
            file.hunks.push(DiffHunk {
                header: truncate_str(line, MAX_HUNK_HEADER_BYTES),
                start_line: line_no,
                end_line: line_no,
                added: 0,
                removed: 0,
            });
            i += 1;
            continue;
        }

        // 5. `--- ` + `+++ ` pair: either metadata for the active `diff --git` file
        //    (when it has no hunks yet) OR the start of a new non-git unified diff file.
        if line.starts_with("--- ") && i + 1 < total_lines && plain[i + 1].starts_with("+++ ") {
            let next_is_hunk =
                i + 2 < total_lines && parse_hunk_header(plain[i + 2].as_ref()).is_some();
            let counts_done = !in_hunk || (old_rem == 0 && new_rem == 0);
            if counts_done || next_is_hunk {
                let is_header_for_current_git_file = files
                    .last()
                    .is_some_and(|f| !in_hunk && f.hunks.is_empty() && saw_diff_git);
                if is_header_for_current_git_file {
                    if let Some(file) = files.last_mut() {
                        if let Some(st) = file_status_from_headers(line, plain[i + 1].as_ref()) {
                            file.status.get_or_insert(st);
                        }
                        if let Some(p) = parse_plus_minus_pair(line, plain[i + 1].as_ref())
                            && file.path.is_empty()
                        {
                            file.path = p;
                        }
                        file.end_line = line_no + 1;
                    }
                    i += 2;
                    continue;
                }
                if next_is_hunk {
                    in_hunk = false;
                    old_rem = 0;
                    new_rem = 0;
                    let path = parse_plus_minus_pair(line, plain[i + 1].as_ref())
                        .unwrap_or_else(|| "file".to_owned());
                    let status = file_status_from_headers(line, plain[i + 1].as_ref());
                    files.push(DiffFile {
                        path,
                        status,
                        start_line: line_no,
                        end_line: line_no + 1,
                        added: 0,
                        removed: 0,
                        hunks: Vec::new(),
                    });
                    i += 2;
                    continue;
                }
            }
        }

        // 6. Active file body / extended headers / hunk lines.
        if let Some(file) = files.last_mut() {
            if in_hunk {
                let is_hunk_body = line.is_empty() || line.starts_with([' ', '+', '-', '\\']);
                if is_hunk_body {
                    if let Some(hunk) = file.hunks.last_mut() {
                        hunk.end_line = line_no;
                        if line.starts_with('+') {
                            hunk.added += 1;
                            file.added += 1;
                            new_rem = new_rem.saturating_sub(1);
                        } else if line.starts_with('-') {
                            hunk.removed += 1;
                            file.removed += 1;
                            old_rem = old_rem.saturating_sub(1);
                        } else if line.starts_with(' ') || line.is_empty() {
                            old_rem = old_rem.saturating_sub(1);
                            new_rem = new_rem.saturating_sub(1);
                        }
                    }
                    file.end_line = line_no;
                    i += 1;
                    continue;
                }
                // Non-hunk line terminates the active hunk.
                in_hunk = false;
                old_rem = 0;
                new_rem = 0;
            } else if is_git_extended_header(line) {
                if line.starts_with("new file mode ") {
                    file.status = Some("new");
                } else if line.starts_with("deleted file mode ") {
                    file.status = Some("deleted");
                } else if let Some(from) = line.strip_prefix("rename from ") {
                    file.status = Some("renamed");
                    let from = unquote_git_path(from.trim());
                    if !from.is_empty() && !file.path.contains(" -> ") {
                        file.path = from;
                    }
                } else if let Some(to) = line.strip_prefix("rename to ") {
                    file.status = Some("renamed");
                    let to = unquote_git_path(to.trim());
                    if !to.is_empty() && !file.path.contains(" -> ") && file.path != to {
                        file.path = format!("{} -> {to}", file.path);
                    }
                } else if line.starts_with("Binary files ") || line == "GIT binary patch" {
                    file.status = Some("binary");
                }
                file.end_line = line_no;
                i += 1;
                continue;
            }
        } else {
            // Optional git commit / patch preamble before the first file.
            if is_commit_preamble_line(line) || (!preamble.is_empty() && preamble_lines < 24) {
                preamble_lines += 1;
                let trimmed = line.trim();
                if !trimmed.is_empty()
                    && preamble.len() < MAX_PREAMBLE_LINES
                    && (trimmed.starts_with("commit ")
                        || trimmed.starts_with("Author:")
                        || trimmed.starts_with("Date:")
                        || trimmed.starts_with("Subject:")
                        || (!preamble.is_empty() && !trimmed.starts_with("---")))
                {
                    preamble.push(truncate_str(trimmed, MAX_HUNK_HEADER_BYTES));
                }
            }
        }

        i += 1;
    }

    if files.is_empty() {
        return None;
    }
    let total_hunks: usize = files.iter().map(|f| f.hunks.len()).sum();
    if total_hunks == 0 && !(saw_diff_git && files.len() >= 2) {
        return None;
    }
    let total_added: usize = files.iter().map(|f| f.added).sum();
    let total_removed: usize = files.iter().map(|f| f.removed).sum();
    let covered_files: usize = files
        .iter()
        .map(|f| f.end_line.saturating_sub(f.start_line) + 1)
        .sum();
    let covered_lines = covered_files + preamble_lines.min(24);
    // Reject prose documents that only quote a small diff excerpt.
    if covered_lines * 100 < total_lines * 60 {
        return None;
    }

    Some(ParsedDiff {
        preamble,
        files,
        total_added,
        total_removed,
        total_hunks,
        saw_diff_git,
        covered_lines,
        total_lines,
    })
}

fn parse_diff_git_header(line: &str) -> Option<String> {
    if let Some(rest) = line.strip_prefix("diff --git ") {
        let (a_path, b_path) = split_two_git_paths(rest)?;
        let a_clean = a_path.strip_prefix("a/").unwrap_or(&a_path);
        let b_clean = b_path.strip_prefix("b/").unwrap_or(&b_path);
        return Some(if a_clean == b_clean || b_clean == "/dev/null" {
            a_clean.to_owned()
        } else {
            b_clean.to_owned()
        });
    }
    if let Some(rest) = line.strip_prefix("diff --cc ") {
        let p = unquote_git_path(rest.trim());
        return (!p.is_empty()).then_some(p);
    }
    if let Some(rest) = line.strip_prefix("diff --combined ") {
        let p = unquote_git_path(rest.trim());
        return (!p.is_empty()).then_some(p);
    }
    None
}

fn split_two_git_paths(rest: &str) -> Option<(String, String)> {
    let trimmed = rest.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Quoted first path: `"a/foo bar" "b/foo bar"` or `"a/foo bar" b/baz`.
    if let Some(after_open) = trimmed.strip_prefix('"') {
        let mut end = 0usize;
        let bytes = after_open.as_bytes();
        let mut escaped = false;
        while end < bytes.len() {
            if escaped {
                escaped = false;
            } else if bytes[end] == b'\\' {
                escaped = true;
            } else if bytes[end] == b'"' {
                break;
            }
            end += 1;
        }
        if end < bytes.len() {
            let first = unquote_git_path(&trimmed[..=end + 1]);
            let second_raw = trimmed[end + 2..].trim();
            if !second_raw.is_empty() {
                return Some((first, unquote_git_path(second_raw)));
            }
        }
    }
    // Standard unquoted `a/... b/...`: find `" b/"` boundary so spaces inside paths work too.
    if let Some(pos) = trimmed.find(" b/") {
        let a = trimmed[..pos].trim();
        let b = trimmed[pos + 1..].trim();
        if !a.is_empty() && !b.is_empty() {
            return Some((unquote_git_path(a), unquote_git_path(b)));
        }
    }
    let mut parts = trimmed.split_whitespace();
    let a = parts.next()?;
    let b = parts.next()?;
    Some((unquote_git_path(a), unquote_git_path(b)))
}

fn unquote_git_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.starts_with('"')
        && trimmed.ends_with('"')
        && trimmed.len() >= 2
        && let Ok(decoded) = serde_json::from_str::<String>(trimmed)
    {
        return decoded;
    }
    trimmed.to_owned()
}

fn parse_header_path(raw: &str, prefix: &str) -> Option<String> {
    let rest = raw.strip_prefix(prefix)?;
    // `diff -u` separates path and timestamp with `\t` (or two+ spaces).
    let path_part = rest.split('\t').next().unwrap_or(rest).trim();
    if path_part.is_empty() {
        return None;
    }
    Some(unquote_git_path(path_part))
}

fn parse_plus_minus_pair(minus_line: &str, plus_line: &str) -> Option<String> {
    let old = parse_header_path(minus_line, "--- ")?;
    let new = parse_header_path(plus_line, "+++ ")?;
    let pick = if new == "/dev/null" {
        old.strip_prefix("a/").unwrap_or(&old)
    } else {
        new.strip_prefix("b/").unwrap_or(&new)
    };
    (!pick.is_empty()).then(|| pick.to_owned())
}

fn file_status_from_headers(minus_line: &str, plus_line: &str) -> Option<&'static str> {
    let old = parse_header_path(minus_line, "--- ")?;
    let new = parse_header_path(plus_line, "+++ ")?;
    if old == "/dev/null" {
        Some("new")
    } else if new == "/dev/null" {
        Some("deleted")
    } else {
        None
    }
}

/// Parses `@@ -old_start[,old_count] +new_start[,new_count] @@...` or `@@@ ... @@@`.
/// Returns `(old_count, new_count)`.
fn parse_hunk_header(line: &str) -> Option<(usize, usize)> {
    if let Some(rest) = line.strip_prefix("@@ ") {
        let end = rest.find(" @@")?;
        let spec = &rest[..end];
        let mut parts = spec.split_whitespace();
        let old_spec = parts.next()?.strip_prefix('-')?;
        let new_spec = parts.next()?.strip_prefix('+')?;
        let old_count = parse_range_count(old_spec)?;
        let new_count = parse_range_count(new_spec)?;
        return Some((old_count, new_count));
    }
    if let Some(rest) = line.strip_prefix("@@@ ")
        && rest.contains(" @@@")
    {
        return Some((0, 0));
    }
    None
}

fn parse_range_count(spec: &str) -> Option<usize> {
    match spec.split_once(',') {
        Some((start, count)) => {
            if start.is_empty() || !start.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            count.parse::<usize>().ok()
        }
        None => {
            if spec.is_empty() || !spec.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            Some(1)
        }
    }
}

fn is_git_extended_header(line: &str) -> bool {
    [
        "old mode ",
        "new mode ",
        "deleted file mode ",
        "new file mode ",
        "copy from ",
        "copy to ",
        "rename from ",
        "rename to ",
        "similarity index ",
        "dissimilarity index ",
        "index ",
        "Binary files ",
        "GIT binary patch",
    ]
    .iter()
    .any(|prefix| line.starts_with(prefix))
}

fn is_commit_preamble_line(line: &str) -> bool {
    line.starts_with("commit ")
        || line.starts_with("From ")
        || line.starts_with("Author:")
        || line.starts_with("Date:")
}

fn truncate_str(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let cut = s.floor_char_boundary(max_bytes.saturating_sub(3));
    format!("{}…", &s[..cut])
}

fn format_file_line(file: &DiffFile) -> String {
    let span = format!("[L{}-L{}]", file.start_line, file.end_line);
    match file.status {
        Some("binary") => format!("{} (binary) {span}\n", file.path),
        Some(status) => format!(
            "{} ({status}, +{}/-{}) {span}\n",
            file.path, file.added, file.removed
        ),
        None => format!("{} (+{}/-{}) {span}\n", file.path, file.added, file.removed),
    }
}

fn format_hunk_line(hunk: &DiffHunk) -> String {
    format!(
        "  {} (+{}/-{}) [L{}-L{}]\n",
        hunk.header, hunk.added, hunk.removed, hunk.start_line, hunk.end_line
    )
}

fn render_diff(parsed: &ParsedDiff, budget: usize, direct_recall: bool) -> Option<String> {
    let _ = (
        parsed.saw_diff_git,
        parsed.covered_lines,
        parsed.total_lines,
    );
    let file_word = if parsed.files.len() == 1 {
        "file"
    } else {
        "files"
    };
    let hunk_word = if parsed.total_hunks == 1 {
        "hunk"
    } else {
        "hunks"
    };
    let hint = if direct_recall {
        " · recall lines with --from A --to B"
    } else {
        ""
    };
    let mut header = format!(
        "[diff: {} {file_word}, +{}/-{}, {} {hunk_word}{hint}]\n",
        parsed.files.len(),
        parsed.total_added,
        parsed.total_removed,
        parsed.total_hunks
    );
    for line in &parsed.preamble {
        if header.len() + line.len() + 1 < budget / 4 {
            header.push_str(line);
            header.push('\n');
        }
    }
    if header.len() >= budget {
        return None;
    }

    // 1. Full detail: every file + every hunk header with exact [LA-LB] spans.
    let file_lines: Vec<String> = parsed.files.iter().map(format_file_line).collect();
    let hunk_lines: Vec<Vec<String>> = parsed
        .files
        .iter()
        .map(|f| f.hunks.iter().map(format_hunk_line).collect())
        .collect();

    let full_len: usize = header.len()
        + file_lines.iter().map(String::len).sum::<usize>()
        + hunk_lines
            .iter()
            .flat_map(|hs| hs.iter().map(String::len))
            .sum::<usize>();
    if full_len <= budget {
        let mut out = String::with_capacity(full_len);
        out.push_str(&header);
        for (fl, hs) in file_lines.iter().zip(&hunk_lines) {
            out.push_str(fl);
            for h in hs {
                out.push_str(h);
            }
        }
        return Some(out);
    }

    // 2. All file summaries fit: allocate remaining budget to hunks round-robin across files.
    let files_only_len: usize = header.len() + file_lines.iter().map(String::len).sum::<usize>();
    if files_only_len <= budget {
        let mut shown_hunks: Vec<usize> = vec![0; parsed.files.len()];
        let mut used = files_only_len;
        // Reserve omission note length whenever a file still has hidden hunks.
        let omit_note = |file: &DiffFile, shown: usize| -> String {
            let rem = &file.hunks[shown..];
            if rem.is_empty() {
                return String::new();
            }
            let add: usize = rem.iter().map(|h| h.added).sum();
            let del: usize = rem.iter().map(|h| h.removed).sum();
            let first = rem.first().map_or(file.start_line, |h| h.start_line);
            let last = rem.last().map_or(file.end_line, |h| h.end_line);
            let hw = if rem.len() == 1 { "hunk" } else { "hunks" };
            format!(
                "  [… +{} more {hw} (+{add}/-{del}) [L{first}-L{last}]]\n",
                rem.len()
            )
        };
        let mut note_lens: Vec<usize> =
            parsed.files.iter().map(|f| omit_note(f, 0).len()).collect();
        let notes_total: usize = note_lens.iter().sum();

        // Only include per-file omission notes if they fit; otherwise keep pure file list + hunks.
        let use_notes = used + notes_total <= budget;
        if use_notes {
            used += notes_total;
        }

        let max_hunks = parsed
            .files
            .iter()
            .map(|f| f.hunks.len())
            .max()
            .unwrap_or(0);
        for round in 0..max_hunks {
            let mut progress = false;
            for (fi, file) in parsed.files.iter().enumerate() {
                let Some(hunk_line) = hunk_lines[fi].get(round) else {
                    continue;
                };
                let add_len = hunk_line.len();
                let new_note_len = if use_notes {
                    omit_note(file, round + 1).len()
                } else {
                    0
                };
                let old_note_len = if use_notes { note_lens[fi] } else { 0 };
                let delta = add_len as isize + new_note_len as isize - old_note_len as isize;
                let candidate = (used as isize + delta) as usize;
                if candidate <= budget {
                    used = candidate;
                    shown_hunks[fi] = round + 1;
                    if use_notes {
                        note_lens[fi] = new_note_len;
                    }
                    progress = true;
                }
            }
            if !progress {
                break;
            }
        }

        let mut out = String::with_capacity(used);
        out.push_str(&header);
        for (fi, file) in parsed.files.iter().enumerate() {
            out.push_str(&file_lines[fi]);
            for h in &hunk_lines[fi][..shown_hunks[fi]] {
                out.push_str(h);
            }
            if use_notes && shown_hunks[fi] < file.hunks.len() {
                out.push_str(&omit_note(file, shown_hunks[fi]));
            }
        }
        return (out.len() <= budget).then_some(out);
    }

    // 3. Even file summary lines exceed `budget`: show head + tail file summaries.
    const OMIT_RESERVE: usize = 96;
    if budget <= header.len() + OMIT_RESERVE + 32 {
        return None;
    }
    let usable = budget - header.len() - OMIT_RESERVE;
    let head_budget = usable * 2 / 3;
    let tail_budget = usable - head_budget;

    let mut head_end = 0usize;
    let mut head_bytes = 0usize;
    for fl in &file_lines {
        if head_bytes + fl.len() > head_budget {
            break;
        }
        head_bytes += fl.len();
        head_end += 1;
    }
    let mut tail_start = file_lines.len();
    let mut tail_bytes = 0usize;
    for idx in (head_end..file_lines.len()).rev() {
        if tail_bytes + file_lines[idx].len() > tail_budget {
            break;
        }
        tail_bytes += file_lines[idx].len();
        tail_start = idx;
    }
    if head_end == 0 || tail_start <= head_end {
        return None;
    }
    let omitted = &parsed.files[head_end..tail_start];
    let om_add: usize = omitted.iter().map(|f| f.added).sum();
    let om_del: usize = omitted.iter().map(|f| f.removed).sum();
    let om_first = omitted.first()?.start_line;
    let om_last = omitted.last()?.end_line;
    let mut out = String::with_capacity(budget);
    out.push_str(&header);
    for fl in &file_lines[..head_end] {
        out.push_str(fl);
    }
    let _ = writeln!(
        out,
        "[… +{} more files (+{om_add}/-{om_del}) [L{om_first}-L{om_last}] …]",
        omitted.len()
    );
    for fl in &file_lines[tail_start..] {
        out.push_str(fl);
    }
    (out.len() <= budget).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_git_diff() -> String {
        let mut out = String::new();
        for f in 0..4 {
            out.push_str(&format!("diff --git a/src/mod_{f}.rs b/src/mod_{f}.rs\n"));
            out.push_str("index 1111111..2222222 100644\n");
            out.push_str(&format!("--- a/src/mod_{f}.rs\n"));
            out.push_str(&format!("+++ b/src/mod_{f}.rs\n"));
            for h in 0..3 {
                let base = 10 + h * 50;
                out.push_str(&format!(
                    "@@ -{base},12 +{base},18 @@ pub fn handler_{f}_{h}() {{\n"
                ));
                out.push_str("     let context_before = true;\n");
                for k in 0..6 {
                    out.push_str(&format!("-    old_call_{f}_{h}_{k}();\n"));
                }
                for k in 0..12 {
                    out.push_str(&format!("+    new_call_{f}_{h}_{k}(arg_value);\n"));
                }
                out.push_str("     let context_after = true;\n");
            }
        }
        out
    }

    #[test]
    fn compacts_git_diff_with_exact_1_based_hunk_spans() {
        let diff = sample_git_diff();
        assert!(diff.len() > 8_000);
        let compacted = compact_unified_diff(&diff, 3800, true).expect("should compact git diff");
        assert!(compacted.len() <= 3800);
        assert!(
            compacted.contains(
                "[diff: 4 files, +144/-72, 12 hunks · recall lines with --from A --to B]"
            )
        );
        assert!(compacted.contains("src/mod_0.rs (+36/-18)"));
        assert!(compacted.contains("@@ -10,12 +10,18 @@ pub fn handler_0_0() { (+12/-6)"));

        // Verify every [LA-LB] span on hunk lines slices the exact @@ hunk in `diff`.
        let lines: Vec<&str> = diff.split_inclusive('\n').collect();
        let mut checked = 0usize;
        for summary_line in compacted.lines() {
            if !summary_line.starts_with("  @@ ") {
                continue;
            }
            let span = summary_line
                .rsplit_once("[L")
                .and_then(|(_, rest)| rest.strip_suffix(']'))
                .expect("hunk span");
            let (from, to) = span.split_once("-L").expect("from-to");
            let from: usize = from.parse().unwrap();
            let to: usize = to.parse().unwrap();
            assert!(
                lines[from - 1].starts_with("@@ "),
                "line {from}: {:?}",
                lines[from - 1]
            );
            assert!(
                lines[to - 1].contains("context_after"),
                "line {to}: {:?}",
                lines[to - 1]
            );
            checked += 1;
        }
        assert_eq!(checked, 12);
    }

    #[test]
    fn compacts_standard_non_git_unified_diff_and_ignores_markdown_triple_dash_in_hunk() {
        let mut diff = String::new();
        diff.push_str("--- docs/guide.md\t2026-11-25 10:00:00\n");
        diff.push_str("+++ docs/guide.md\t2026-11-25 10:05:00\n");
        diff.push_str("@@ -1,4 +1,45 @@\n");
        diff.push_str(" title: Guide\n");
        diff.push_str("----\n"); // removing `---` inside a hunk!
        diff.push_str("++++\n"); // adding `+++` inside a hunk!
        diff.push_str("-old intro\n");
        for i in 0..42 {
            diff.push_str(&format!(
                "+new paragraph line {i:02} with extended documentation text\n"
            ));
        }
        diff.push_str(" end\n");

        let compacted = compact_unified_diff(&diff, 600, true).expect("should compact diff -u");
        assert!(compacted.contains("[diff: 1 file, +43/-2, 1 hunk"));
        assert!(compacted.contains("docs/guide.md (+43/-2) [L1-L50]"));
        assert!(compacted.contains("@@ -1,4 +1,45 @@ (+43/-2) [L3-L50]"));
    }

    #[test]
    fn fails_closed_on_prose_mentioning_diff_snippet() {
        let mut prose = String::new();
        for i in 0..100 {
            prose.push_str(&format!(
                "Paragraph line {i}: ordinary documentation text.\n"
            ));
        }
        prose.push_str("diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1,1 +1,1 @@\n-a\n+b\n");
        assert!(compact_unified_diff(&prose, 1000, true).is_none());
    }
}
