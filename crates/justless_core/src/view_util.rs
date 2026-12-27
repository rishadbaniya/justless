//! Shared zero-allocation primitives used across Justless output compactors.

use std::borrow::Cow;
use std::fmt;
use std::sync::LazyLock;

use regex::Regex;

use crate::text::Stream;
pub use crate::text::short_slice;

/// Strip ANSI CSI, OSC (including OSC 8 hyperlinks with BEL, 7-bit ST, or
/// 8-bit UTF-8 ST U+009C), and VT100 charset designation sequences (such as
/// `tput sgr0`'s `\x1b(B`), including truncated trailing CSI/OSC sequences at
/// EOL or before `\r`/`\n`/`\x1b` so clipped lines never drop parsed nodes or
/// corrupt appended `[stream:A-B]` tags. Uses a SIMD `str::contains('\x1b')`
/// fast path returning `Cow::Borrowed` with zero allocation when nothing is
/// stripped.
#[inline]
pub fn strip_ansi_cow(text: &str) -> Cow<'_, str> {
    if !text.contains('\x1b') {
        return Cow::Borrowed(text);
    }
    let bytes = text.as_bytes();
    let mut out = String::new();
    let mut keep = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\x1b' {
            match bytes.get(i + 1) {
                Some(&b'[') => {
                    let mut j = i + 2;
                    while j < bytes.len() && (0x30..=0x3f).contains(&bytes[j]) {
                        j += 1;
                    }
                    while j < bytes.len() && (0x20..=0x2f).contains(&bytes[j]) {
                        j += 1;
                    }
                    if j < bytes.len() && (0x40..=0x7e).contains(&bytes[j]) {
                        if out.capacity() == 0 {
                            out.reserve(text.len());
                        }
                        out.push_str(&text[keep..i]);
                        i = j + 1;
                        keep = i;
                        continue;
                    }
                    if j == bytes.len() || matches!(bytes[j], b'\r' | b'\n' | b'\x1b') {
                        if out.capacity() == 0 {
                            out.reserve(text.len());
                        }
                        out.push_str(&text[keep..i]);
                        i = j;
                        keep = i;
                        continue;
                    }
                }
                Some(&b']') => {
                    let mut j = i + 2;
                    while j < bytes.len() {
                        if bytes[j] == b'\x07' {
                            j += 1;
                            break;
                        }
                        if bytes[j] == b'\x1b' && bytes.get(j + 1) == Some(&b'\\') {
                            j += 2;
                            break;
                        }
                        // 8-bit ST (U+009C = 0xC2 0x9C in UTF-8).
                        if bytes[j] == 0xc2 && bytes.get(j + 1) == Some(&0x9c) {
                            j += 2;
                            break;
                        }
                        if matches!(bytes[j], b'\r' | b'\n') {
                            break;
                        }
                        j += 1;
                    }
                    if out.capacity() == 0 {
                        out.reserve(text.len());
                    }
                    out.push_str(&text[keep..i]);
                    i = j;
                    keep = i;
                    continue;
                }
                // VT100 G0-G3 character set designation (e.g. `tput sgr0` -> `\x1b(B\x1b[m`).
                Some(&(b'(' | b')' | b'*' | b'+'))
                    if bytes.get(i + 2).is_some_and(|b| (0x20..=0x7e).contains(b)) =>
                {
                    if out.capacity() == 0 {
                        out.reserve(text.len());
                    }
                    out.push_str(&text[keep..i]);
                    i += 3;
                    keep = i;
                    continue;
                }
                _ => {}
            }
        }
        i += 1;
    }
    if keep == 0 {
        return Cow::Borrowed(text);
    }
    out.push_str(&text[keep..]);
    Cow::Owned(out)
}

/// Number of ASCII decimal digits required to format `n`.
#[inline]
pub const fn decimal_digits(mut n: usize) -> usize {
    let mut d = 1;
    while n >= 10 {
        n /= 10;
        d += 1;
    }
    d
}

/// Zero-allocation archive pointer formatter rendering `[stream:A]` when
/// `first == last` or `[stream:A-B]` when `first != last`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamRangeTag<'a>(pub &'a str, pub usize, pub usize);

impl<'a> StreamRangeTag<'a> {
    /// Single-line tag `[stream:line]`.
    #[inline]
    pub const fn single(stream: &'a str, line: usize) -> Self {
        Self(stream, line, line)
    }

    /// Exact UTF-8 byte length written by [`fmt::Display`], without allocating.
    #[inline]
    pub const fn display_len(self) -> usize {
        if self.1 == self.2 {
            self.0.len() + 3 + decimal_digits(self.1)
        } else {
            self.0.len() + 4 + decimal_digits(self.1) + decimal_digits(self.2)
        }
    }
}

impl fmt::Display for StreamRangeTag<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.1 == self.2 {
            write!(f, "[{}:{}]", self.0, self.1)
        } else {
            write!(f, "[{}:{}-{}]", self.0, self.1, self.2)
        }
    }
}

/// Convenience constructor for `[stdout:first]` / `[stdout:first-last]`.
#[inline]
pub const fn stdout_tag(first: usize, last: usize) -> StreamRangeTag<'static> {
    StreamRangeTag("stdout", first, last)
}

/// Return `Some(report)` only when it fits within `max_bytes` and is strictly
/// smaller than `raw_len`.
#[inline]
pub fn fit_smaller(report: String, raw_len: usize, max_bytes: usize) -> Option<String> {
    (max_bytes > 0 && report.len() < raw_len && report.len() <= max_bytes).then_some(report)
}

/// Format an omitted-rows elision line with its `[stdout:A-B]` archive pointer.
pub fn row_elision_line(omitted: usize, first_line: usize, last_line: usize) -> String {
    let unit = if omitted == 1 { "row" } else { "rows" };
    format!(
        "... {omitted} {unit} omitted {} ...\n",
        stdout_tag(first_line, last_line)
    )
}

/// Exact byte length of [`row_elision_line`] without allocating.
#[inline]
pub const fn row_elision_line_len(omitted: usize, first_line: usize, last_line: usize) -> usize {
    let unit_len = if omitted == 1 { 3 } else { 4 };
    let ref_len = stdout_tag(first_line, last_line).display_len();
    "...  ".len()
        + decimal_digits(omitted)
        + unit_len
        + " omitted ".len()
        + ref_len
        + " ...\n".len()
}

/// Truncate `text` to at most `max_bytes` bytes on a valid UTF-8 character
/// boundary, appending `"…"` when space allows.
///
/// Returns `Cow::Borrowed` with zero allocation when `text.len() <= max_bytes`
/// (or when `max_bytes <= "…".len()`).
pub fn truncate_utf8_cow(text: &str, max_bytes: usize) -> Cow<'_, str> {
    if text.len() <= max_bytes {
        return Cow::Borrowed(text);
    }
    let ellipsis = "…";
    if max_bytes <= ellipsis.len() {
        return Cow::Borrowed(&text[..text.floor_char_boundary(max_bytes)]);
    }
    let cut = text.floor_char_boundary(max_bytes - ellipsis.len());
    let mut out = String::with_capacity(cut + ellipsis.len());
    out.push_str(&text[..cut]);
    out.push_str(ellipsis);
    Cow::Owned(out)
}

/// Zero-allocation ASCII case-insensitive byte-slice substring index search.
/// Returns `None` when `needle` is empty or absent.
#[inline]
pub fn find_ascii_ci_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    let first_lo = needle[0].to_ascii_lowercase();
    let first_hi = first_lo.to_ascii_uppercase();
    let limit = haystack.len() - needle.len();
    let mut i = 0;
    while i <= limit {
        let b = haystack[i];
        if (b == first_lo || b == first_hi)
            && haystack[i..i + needle.len()].eq_ignore_ascii_case(needle)
        {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Convenience `&str` wrapper over [`find_ascii_ci_bytes`].
#[inline]
pub fn find_ascii_ci(haystack: &str, needle: &str) -> Option<usize> {
    find_ascii_ci_bytes(haystack.as_bytes(), needle.as_bytes())
}

/// Zero-allocation ASCII case-insensitive byte-slice substring check.
/// Safe for needles of any ASCII case (lowercase, uppercase, or mixed).
#[inline]
pub fn contains_ascii_ci(haystack: &[u8], needle: &[u8]) -> bool {
    needle.is_empty() || find_ascii_ci_bytes(haystack, needle).is_some()
}

/// Convenience `&str` wrapper over [`contains_ascii_ci`].
#[inline]
pub fn contains_ascii_ci_str(haystack: &str, needle: &str) -> bool {
    contains_ascii_ci(haystack.as_bytes(), needle.as_bytes())
}

/// Zero-allocation ASCII case-insensitive prefix check.
#[inline]
pub fn starts_with_ascii_ci(s: &str, prefix: &str) -> bool {
    s.len() >= prefix.len() && s.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

/// Whether `s` equals any element of `needles` ASCII case-insensitively.
#[inline]
pub fn any_eq_ascii_ci(s: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| s.eq_ignore_ascii_case(n))
}

/// Whether `haystack` contains any needle in `needles` ASCII case-insensitively.
#[inline]
pub fn any_contains_ascii_ci(haystack: &str, needles: &[&str]) -> bool {
    let bytes = haystack.as_bytes();
    needles
        .iter()
        .any(|n| contains_ascii_ci(bytes, n.as_bytes()))
}

/// Serde `skip_serializing_if` helper for zero `usize` counters.
#[inline]
pub fn is_zero(value: &usize) -> bool {
    *value == 0
}

/// Global value-bearing flags shared by `kubectl` and `oc` command classifiers.
pub const KUBECTL_VALUE_FLAGS: &[&str] = &[
    "-n",
    "--namespace",
    "--context",
    "--kubeconfig",
    "--cluster",
    "--user",
    "--as",
    "--as-group",
    "--request-timeout",
    "-v",
    "--v",
];

/// File-name basename of a CLI program invocation, normalizing both POSIX `/`
/// and Windows `\` separators and stripping a trailing `.exe`/`.cmd`/`.bat`
/// suffix when non-empty (falling back to `program`).
#[inline]
pub fn program_name(program: &str) -> &str {
    let base = std::path::Path::new(program)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(program);
    let base = base
        .trim_end_matches('\\')
        .rsplit('\\')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(base);
    if base.len() > 4 {
        let suffix = &base[base.len() - 4..];
        if suffix.eq_ignore_ascii_case(".exe")
            || suffix.eq_ignore_ascii_case(".cmd")
            || suffix.eq_ignore_ascii_case(".bat")
        {
            return &base[..base.len() - 4];
        }
    }
    base
}

/// Skip leading global CLI options (`-f val`, `--flag=val`, or boolean flags)
/// before a subcommand.
pub fn skip_global_flags<'a>(
    mut args: &'a [&'a str],
    valued: &[&str],
    boolean: &[&str],
) -> &'a [&'a str] {
    while let Some((&arg, rest)) = args.split_first() {
        if valued.contains(&arg) && rest.first().is_some_and(|v| !v.starts_with('-')) {
            args = &rest[1..];
        } else if let Some((flag, _)) = arg.split_once('=')
            && valued.contains(&flag)
        {
            args = rest;
        } else if boolean.contains(&arg) {
            args = rest;
        } else {
            break;
        }
    }
    args
}

/// Whether `args` contains any flag in `blocked` (matching `--flag=val` by name).
#[inline]
pub fn has_flag(args: &[&str], blocked: &[&str]) -> bool {
    args.iter().any(|&arg| {
        let flag = arg.split_once('=').map_or(arg, |(f, _)| f);
        blocked.contains(&flag)
    })
}

/// Whether `args` passes any flag in `flags` with a value matching `values`
/// (ASCII case-insensitively), in either `--flag=val` or `--flag val` form.
pub fn has_flag_value(args: &[&str], flags: &[&str], values: &[&str]) -> bool {
    let mut iter = args.iter().copied();
    while let Some(arg) = iter.next() {
        if let Some((flag, val)) = arg.split_once('=') {
            if flags.contains(&flag) && values.iter().any(|v| val.eq_ignore_ascii_case(v)) {
                return true;
            }
        } else if flags.contains(&arg)
            && let Some(val) = iter.next()
            && values.iter().any(|v| val.eq_ignore_ascii_case(v))
        {
            return true;
        }
    }
    false
}

/// Whether `args` passes a help/version/watch/machine-format flag that disables
/// human-readable linter compaction.
pub fn has_non_human_lint_flag(args: &[&str], reject_write_and_machine: bool) -> bool {
    const MACHINE_FORMATS: &[&str] = &[
        "json",
        "jsonl",
        "ndjson",
        "sarif",
        "xml",
        "checkstyle",
        "junit",
        "github",
        "gitlab",
        "rdjson",
        "yaml",
        "machine",
    ];
    let mut iter = args.iter().copied();
    while let Some(arg) = iter.next() {
        if arg == "--" {
            break;
        }
        let (flag, inline) = arg
            .split_once('=')
            .map_or((arg, None), |(f, v)| (f, Some(v)));
        match flag {
            "-h" | "--help" | "-V" | "--version" | "--json" | "--xml" | "--sarif"
            | "--checkstyle" | "--watch" | "-w" => return true,
            "--write" | "--machine" if reject_write_and_machine => return true,
            "-f" | "--format" | "-format" | "--error-format" | "--formatter" | "--reporter"
            | "--output-format" => {
                let val = inline.or_else(|| iter.next()).unwrap_or("");
                if any_eq_ascii_ci(val, MACHINE_FORMATS) {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

/// Split `text` into CR-trimmed, ANSI-stripped lines, returning `None` if empty
/// or if any line reaches `max_line_bytes`.
pub fn split_clean_lines(text: &str, max_line_bytes: usize) -> Option<Vec<Cow<'_, str>>> {
    let has_ansi = text.contains('\x1b');
    let mut lines: Vec<Cow<'_, str>> = Vec::with_capacity((text.len() / 48).clamp(16, 16_384));
    for raw in text.lines() {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        let clean = if has_ansi {
            strip_ansi_cow(line)
        } else {
            Cow::Borrowed(line)
        };
        if clean.len() >= max_line_bytes {
            return None;
        }
        lines.push(clean);
    }
    (!lines.is_empty()).then_some(lines)
}

/// Trim `s` and collapse internal runs of whitespace to single ASCII spaces,
/// borrowing with zero allocation when already normalized.
pub fn collapse_spaces(s: &str) -> Cow<'_, str> {
    let trimmed = s.trim();
    if !trimmed.contains("  ")
        && !trimmed.contains('\t')
        && !trimmed.contains('\n')
        && !trimmed.contains('\r')
    {
        return Cow::Borrowed(trimmed);
    }
    let mut out = String::with_capacity(trimmed.len());
    for (idx, part) in trimmed.split_whitespace().enumerate() {
        if idx > 0 {
            out.push(' ');
        }
        out.push_str(part);
    }
    Cow::Owned(out)
}

/// Whether leading indentation is semantically significant for `path` (only
/// trailing whitespace differences may be folded, never leading indentation).
pub fn is_indent_significant_path(path: &str) -> bool {
    let Some(name) = std::path::Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .map(|n| n.rsplit('\\').next().unwrap_or(n))
    else {
        return false;
    };
    name.eq_ignore_ascii_case("makefile")
        || name.eq_ignore_ascii_case("gnumakefile")
        || starts_with_ascii_ci(name, "makefile.")
        || [
            ".py", ".pyi", ".yml", ".yaml", ".mk", ".haml", ".pug", ".nim", ".hs", ".lhs",
        ]
        .iter()
        .any(|ext| {
            name.len() >= ext.len()
                && name.as_bytes()[name.len() - ext.len()..].eq_ignore_ascii_case(ext.as_bytes())
        })
}

/// Whether removed and added diff line blocks differ only in whitespace outside
/// quoted literals (or only trailing whitespace when `indent_significant`).
pub fn is_ws_only_block(rem: &[String], add: &[String], indent_significant: bool) -> bool {
    if rem.is_empty() && add.is_empty() {
        return true;
    }
    if indent_significant {
        return rem.len() == add.len()
            && rem.iter().zip(add.iter()).all(|(r, a)| {
                r.trim_end_matches([' ', '\t', '\r']) == a.trim_end_matches([' ', '\t', '\r'])
            });
    }
    let mut r_iter = rem
        .iter()
        .map(String::as_str)
        .filter(|s| !s.trim_matches([' ', '\t', '\r']).is_empty());
    let mut a_iter = add
        .iter()
        .map(String::as_str)
        .filter(|s| !s.trim_matches([' ', '\t', '\r']).is_empty());
    loop {
        match (r_iter.next(), a_iter.next()) {
            (Some(r), Some(a)) => {
                if !ws_only_line_eq(r, a) {
                    return false;
                }
            }
            (None, None) => return true,
            _ => return false,
        }
    }
}

fn ws_only_line_eq(r: &str, a: &str) -> bool {
    let rt = r.trim_matches([' ', '\t', '\r']);
    let at = a.trim_matches([' ', '\t', '\r']);
    rt == at || normalize_ws_outside_quotes(rt) == normalize_ws_outside_quotes(at)
}

/// Collapse runs of horizontal whitespace (`' '`, `'\t'`) outside quoted literals
/// into a single space while preserving exact characters inside `"..."`, `'...'`
/// and `` `...` `` so string-literal whitespace edits are never folded.
fn normalize_ws_outside_quotes(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut pending_space = false;
    let mut prev: Option<char> = None;
    for (idx, c) in s.char_indices() {
        if let Some(q) = quote {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' && q != '`' {
                escaped = true;
            } else if c == q {
                quote = None;
            }
        } else if matches!(c, ' ' | '\t' | '\r') {
            pending_space = true;
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(c);
            if matches!(c, '"' | '`') {
                quote = Some(c);
            } else if c == '\'' {
                let rest = &s[idx + 1..];
                if let Some(next_sq) = rest.find('\'') {
                    let inside = &rest[..next_sq];
                    if !(matches!(prev, Some('&' | '<')) && inside.contains(['>', '&', '('])) {
                        quote = Some('\'');
                    }
                }
            }
        }
        prev = Some(c);
    }
    out
}

/// Like [`has_flag`], optionally also rejecting attached `-o<fmt>` forms.
#[inline]
pub fn has_blocked_flag(tail: &[&str], blocked: &[&str], reject_attached_o: bool) -> bool {
    tail.iter().any(|&arg| {
        let flag = arg.split_once('=').map_or(arg, |(f, _)| f);
        blocked.contains(&flag)
            || (reject_attached_o
                && arg.starts_with("-o")
                && arg.len() > 2
                && !arg.starts_with("--"))
    })
}

/// Shared rustc lint classifier (rustc names a lint only on its first
/// diagnostic and omits it under `--message-format=short`).
pub fn rustc_lint(message: &str, include_deprecated: bool) -> Option<&'static str> {
    static RUSTC_LINTS: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
        [
            (
                r"^value (?:assigned to|captured by) .* is never read",
                "unused_assignments",
            ),
            (
                r"^unused variables?: |^variables? .* (?:is|are) assigned to, but never used",
                "unused_variables",
            ),
            (r"^unused imports?: ", "unused_imports"),
            (r"^variables? does not need to be mutable", "unused_mut"),
            (r"^unused `[^`]+` that must be used", "unused_must_use"),
            (
                r"\b(?:is|are) never (?:used|constructed|read)\b",
                "dead_code",
            ),
            (r"\bshould have a snake case name\b", "non_snake_case"),
            (
                r"\bshould have an upper camel case name\b",
                "non_camel_case_types",
            ),
            (
                r"\bshould have an upper case name\b",
                "non_upper_case_globals",
            ),
            (
                r"^unreachable (?:statement|expression|block|call|arm)\b",
                "unreachable_code",
            ),
            (r"^unreachable patterns?\b", "unreachable_patterns"),
            (r"^unnecessary parentheses around ", "unused_parens"),
            (
                r"^unresolved link to `|^`[^`]+` is both a ",
                "rustdoc::broken_intra_doc_links",
            ),
            (r"^this URL is not a hyperlink$", "rustdoc::bare_urls"),
        ]
        .into_iter()
        .map(|(pattern, lint)| (Regex::new(pattern).expect("rustc lint pattern"), lint))
        .collect()
    });
    if include_deprecated && message.starts_with("use of deprecated ") {
        return Some("deprecated");
    }
    RUSTC_LINTS
        .iter()
        .find_map(|(pattern, lint)| pattern.is_match(message).then_some(*lint))
}

/// Inclusive 1-based line span accumulator with observed item count.
#[derive(Clone, Debug, Default)]
pub struct LineRange {
    pub count: usize,
    pub first: usize,
    pub last: usize,
}

impl LineRange {
    #[inline]
    pub fn add(&mut self, n: usize) {
        if self.first == 0 {
            self.first = n;
        }
        self.count += 1;
        self.last = n;
    }

    /// Extend the line span without incrementing `count` (for continuation lines).
    #[inline]
    pub fn extend_line(&mut self, n: usize) {
        if self.first == 0 {
            self.first = n;
        }
        self.last = n;
    }

    /// Merge a `[first, last]` item span and increment `count`.
    #[inline]
    pub fn extend(&mut self, first: usize, last: usize) {
        if first == 0 {
            return;
        }
        if self.count == 0 {
            self.first = first;
            self.last = last;
        } else {
            self.first = self.first.min(first);
            self.last = self.last.max(last);
        }
        self.count += 1;
    }
}

/// Bounded accumulator for unrecognized stream lines in test runners, keeping
/// leading context, up to `max_diagnostics` diagnostic lines, and the final line.
#[derive(Default)]
pub struct OtherLines {
    pub range: LineRange,
    kept: Vec<(usize, String)>,
    diagnostics: usize,
    last: Option<(usize, String)>,
}

impl OtherLines {
    const KEPT_LINES: usize = 2;

    pub fn record(&mut self, line: &str, n: usize, diag: bool, max_diagnostics: usize) {
        let ordinal = self.range.count;
        self.range.add(n);
        let clipped = short_slice(line.trim_end(), 200);
        if (self.kept.len() < Self::KEPT_LINES && self.diagnostics == 0)
            || (diag && self.diagnostics < max_diagnostics)
        {
            self.diagnostics += usize::from(diag);
            self.kept.push((ordinal, clipped.to_owned()));
            self.last = None;
        } else if let Some((slot_ord, slot_buf)) = self.last.as_mut() {
            *slot_ord = ordinal;
            slot_buf.clear();
            slot_buf.push_str(clipped);
        } else {
            self.last = Some((ordinal, clipped.to_owned()));
        }
    }

    #[inline]
    pub fn all_shown(&self) -> bool {
        self.kept.len() + usize::from(self.last.is_some()) == self.range.count
    }

    pub fn push_notes(
        &self,
        stream: Stream,
        notes: &mut Vec<String>,
        compact: bool,
        always_dash: bool,
    ) {
        if self.range.count == 0 {
            return;
        }
        let name = stream.name();
        if always_dash {
            notes.push(format!(
                "{name}: {} other line(s) [{name}:{}-{}]",
                self.range.count, self.range.first, self.range.last
            ));
        } else {
            notes.push(format!(
                "{name}: {} other line(s) {}",
                self.range.count,
                StreamRangeTag(name, self.range.first, self.range.last)
            ));
        }
        if compact {
            return;
        }
        let mut next = 0;
        for (ordinal, text) in self.kept.iter().chain(&self.last) {
            if *ordinal > next {
                notes.push("  …".into());
            }
            notes.push(format!("  {text}"));
            next = ordinal + 1;
        }
        if self.range.count > next {
            notes.push("  …".into());
        }
    }
}

/// Shared bijective TSV cell/column escaping, hoisting, and decoding primitives
/// used by both `tableview` and `csvview`.
pub mod tabular {
    use std::borrow::Cow;
    use std::cmp::Reverse;
    use std::collections::HashMap;

    /// Minimum absolute byte savings when relative savings are below `MIN_SAVED_PCT`.
    pub const MIN_SAVED_BYTES: usize = 120;
    /// Minimum relative byte savings percentage when absolute savings are below `MIN_SAVED_BYTES`.
    pub const MIN_SAVED_PCT: usize = 15;

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct SourceLine<'a> {
        /// 1-based line number in the raw `stdout` input.
        pub line_no: usize,
        /// Line text with any trailing `\r` stripped.
        pub text: &'a str,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct ParsedRow<'a> {
        pub line_no: usize,
        pub cells: Vec<Cow<'a, str>>,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum ColMode<'a> {
        Plain,
        Constant(Cow<'a, str>),
        Default(Cow<'a, str>),
    }

    /// Whether `rendered_len` saves at least `MIN_SAVED_BYTES` or `MIN_SAVED_PCT`% vs `raw_len`.
    #[inline]
    pub fn saves_enough(rendered_len: usize, raw_len: usize) -> bool {
        if rendered_len >= raw_len {
            return false;
        }
        let saved = raw_len - rendered_len;
        saved >= MIN_SAVED_BYTES
            || saved.saturating_mul(100) >= raw_len.saturating_mul(MIN_SAVED_PCT)
    }

    /// Reject NUL, ANSI escape sequences, and unexpected control characters so
    /// color-coded output or binary payloads fail closed.
    #[inline]
    pub fn has_disallowed_control_bytes(input: &str) -> bool {
        input.contains('\x1b')
            || input
                .bytes()
                .any(|b| b < 0x20 && !matches!(b, b'\t' | b'\n' | b'\r'))
    }

    pub fn escape_cell(s: &str) -> Cow<'_, str> {
        if !s
            .bytes()
            .any(|b| matches!(b, b'\\' | b'\t' | b'\n' | b'\r'))
        {
            return Cow::Borrowed(s);
        }
        let mut out = String::with_capacity(s.len() + 4);
        for c in s.chars() {
            match c {
                '\\' => out.push_str("\\\\"),
                '\t' => out.push_str("\\t"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                other => out.push(other),
            }
        }
        Cow::Owned(out)
    }

    pub fn unescape_cell(s: &str) -> Option<Cow<'_, str>> {
        if !s
            .bytes()
            .any(|b| matches!(b, b'\\' | b'\t' | b'\n' | b'\r'))
        {
            return Some(Cow::Borrowed(s));
        }
        let mut out = String::with_capacity(s.len());
        let mut chars = s.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next()? {
                    '\\' => out.push('\\'),
                    't' => out.push('\t'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    _ => return None,
                }
            } else if matches!(c, '\t' | '\n' | '\r') {
                return None;
            } else {
                out.push(c);
            }
        }
        Some(Cow::Owned(out))
    }

    pub fn escape_col_name(s: &str) -> Cow<'_, str> {
        if !s
            .bytes()
            .any(|b| matches!(b, b'\\' | b'\t' | b'\n' | b'\r' | b'=' | b'?'))
        {
            return Cow::Borrowed(s);
        }
        let mut out = String::with_capacity(s.len() + 4);
        for c in s.chars() {
            match c {
                '\\' => out.push_str("\\\\"),
                '\t' => out.push_str("\\t"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '=' => out.push_str("\\="),
                '?' => out.push_str("\\?"),
                other => out.push(other),
            }
        }
        Cow::Owned(out)
    }

    pub fn write_col_spec(name: &str, mode: &ColMode<'_>, out: &mut String) {
        out.push_str(&escape_col_name(name));
        match mode {
            ColMode::Plain => {}
            ColMode::Constant(val) => {
                out.push('=');
                out.push_str(&escape_cell(val));
            }
            ColMode::Default(val) => {
                out.push_str("?=");
                out.push_str(&escape_cell(val));
            }
        }
    }

    pub fn write_cols_header(headers: &[Cow<'_, str>], modes: &[ColMode<'_>], out: &mut String) {
        out.push_str("cols: ");
        for (c, name) in headers.iter().enumerate() {
            if c > 0 {
                out.push('\t');
            }
            write_col_spec(name, &modes[c], out);
        }
        out.push('\n');
    }

    pub fn decode_col_spec(spec: &str) -> Option<(Cow<'_, str>, ColMode<'_>)> {
        if !spec
            .bytes()
            .any(|b| matches!(b, b'\\' | b'\t' | b'\n' | b'\r' | b'=' | b'?'))
        {
            return Some((Cow::Borrowed(spec), ColMode::Plain));
        }
        let mut name = String::with_capacity(spec.len());
        let mut chars = spec.char_indices();
        while let Some((idx, c)) = chars.next() {
            match c {
                '\\' => match chars.next()?.1 {
                    '\\' => name.push('\\'),
                    't' => name.push('\t'),
                    'n' => name.push('\n'),
                    'r' => name.push('\r'),
                    '=' => name.push('='),
                    '?' => name.push('?'),
                    _ => return None,
                },
                '=' => {
                    let val = unescape_cell(&spec[idx + 1..])?;
                    return Some((Cow::Owned(name), ColMode::Constant(val)));
                }
                '?' => {
                    let rest = spec[idx + 1..].strip_prefix('=')?;
                    let val = unescape_cell(rest)?;
                    return Some((Cow::Owned(name), ColMode::Default(val)));
                }
                '\t' | '\n' | '\r' => return None,
                other => name.push(other),
            }
        }
        Some((Cow::Owned(name), ColMode::Plain))
    }

    pub fn encode_varying_cell<'a>(cell: &'a str, mode: &ColMode<'_>) -> Cow<'a, str> {
        match mode {
            ColMode::Plain => escape_cell(cell),
            ColMode::Default(default_val) => {
                if cell == default_val.as_ref() {
                    Cow::Borrowed(".")
                } else if cell == "." {
                    Cow::Borrowed("\\.")
                } else {
                    escape_cell(cell)
                }
            }
            ColMode::Constant(_) => unreachable!("constant columns are omitted from rows"),
        }
    }

    pub fn decode_varying_cell<'a>(encoded: &'a str, mode: &ColMode<'a>) -> Option<Cow<'a, str>> {
        match mode {
            ColMode::Plain => unescape_cell(encoded),
            ColMode::Default(default_val) => {
                if encoded == "." {
                    Some(default_val.clone())
                } else if encoded == "\\." {
                    Some(Cow::Borrowed("."))
                } else {
                    unescape_cell(encoded)
                }
            }
            ColMode::Constant(_) => unreachable!("constant columns are omitted from rows"),
        }
    }

    pub fn encode_tsv_row(
        cells: &[Cow<'_, str>],
        varying: &[usize],
        modes: &[ColMode<'_>],
        out: &mut String,
    ) {
        for (i, &c) in varying.iter().enumerate() {
            if i > 0 {
                out.push('\t');
            }
            out.push_str(&encode_varying_cell(&cells[c], &modes[c]));
        }
    }

    pub fn decode_tsv_row<'a>(line: &'a str, modes: &[ColMode<'a>]) -> Option<Vec<Cow<'a, str>>> {
        let mut parts = line.split('\t');
        let mut full_row = Vec::with_capacity(modes.len());
        for mode in modes {
            match mode {
                ColMode::Constant(val) => full_row.push(val.clone()),
                ColMode::Plain | ColMode::Default(_) => {
                    let part = parts.next()?;
                    full_row.push(decode_varying_cell(part, mode)?);
                }
            }
        }
        if parts.next().is_some() {
            return None;
        }
        Some(full_row)
    }

    pub fn decode_tsv_rows<'a, I: Iterator<Item = &'a str>>(
        lines: &mut I,
        row_count: usize,
        modes: &[ColMode<'a>],
        has_varying: bool,
    ) -> Option<Vec<Vec<Cow<'a, str>>>> {
        let mut rows = Vec::with_capacity(row_count);
        if !has_varying {
            let const_row: Vec<Cow<'_, str>> = modes
                .iter()
                .map(|m| match m {
                    ColMode::Constant(v) => v.clone(),
                    _ => unreachable!(),
                })
                .collect();
            for _ in 0..row_count {
                rows.push(const_row.clone());
            }
        } else {
            for _ in 0..row_count {
                rows.push(decode_tsv_row(lines.next()?, modes)?);
            }
        }
        Some(rows)
    }

    pub fn plan_column_mode<'a>(rows: &[ParsedRow<'a>], col: usize) -> ColMode<'a> {
        let n = rows.len();
        let first = &rows[0].cells[col];
        if rows[1..]
            .iter()
            .all(|r| r.cells[col].as_ref() == first.as_ref())
        {
            return ColMode::Constant(first.clone());
        }

        let mut counts: HashMap<&str, usize> = HashMap::with_capacity(n.min(64));
        for r in rows {
            *counts.entry(r.cells[col].as_ref()).or_insert(0) += 1;
        }
        let Some((&best_val, &best_count)) = counts
            .iter()
            .max_by_key(|&(&val, &count)| (count, val.len(), Reverse(val)))
        else {
            return ColMode::Plain;
        };

        // Require >= 70% frequency.
        if best_count.saturating_mul(10) < n.saturating_mul(7) {
            return ColMode::Plain;
        }

        let escaped_len = escape_cell(best_val).len();
        // Replacing a <= 1-byte value with `.` cannot save bytes.
        if escaped_len <= 1 {
            return ColMode::Plain;
        }

        let dot_outliers = counts.get(".").copied().unwrap_or(0);
        let header_cost = 2 + escaped_len; // `?=VAL`
        let row_savings = best_count * (escaped_len - 1);
        if row_savings > header_cost + dot_outliers {
            let best_cow = rows
                .iter()
                .find(|r| r.cells[col].as_ref() == best_val)
                .map(|r| r.cells[col].clone())
                .unwrap_or_else(|| Cow::Owned(best_val.to_owned()));
            ColMode::Default(best_cow)
        } else {
            ColMode::Plain
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_ansi_cow_borrowed_fast_path_and_multibyte_csi() {
        let plain = "├── serde v1.0.215 · 日本語";
        let clean = strip_ansi_cow(plain);
        assert!(matches!(clean, Cow::Borrowed(_)));
        assert_eq!(clean, plain);

        let colored = "├── \x1b[32m日本語\x1b[0m · \x1b[1;31m✓\x1b[0m \x1b[?25l🚀\x1b[0 q";
        let stripped = strip_ansi_cow(colored);
        assert!(matches!(stripped, Cow::Owned(_)));
        assert_eq!(stripped, "├── 日本語 · ✓ 🚀");

        // Truncated trailing CSI/OSC escapes at EOL or before `\n` must also be
        // stripped so `deptree` keeps nodes and `[stdout:N]` tags stay intact.
        assert_eq!(
            strip_ansi_cow("├── serde v1.0.215\x1b[31"),
            "├── serde v1.0.215"
        );
        assert_eq!(strip_ansi_cow("WARN retrying\x1b[33"), "WARN retrying");
        assert_eq!(
            strip_ansi_cow("a\x1b[31\nb\x1b]8;;https://ex\x07ok\x1b]8;;"),
            "a\nbok"
        );
    }

    #[test]
    fn strip_ansi_cow_handles_osc8_hyperlinks_sgr_charset_and_utf8_boundaries() {
        // OSC 8 hyperlinks terminated by BEL, 7-bit ST (`\x1b\\`), and 8-bit ST (`\u{009c}`),
        // with multibyte UTF-8 URLs, parameters, and link text.
        assert_eq!(
            strip_ansi_cow("\x1b]8;id=42;https://example.com/日本語\x1b\\リンク🚀\x1b]8;;\x1b\\"),
            "リンク🚀"
        );
        assert_eq!(
            strip_ansi_cow("see \x1b]8;;file:///tmp/café.rs\x07café.rs\x1b]8;;\x07!"),
            "see café.rs!"
        );
        assert_eq!(
            strip_ansi_cow("\x1b]8;;https://ex.io/é\u{009c}go\x1b]8;;\u{009c} end"),
            "go end"
        );

        // 24-bit truecolor SGR, `tput sgr0` (`\x1b(B\x1b[m`), and truncated CSI before next ESC.
        assert_eq!(
            strip_ansi_cow("\x1b[38;2;255;128;0m🔥\x1b(B\x1b[m мир"),
            "🔥 мир"
        );
        assert_eq!(strip_ansi_cow("pre\x1b[31\x1b[0mpost"), "prepost");

        // Multibyte UTF-8 immediately after malformed/incomplete escapes never panics on char boundaries.
        let lone_esc = "α\x1bβ";
        let kept = strip_ansi_cow(lone_esc);
        assert!(matches!(kept, Cow::Borrowed(_)));
        assert_eq!(kept, lone_esc);
        assert_eq!(strip_ansi_cow("日本語\x1b[31"), "日本語");
        assert_eq!(
            strip_ansi_cow("日本語\x1b]8;;https://ex\r\n次"),
            "日本語\r\n次"
        );
        // Sequence starting at byte 0 with only escapes returns empty owned string.
        assert_eq!(strip_ansi_cow("\x1b[31m\x1b[0m"), "");
    }

    #[test]
    fn stream_range_tag_single_vs_span() {
        let single = StreamRangeTag("stdout", 7, 7);
        assert_eq!(single.to_string(), "[stdout:7]");
        assert_eq!(single.display_len(), "[stdout:7]".len());

        let span = stdout_tag(3, 19);
        assert_eq!(span.to_string(), "[stdout:3-19]");
        assert_eq!(span.display_len(), "[stdout:3-19]".len());

        let span_err = StreamRangeTag("stderr", 10, 120);
        assert_eq!(span_err.to_string(), "[stderr:10-120]");
        assert_eq!(span_err.display_len(), "[stderr:10-120]".len());
    }

    #[test]
    fn truncate_utf8_cow_short_slice_and_ascii_ci() {
        let short = "ok 日本語";
        let kept = truncate_utf8_cow(short, short.len());
        assert!(matches!(kept, Cow::Borrowed(_)));
        assert_eq!(kept, short);
        assert_eq!(short_slice("日本語", 4), "日");

        let t_emoji = truncate_utf8_cow("🚀🔥✅🎉", 11);
        assert!(t_emoji.len() <= 11);
        assert_eq!(t_emoji, "🚀🔥…");

        let t_cjk = truncate_utf8_cow("日本語テスト", 10);
        assert!(t_cjk.len() <= 10);
        assert_eq!(t_cjk, "日本…");

        let tight = truncate_utf8_cow("日本語", 3);
        assert!(matches!(tight, Cow::Borrowed(_)));
        assert_eq!(tight, "日");
        assert_eq!(truncate_utf8_cow("🚀🔥", 3), "");

        let hay = b"Pod status: CrashLoopBackOff (OOMKilled)";
        assert!(contains_ascii_ci(hay, b""));
        assert!(contains_ascii_ci(hay, b"crashloopbackoff"));
        assert!(contains_ascii_ci(hay, b"CRASHLOOPBACKOFF"));
        assert!(contains_ascii_ci(hay, b"OomKilled"));
        assert!(!contains_ascii_ci(hay, b"IMAGEPULL"));
        assert!(!contains_ascii_ci(b"ok", b"longer-than-haystack"));
        assert_eq!(find_ascii_ci("Hello WORLD", "world"), Some(6));
        assert_eq!(find_ascii_ci("Hello", ""), None);
        assert!(any_eq_ascii_ci("WARN", &["warn", "warning"]));
        assert!(any_contains_ascii_ci(
            "OOMKilled pod",
            &["panic", "oomkill"]
        ));
        assert_eq!(
            rustc_lint("use of deprecated function `foo`", true),
            Some("deprecated")
        );
        assert_eq!(rustc_lint("use of deprecated function `foo`", false), None);
        assert_eq!(
            rustc_lint("unused import: `std::io`", false),
            Some("unused_imports")
        );
    }

    #[test]
    fn tabular_escape_and_col_spec_round_trip() {
        let raw = "a\\b\tc\nd\re";
        let esc = tabular::escape_cell(raw);
        assert_eq!(tabular::unescape_cell(&esc).as_deref(), Some(raw));
        let mut spec = String::new();
        tabular::write_col_spec(
            "a=b?c",
            &tabular::ColMode::Default(Cow::Borrowed("ok\t1")),
            &mut spec,
        );
        let (name, mode) = tabular::decode_col_spec(&spec).expect("valid spec");
        assert_eq!(name, "a=b?c");
        assert_eq!(mode, tabular::ColMode::Default(Cow::Borrowed("ok\t1")));
    }

    #[test]
    fn program_name_and_indent_path_normalize_windows_separators_and_extensions() {
        assert_eq!(program_name("/usr/bin/kubectl"), "kubectl");
        assert_eq!(program_name(r"C:\Program Files\Git\cmd\git.exe"), "git");
        assert_eq!(program_name(r"C:\Tools\npm.CMD"), "npm");
        assert_eq!(program_name(r"C:\Tools\pytest.bat"), "pytest");
        assert_eq!(program_name("terraform.exe"), "terraform");
        assert_eq!(program_name(".exe"), ".exe");
        assert_eq!(program_name("/"), "/");
        assert_eq!(program_name(""), "");

        assert!(is_indent_significant_path(r"infra\Makefile"));
        assert!(is_indent_significant_path(r"src\app\orders.py"));
        assert!(is_indent_significant_path("deploy/chart.yaml"));
        assert!(!is_indent_significant_path(r"src\main.rs"));
    }
}
