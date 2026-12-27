//! The generic compaction floor every ordinary preview gets: carriage-return
//! progress frames collapse to their final state, long base64 and hex runs keep
//! their ends and a length, and consecutive repeated lines fold into a count.
//!
//! It changes only what is displayed. Each elision says what was cut, and is used
//! only where it is shorter than the text it replaces. Lines that look like a
//! failure, warning or assertion, the lines that explain a failure as the
//! `[diagnostics]` scan reads them, such as a panic's message or a traceback's
//! frames, pytest's `E` lines, and lines inside a patch hunk, also a combined or
//! coloured one, are never changed, folded or dropped.
use std::borrow::Cow;

/// A hex run longer than a SHA-512 digest.
const HEX_RUN: usize = 160;
/// A base64 run, long enough that paths and identifiers do not reach it.
const BASE64_RUN: usize = 200;
/// Characters kept at each end of an elided run.
const KEEP: usize = 12;

/// Whether a line (ANSI-stripped, without line break) must reach the agent unchanged.
fn kept(line: &str) -> bool {
    let trimmed = line.trim_start();
    justless_shell::filters::diagnostic(trimmed)
        || crate::stacktrace::is_summary_line(trimmed)
        || [
            "Traceback",
            "thread '",
            "left:",
            "right:",
            "Caused by:",
            "Suppressed:",
            "During handling of the above exception",
            "The above exception was the direct cause",
            "--->",
            "[cause]:",
            "+ Exception Group Traceback",
            "ExceptionGroup:",
            "BaseExceptionGroup:",
            "+-+---",
            "+----------------",
            "::error",
            "::warning",
            "##[error]",
            "##[warning]",
        ]
        .iter()
        .any(|prefix| trimmed.starts_with(prefix))
        || is_gha_diagnostic_line(trimmed)
        || is_python_exception_group_header(trimmed)
        || has_explicit_critical(trimmed)
        // pytest explains a failed assertion on lines that start with `E`.
        || line == "E"
        || line.starts_with("E ")
}

fn is_gha_diagnostic_line(trimmed: &str) -> bool {
    let body = if trimmed.len() >= 22
        && trimmed.as_bytes()[0].is_ascii_digit()
        && trimmed.as_bytes()[4] == b'-'
        && trimmed.as_bytes()[7] == b'-'
        && trimmed.as_bytes()[10] == b'T'
        && let Some((_, rest)) = trimmed.split_once(' ')
    {
        rest.trim_start()
    } else {
        trimmed
    };
    body.starts_with("::error")
        || body.starts_with("::warning")
        || body.starts_with("##[error]")
        || body.starts_with("##[warning]")
}

fn is_python_exception_group_header(trimmed: &str) -> bool {
    let after_bar = trimmed
        .strip_prefix("+|")
        .or_else(|| trimmed.strip_prefix('|'))
        .map(str::trim_start);
    let Some(rest) = after_bar else {
        return false;
    };
    rest.starts_with("Traceback")
        || rest.starts_with("Exception Group Traceback")
        || rest.starts_with("ExceptionGroup:")
        || rest.starts_with("BaseExceptionGroup:")
        || rest.starts_with("+-+---")
        || rest.starts_with("+---")
}

fn has_explicit_critical(trimmed: &str) -> bool {
    if let Some(after) = trimmed.strip_prefix("CRITICAL") {
        return after.is_empty() || after.starts_with([':', ' ', '\t', ']']);
    }
    trimmed.contains("[CRITICAL]")
        || trimmed.contains(" CRITICAL:")
        || trimmed.contains(" CRITICAL ")
}

/// Whether `line`, without its line break and colours, is inside a patch hunk, given
/// whether the line before it was: a `@@ ` hunk header, a combined diff's `@@@`
/// one, and the context, added, removed and no-newline lines after it.
pub fn in_hunk(before: bool, line: &str) -> bool {
    line.starts_with("@@ ")
        || line.starts_with("@@@")
        || before && (line.is_empty() || line.starts_with([' ', '+', '-', '\\']))
}

/// One line, without its line break, with progress frames collapsed and long
/// encoded runs elided.
pub fn line(text: &str) -> Cow<'_, str> {
    let plain = if text.contains('\x1b') {
        justless_core::text::ANSI.replace_all(text, "")
    } else {
        Cow::Borrowed(text)
    };
    if kept(plain.trim_end_matches('\r')) {
        return Cow::Borrowed(text);
    }
    let mut out = Cow::Borrowed(text);
    let body = text.strip_suffix('\r').unwrap_or(text);
    if body.contains('\r') {
        let mut count = 0usize;
        let mut last = "";
        let mut last_non_empty = None;
        for frame in body.split('\r') {
            count += 1;
            last = frame;
            if !frame.trim().is_empty() {
                last_non_empty = Some(frame);
            }
        }
        let shown = last_non_empty.unwrap_or(last);
        let collapsed = format!("{shown} [{} earlier progress frame(s) cut]", count - 1);
        if collapsed.len() < body.len() {
            out = Cow::Owned(collapsed);
        }
    }
    match elide(&out) {
        Some(elided) => Cow::Owned(elided),
        None => out,
    }
}

fn encoded(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'=' | b'_' | b'-')
}

/// The text with each long base64 or hex run cut to its ends and a length.
fn elide(text: &str) -> Option<String> {
    if text.len() < HEX_RUN {
        return None;
    }
    let bytes = text.as_bytes();
    let mut out = String::new();
    let (mut copied, mut at) = (0, 0);
    while at < bytes.len() {
        if !encoded(bytes[at]) {
            at += 1;
            continue;
        }
        let start = at;
        while at < bytes.len() && encoded(bytes[at]) {
            at += 1;
        }
        if at - start < HEX_RUN {
            continue;
        }
        let run = &text[start..at];
        let Some(kind) = kind(run) else {
            continue;
        };
        let cut = run.len() - 2 * KEEP;
        let marker = format!("[… {cut} {kind} characters cut …]");
        if marker.len() >= cut {
            continue;
        }
        out.push_str(&text[copied..start + KEEP]);
        out.push_str(&marker);
        copied = at - KEEP;
    }
    (copied > 0).then(|| {
        out.push_str(&text[copied..]);
        out
    })
}

fn kind(run: &str) -> Option<&'static str> {
    let length = run.len();
    let mut seen = 0u128;
    let mut all_hex = true;
    let (mut upper, mut lower, mut digit, mut slash, mut dash_under) = (0usize, 0, 0, 0, 0);
    for b in run.bytes() {
        seen |= 1u128 << (b & 0x7f);
        all_hex &= b.is_ascii_hexdigit();
        upper += usize::from(b.is_ascii_uppercase());
        lower += usize::from(b.is_ascii_lowercase());
        digit += usize::from(b.is_ascii_digit());
        slash += usize::from(b == b'/');
        dash_under += usize::from(b == b'-' || b == b'_');
    }
    // A hex dump uses most digits; a run of one padding character is no data.
    if length >= HEX_RUN && seen.count_ones() >= 10 && all_hex {
        return Some("hex");
    }
    // Encoded data mixes cases and digits throughout; paths and identifiers do not.
    (length >= BASE64_RUN
        && upper * 10 >= length
        && lower * 10 >= length
        && digit * 30 >= length
        && slash * 16 <= length
        && dash_under * 16 <= length)
        .then_some("base64")
}

/// Whether `words` print a file's content, as `git show REV:PATH` and `git cat-file`
/// do. Such output shown whole stays byte for byte.
pub fn prints_file(words: &[&str]) -> bool {
    let effective = justless_shell::wrappers::effective_words(words);
    let owned_refs: Vec<&str>;
    let shell_owned: Vec<String>;
    let words: &[&str] = match &effective {
        Some(justless_shell::wrappers::EffectiveWords::Borrowed(slice)) => slice,
        Some(justless_shell::wrappers::EffectiveWords::Owned(vec)) => {
            owned_refs = vec.iter().map(String::as_str).collect();
            &owned_refs
        }
        None => {
            // Fall back to strict quote-aware splitting for `[sh|bash|zsh|dash, -c, "..."]`
            // when quoted filenames contain shell metacharacters like `(` or `)`.
            if let Some(parsed) = unwrap_quoted_shell_c(words) {
                shell_owned = parsed;
                owned_refs = shell_owned.iter().map(String::as_str).collect();
                &owned_refs
            } else {
                words
            }
        }
    };

    // Strip any leading `KEY=VAL` environment assignments if `effective_words` fell back.
    let mut idx = 0;
    while idx < words.len() && is_env_assignment(words[idx]) {
        idx += 1;
    }
    let words = &words[idx..];
    let Some((&program, rest)) = words.split_first() else {
        return false;
    };
    if !is_git_program(strip_matching_quotes(program)) {
        return false;
    }

    // Skip any remaining git global flags (`-C dir`, `-c k=v`, `-cfoo=bar`,
    // `--no-advice`, `--attr-source=...`, etc.) before the git subcommand.
    let rest = skip_git_global_flags(rest);
    let Some((&sub_raw, tail)) = rest.split_first() else {
        return false;
    };
    let sub = strip_matching_quotes(sub_raw);

    match sub {
        "show" => {
            let mut end_of_options = false;
            let mut iter = tail.iter().copied();
            while let Some(raw_arg) = iter.next() {
                let arg = strip_matching_quotes(raw_arg);
                if arg == "--" {
                    break;
                }
                if !end_of_options {
                    if arg == "--end-of-options" {
                        end_of_options = true;
                        continue;
                    }
                    if matches!(
                        arg,
                        "-S" | "-G"
                            | "-L"
                            | "-n"
                            | "-U"
                            | "-O"
                            | "-X"
                            | "--max-count"
                            | "--skip"
                            | "--since"
                            | "--since-as-filter"
                            | "--after"
                            | "--until"
                            | "--before"
                            | "--author"
                            | "--committer"
                            | "--grep"
                            | "--format"
                            | "--pretty"
                            | "--date"
                            | "--encoding"
                            | "--output"
                            | "--unified"
                            | "--inter-hunk-context"
                            | "--word-diff-regex"
                            | "--strategy-option"
                    ) {
                        iter.next();
                        continue;
                    }
                    if arg.starts_with('-') {
                        continue;
                    }
                }
                if git_show_object_is_path(arg) {
                    return true;
                }
            }
            false
        }
        "cat-file" => true,
        _ => false,
    }
}

fn is_git_program(program: &str) -> bool {
    let base = program.rsplit(['/', '\\']).next().unwrap_or(program);
    base.eq_ignore_ascii_case("git") || base.eq_ignore_ascii_case("git.exe")
}

fn is_env_assignment(word: &str) -> bool {
    let Some((key, _)) = word.split_once('=') else {
        return false;
    };
    !key.is_empty()
        && key.as_bytes()[0].is_ascii_alphabetic()
        && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn strip_matching_quotes(s: &str) -> &str {
    let bytes = s.as_bytes();
    if bytes.len() >= 2 {
        if bytes[0] == b'\'' && bytes[bytes.len() - 1] == b'\'' {
            return &s[1..bytes.len() - 1];
        }
        if bytes[0] == b'"'
            && bytes[bytes.len() - 1] == b'"'
            && !s[..bytes.len() - 1].ends_with('\\')
        {
            return &s[1..bytes.len() - 1];
        }
    }
    s
}

fn skip_git_global_flags<'a>(mut rest: &'a [&'a str]) -> &'a [&'a str] {
    while let Some((&raw, tail)) = rest.split_first() {
        let word = strip_matching_quotes(raw);
        if matches!(
            word,
            "-C" | "-c"
                | "--git-dir"
                | "--work-tree"
                | "--namespace"
                | "--exec-path"
                | "--config-env"
                | "--super-prefix"
                | "--attr-source"
        ) {
            if tail.is_empty() {
                return &[];
            }
            rest = &tail[1..];
        } else if word.starts_with('-') {
            rest = tail;
        } else {
            break;
        }
    }
    rest
}

fn unwrap_quoted_shell_c(words: &[&str]) -> Option<Vec<String>> {
    let (&prog, rest) = words.split_first()?;
    let base = prog.rsplit(['/', '\\']).next().unwrap_or(prog);
    if !matches!(base, "sh" | "bash" | "zsh" | "dash") {
        return None;
    }
    let mut i = 0;
    let mut found_c = false;
    while i < rest.len() {
        let w = rest[i];
        if w == "-c" || (w.starts_with('-') && !w.starts_with("--") && w[1..].contains('c')) {
            found_c = true;
            i += 1;
            break;
        }
        if w.starts_with("--") || !w.starts_with('-') {
            return None;
        }
        i += 1;
    }
    if !found_c || rest.len() != i + 1 {
        return None;
    }
    split_simple_shell_command(rest[i])
}

/// Strictly split a single POSIX shell command (no unquoted pipelines, lists,
/// redirects, or command substitutions), preserving metacharacters inside
/// single or double quotes (such as `'HEAD:docs/spec (1).md'`).
fn split_simple_shell_command(cmd: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut has_token = false;
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = cmd.chars().peekable();

    while let Some(ch) = chars.next() {
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                cur.push(ch);
            }
            continue;
        }
        if in_double {
            match ch {
                '"' => in_double = false,
                '\\' => {
                    let next = chars.next()?;
                    if matches!(next, '"' | '\\' | '$' | '`') {
                        cur.push(next);
                    } else {
                        cur.push('\\');
                        cur.push(next);
                    }
                }
                '$' | '`' => return None,
                _ => cur.push(ch),
            }
            continue;
        }
        match ch {
            '\'' => {
                in_single = true;
                has_token = true;
            }
            '"' => {
                in_double = true;
                has_token = true;
            }
            '\\' => {
                let next = chars.next()?;
                cur.push(next);
                has_token = true;
            }
            ' ' | '\t' => {
                if has_token {
                    out.push(std::mem::take(&mut cur));
                    has_token = false;
                }
            }
            ';' | '|' | '&' | '>' | '<' | '(' | ')' | '\n' | '\r' | '`' | '$' => return None,
            _ => {
                cur.push(ch);
                has_token = true;
            }
        }
    }
    if in_single || in_double {
        return None;
    }
    if has_token {
        out.push(cur);
    }
    (!out.is_empty()).then_some(out)
}

/// Whether a `git show` positional object spec names a blob/tree path (`REV:PATH`,
/// `:PATH`, `:0:PATH`) rather than a commit search (`:/msg`), bare `:`, or a reflog
/// timestamp (`HEAD@{2026-01-01 12:00:00}`).
fn git_show_object_is_path(arg: &str) -> bool {
    if arg.len() <= 1 || arg.starts_with(":/") {
        return false;
    }
    let mut depth = 0usize;
    let bytes = arg.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'{' && i > 0 && matches!(bytes[i - 1], b'@' | b'^') {
            depth += 1;
        } else if bytes[i] == b'}' && depth > 0 {
            depth -= 1;
        } else if bytes[i] == b':' && depth == 0 {
            return true;
        }
        i += 1;
    }
    false
}

/// A line the floor shows, with its line break, and whether it is the
/// `[last line repeated N more time(s)]` marker that counts the line before it.
pub type Shown = (String, bool);

/// Applies the floor to a stream line by line, folding repeated lines (including
/// consecutive lines that differ only by a leading timestamp).
#[derive(Default)]
pub struct Floor {
    patch: bool,
    /// The last line shown and how many identical lines followed it.
    last: Option<String>,
    repeats: usize,
    last_repeat_had_nl: bool,
    /// Timestamp-stripped key of `last` when `last` carried a leading timestamp,
    /// plus any consecutive lines that matched after stripping their timestamp.
    last_ts_key: Option<String>,
    ts_repeats: usize,
    ts_bytes: usize,
    ts_buffered: Vec<String>,
}

impl Floor {
    /// The lines to show for one line of the stream, which keeps its line break:
    /// none while it repeats the line before. A `marked` line belongs to a failure
    /// block and is shown as it is.
    pub fn push(&mut self, text: &str, marked: bool, out: &mut Vec<Shown>) {
        let line = text.strip_suffix('\n').unwrap_or(text);
        // Colours, as `git diff --color` prints them, do not hide a hunk.
        let plain = if line.contains('\x1b') {
            justless_core::text::ANSI.replace_all(line, "")
        } else {
            Cow::Borrowed(line)
        };
        let plain = plain.trim_end_matches('\r');
        self.patch = in_hunk(self.patch, plain);
        let keep = marked || self.patch || kept(plain);
        let shown = if keep {
            Cow::Borrowed(line)
        } else {
            self::line(line)
        };
        let newline = if text.ends_with('\n') { "\n" } else { "" };
        if !keep && self.ts_repeats == 0 && self.last.as_deref() == Some(shown.as_ref()) {
            self.repeats += 1;
            self.last_repeat_had_nl = !newline.is_empty();
            return;
        }
        let ts_key = if !keep {
            let trimmed = plain.trim();
            let key = justless_shell::filters::log_dedup_key(trimmed);
            (key != trimmed && !key.is_empty()).then_some(key)
        } else {
            None
        };
        if !keep
            && let Some(key) = ts_key
            && self.last_ts_key.as_deref() == Some(key)
        {
            if self.repeats > 0 {
                let exact = std::mem::take(&mut self.repeats);
                let prev = self.last.as_deref().unwrap_or("");
                self.ts_repeats += exact;
                self.ts_bytes += exact * (prev.len() + 1);
                if self.ts_bytes <= 96 {
                    self.ts_buffered
                        .extend(std::iter::repeat_n(format!("{prev}\n"), exact));
                } else {
                    self.ts_buffered.clear();
                }
            }
            self.ts_repeats += 1;
            self.ts_bytes += shown.len() + newline.len();
            self.last_repeat_had_nl = !newline.is_empty();
            if self.ts_bytes <= 96 {
                let mut entry = String::with_capacity(shown.len() + newline.len());
                entry.push_str(&shown);
                entry.push_str(newline);
                self.ts_buffered.push(entry);
            } else {
                self.ts_buffered.clear();
            }
            return;
        }
        let ts_key = ts_key.map(str::to_owned);
        self.flush(out);
        let mut entry = String::with_capacity(shown.len() + newline.len());
        entry.push_str(&shown);
        entry.push_str(newline);
        out.push((entry, false));
        self.last = (!keep).then(|| shown.into_owned());
        self.last_ts_key = ts_key;
    }

    /// Show what folding still holds back, as at the end of the stream.
    pub fn flush(&mut self, out: &mut Vec<Shown>) {
        let repeats = std::mem::take(&mut self.repeats);
        let ts_repeats = std::mem::take(&mut self.ts_repeats);
        let ts_bytes = std::mem::take(&mut self.ts_bytes);
        let ts_buffered = std::mem::take(&mut self.ts_buffered);
        self.last_ts_key = None;
        let Some(last) = self.last.take() else {
            return;
        };
        if ts_repeats > 0 {
            let trailing_nl = self.last_repeat_had_nl;
            self.last_repeat_had_nl = false;
            let nl = if trailing_nl { "\n" } else { "" };
            let marker = format!(
                "[similar line repeated {ts_repeats} more time(s) with different timestamps]{nl}"
            );
            if marker.len() < ts_bytes {
                out.push((marker, true));
            } else {
                out.extend(ts_buffered.into_iter().map(|line| (line, false)));
            }
            return;
        }
        if repeats == 0 {
            return;
        }
        let trailing_nl = self.last_repeat_had_nl;
        self.last_repeat_had_nl = false;
        let orig_bytes = repeats * (last.len() + 1) - usize::from(!trailing_nl);
        let nl = if trailing_nl { "\n" } else { "" };
        let marker = format!("[last line repeated {repeats} more time(s)]{nl}");
        if marker.len() < orig_bytes {
            out.push((marker, true));
        } else if trailing_nl {
            out.extend(std::iter::repeat_n((format!("{last}\n"), false), repeats));
        } else {
            if repeats > 1 {
                out.extend(std::iter::repeat_n(
                    (format!("{last}\n"), false),
                    repeats - 1,
                ));
            }
            out.push((last, false));
        }
    }
}

/// The floor applied to a whole text, when it changed anything. `failure_lines`
/// marks lines belonging to failure blocks so the floor leaves them whole.
pub fn compact_with(
    text: &str,
    workspace_root: Option<&std::path::Path>,
    stream: Option<&str>,
    mut failure_lines: impl FnMut(&str) -> Vec<bool>,
) -> Option<String> {
    let stacked = crate::stacktrace::collapse(text, workspace_root, stream);
    let source = stacked.as_deref().unwrap_or(text);
    let marks = failure_lines(source);
    let mut floor = Floor::default();
    let mut lines = Vec::new();
    for (line, marked) in source.split_inclusive('\n').zip(marks) {
        floor.push(line, marked, &mut lines);
    }
    floor.flush(&mut lines);
    let total_len: usize = lines.iter().map(|(line, _)| line.len()).sum();
    if total_len >= text.len() {
        return None;
    }
    let mut out = String::with_capacity(total_len);
    for (line, _) in lines {
        out.push_str(&line);
    }
    (out != text).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_reads_are_recognized() {
        for (words, expected) in [
            (&["git", "show", "HEAD:data.json"][..], true),
            (&["git", "show", ":0:Cargo.toml"][..], true),
            (&["git", "cat-file", "-p", "HEAD:x"][..], true),
            (
                &["/usr/bin/git", "--no-pager", "show", "HEAD:src/lib.rs"][..],
                true,
            ),
            (&["git", "show", "HEAD"][..], false),
            (&["git", "show", "--format=%h:%s"][..], false),
            (&["git", "show", "-S", "foo:bar", "HEAD"][..], false),
            (&["git", "show", "-G", "err:.*", "HEAD"][..], false),
            (
                &["git", "show", "--since", "2026-01-01T12:00:00", "HEAD"][..],
                false,
            ),
            (&["git", "show", "HEAD@{2026-01-01 12:00:00}"][..], false),
            (&["git", "show", ":/fix-bug"][..], false),
            (&["git", "show", "HEAD", "--", "foo:bar.txt"][..], false),
            (&["lazygit", "show", "HEAD:data.json"][..], false),
            // Hardened global git flags, Windows git.exe, quoted args, `--`, `--end-of-options`, and shell `-c`.
            (&["git", "-cfoo=bar", "show", "HEAD:data.json"][..], true),
            (&["git", "--no-advice", "show", "HEAD:src/lib.rs"][..], true),
            (
                &["git", "--attr-source=HEAD", "cat-file", "-p", "HEAD:x"][..],
                true,
            ),
            (
                &[
                    r"C:\Program Files\Git\cmd\git.exe",
                    "show",
                    "HEAD:Cargo.toml",
                ][..],
                true,
            ),
            (&["git", "show", "'HEAD:src/with spaces.rs'"][..], true),
            (&["git", "show", "\"HEAD:src/lib.rs\""][..], true),
            (&["git", "show", "\"--format=%h:%s\"", "HEAD"][..], false),
            (&["git", "show", "':/fix-bug'"][..], false),
            (&["git", "show", "'--'", "foo:bar.txt"][..], false),
            (&["git", "show", "--", "HEAD:data.json"][..], false),
            (&["git", "show", "HEAD:data.json", "--"][..], true),
            (
                &["git", "show", "--end-of-options", "-weird-branch:file.txt"][..],
                true,
            ),
            (
                &["git", "show", "--end-of-options", "HEAD", "--", "a:b.txt"][..],
                false,
            ),
            (&["git", "show", "-O", "foo:bar", "HEAD"][..], false),
            (
                &[
                    "git",
                    "show",
                    "--since-as-filter",
                    "2026-01-01T12:00:00",
                    "HEAD",
                ][..],
                false,
            ),
            (&["git", "show", "HEAD^{/foo:bar}"][..], false),
            (&["git", "show", "HEAD^{/foo:bar}:src/lib.rs"][..], true),
            (&["git", "show", ":"][..], false),
            (
                &["bash", "-c", "git show 'HEAD:docs/spec (1).md'"][..],
                true,
            ),
            (&["sh", "-c", "git cat-file -p 'HEAD:a (1).txt'"][..], true),
            (
                &["bash", "-c", "git show HEAD:a.txt && echo done"][..],
                false,
            ),
        ] {
            assert_eq!(prints_file(words), expected, "{words:?}");
        }
    }

    #[test]
    fn floor_guards_preserve_ansi_kept_chained_exceptions_and_no_trailing_nl() {
        // 1. ANSI-colored failure / Traceback / pytest `E ` / chained cause lines are never altered!
        let long_hex = "a1b2c3d4e5f60718293a4b5c6d7e8f90".repeat(8);
        let colored_tb = format!("\x1b[31mTraceback (most recent call last): {long_hex}\x1b[0m");
        assert_eq!(line(&colored_tb), colored_tb);
        let colored_e = format!("\x1b[31mE   assert token == '{long_hex}'\x1b[0m");
        assert_eq!(line(&colored_e), colored_e);
        let caused = format!("Caused by: com.acme.CustomProblem: {long_hex}");
        assert_eq!(line(&caused), caused);
        let crit = format!("CRITICAL: worker crashed dump={long_hex}");
        assert_eq!(line(&crit), crit);
        // Normal routine line with long hex IS still elided!
        let routine = format!("payload: {long_hex}");
        assert!(line(&routine).contains("hex characters cut"));

        // 2. Final repeated line without trailing `\n` must not gain a synthetic newline.
        let mut floor = Floor::default();
        let mut out = Vec::new();
        floor.push("ok\n", false, &mut out);
        floor.push("ok", false, &mut out);
        floor.flush(&mut out);
        let joined: String = out.into_iter().map(|(s, _)| s).collect();
        assert_eq!(joined, "ok\nok");

        // 3. Timestamp-repeated lines without trailing `\n` must not gain a synthetic `\n`.
        let mut ts_floor = Floor::default();
        let mut ts_out = Vec::new();
        for sec in 0..8 {
            let nl = if sec == 7 { "" } else { "\n" };
            ts_floor.push(
                &format!("2026-12-27T10:00:{sec:02}Z polling queue worker-1{nl}"),
                false,
                &mut ts_out,
            );
        }
        ts_floor.flush(&mut ts_out);
        let ts_joined: String = ts_out.into_iter().map(|(s, _)| s).collect();
        assert!(
            ts_joined.contains("[similar line repeated 7 more time(s) with different timestamps]"),
            "{ts_joined}"
        );
        assert!(
            !ts_joined.ends_with('\n'),
            "must not add synthetic trailing newline:\n{ts_joined:?}"
        );

        // 4. UTF-8 BOM + Rust anyhow cause chain through `compact_with` keeps every cause item
        //    and folds repetitive std/tokio backtrace frames.
        let anyhow_err = concat!(
            "\u{feff}Error: failed to load billing config\r\n\r\n",
            "Caused by:\r\n",
            "    0: std::io::Error: permission denied\r\n",
            "    1: tokio::time::error::Elapsed: deadline elapsed\r\n",
            "    2: core::num::ParseIntError: invalid digit\r\n\r\n",
            "Stack backtrace:\r\n",
            "   0: anyhow::error::<impl anyhow::Error>::msg\r\n",
            "             at /home/dev/.cargo/registry/src/idx/anyhow-1.0.86/src/backtrace.rs:27:14\r\n",
            "   1: std::backtrace::Backtrace::capture\r\n",
            "             at /rustc/abc/library/std/src/backtrace.rs:296:9\r\n",
            "   2: core::ops::function::FnOnce::call_once\r\n",
            "             at /rustc/abc/library/core/src/ops/function.rs:250:5\r\n",
            "   3: std::rt::lang_start_internal\r\n",
            "             at /rustc/abc/library/std/src/rt.rs:141:20\r\n",
            "   4: billing::config::load\r\n",
            "             at src/config.rs:42:9\r\n",
        );
        let compacted = compact_with(anyhow_err, None, Some("stderr"), |s| {
            vec![false; s.split_inclusive('\n').count()]
        })
        .expect("anyhow backtrace should compact through floor");
        assert!(
            compacted.contains("0: std::io::Error: permission denied"),
            "{compacted}"
        );
        assert!(
            compacted.contains("1: tokio::time::error::Elapsed"),
            "{compacted}"
        );
        assert!(
            compacted.contains("2: core::num::ParseIntError"),
            "{compacted}"
        );
        assert!(
            compacted.contains("4: billing::config::load"),
            "{compacted}"
        );
        assert!(
            compacted.contains("runtime/dependency frames"),
            "{compacted}"
        );

        // 5. GitHub Actions `::error`/`::warning` (including timestamped) and Python 3.11+
        //    `ExceptionGroup` headers are never altered by the generic floor.
        let gha_err = format!(
            "2026-12-27T12:00:01.1234567Z ::error file=src/lib.rs,line=10::digest={long_hex}"
        );
        assert_eq!(line(&gha_err), gha_err);
        let gha_warn = format!("::warning::token={long_hex}");
        assert_eq!(line(&gha_warn), gha_warn);
        let eg_hdr = format!("  | ExceptionGroup: boom {long_hex}");
        assert_eq!(line(&eg_hdr), eg_hdr);
    }
}
