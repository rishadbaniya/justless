//! Shared zero-allocation primitives used across Justless output compactors.

use std::borrow::Cow;
use std::fmt;
use std::sync::LazyLock;

use regex::Regex;

use crate::capture::Stream;

/// Strip ANSI CSI and OSC escape sequences (including truncated trailing CSI/OSC
/// sequences at EOL or before `\r`/`\n` so clipped lines never drop parsed nodes
/// or corrupt appended `[stream:A-B]` tags), with a SIMD `str::contains('\x1b')`
/// fast path returning `Cow::Borrowed` when no escape byte is present.
#[inline]
pub(crate) fn strip_ansi_cow(text: &str) -> Cow<'_, str> {
    if !text.contains('\x1b') {
        return Cow::Borrowed(text);
    }
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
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
                        out.push_str(&text[keep..i]);
                        i = j + 1;
                        keep = i;
                        continue;
                    }
                    if j == bytes.len() || matches!(bytes[j], b'\r' | b'\n') {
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
                        if matches!(bytes[j], b'\r' | b'\n') {
                            break;
                        }
                        j += 1;
                    }
                    out.push_str(&text[keep..i]);
                    i = j;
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
pub(crate) const fn decimal_digits(mut n: usize) -> usize {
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
pub(crate) struct StreamRangeTag<'a>(pub &'a str, pub usize, pub usize);

impl<'a> StreamRangeTag<'a> {
    /// Single-line tag `[stream:line]`.
    #[inline]
    pub(crate) const fn single(stream: &'a str, line: usize) -> Self {
        Self(stream, line, line)
    }

    /// Exact UTF-8 byte length written by [`fmt::Display`], without allocating.
    #[inline]
    pub(crate) const fn display_len(self) -> usize {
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
pub(crate) const fn stdout_tag(first: usize, last: usize) -> StreamRangeTag<'static> {
    StreamRangeTag("stdout", first, last)
}

/// Return `Some(report)` only when it fits within `max_bytes` and is strictly
/// smaller than `raw_len`.
#[inline]
pub(crate) fn fit_smaller(report: String, raw_len: usize, max_bytes: usize) -> Option<String> {
    (max_bytes > 0 && report.len() < raw_len && report.len() <= max_bytes).then_some(report)
}

/// Format an omitted-rows elision line with its `[stdout:A-B]` archive pointer.
pub(crate) fn row_elision_line(omitted: usize, first_line: usize, last_line: usize) -> String {
    let unit = if omitted == 1 { "row" } else { "rows" };
    format!(
        "... {omitted} {unit} omitted {} ...\n",
        stdout_tag(first_line, last_line)
    )
}

/// Exact byte length of [`row_elision_line`] without allocating.
#[inline]
pub(crate) const fn row_elision_line_len(
    omitted: usize,
    first_line: usize,
    last_line: usize,
) -> usize {
    let unit_len = if omitted == 1 { 3 } else { 4 };
    let ref_len = stdout_tag(first_line, last_line).display_len();
    "...  ".len()
        + decimal_digits(omitted)
        + unit_len
        + " omitted ".len()
        + ref_len
        + " ...\n".len()
}

/// Slice `s` to at most `max_bytes` bytes on a valid UTF-8 character boundary
/// without allocating or appending an ellipsis.
#[inline]
pub(crate) fn short_slice(s: &str, max_bytes: usize) -> &str {
    &s[..s.floor_char_boundary(s.len().min(max_bytes))]
}

/// Truncate `text` to at most `max_bytes` bytes on a valid UTF-8 character
/// boundary, appending `"…"` when space allows.
///
/// Returns `Cow::Borrowed` with zero allocation when `text.len() <= max_bytes`
/// (or when `max_bytes <= "…".len()`).
pub(crate) fn truncate_utf8_cow(text: &str, max_bytes: usize) -> Cow<'_, str> {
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
pub(crate) fn find_ascii_ci_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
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
pub(crate) fn find_ascii_ci(haystack: &str, needle: &str) -> Option<usize> {
    find_ascii_ci_bytes(haystack.as_bytes(), needle.as_bytes())
}

/// Zero-allocation ASCII case-insensitive byte-slice substring check.
/// Safe for needles of any ASCII case (lowercase, uppercase, or mixed).
#[inline]
pub(crate) fn contains_ascii_ci(haystack: &[u8], needle: &[u8]) -> bool {
    needle.is_empty() || find_ascii_ci_bytes(haystack, needle).is_some()
}

/// Convenience `&str` wrapper over [`contains_ascii_ci`].
#[inline]
pub(crate) fn contains_ascii_ci_str(haystack: &str, needle: &str) -> bool {
    contains_ascii_ci(haystack.as_bytes(), needle.as_bytes())
}

/// Zero-allocation ASCII case-insensitive prefix check.
#[inline]
pub(crate) fn starts_with_ascii_ci(s: &str, prefix: &str) -> bool {
    s.len() >= prefix.len() && s.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

/// Whether `s` equals any element of `needles` ASCII case-insensitively.
#[inline]
pub(crate) fn any_eq_ascii_ci(s: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| s.eq_ignore_ascii_case(n))
}

/// Whether `haystack` contains any needle in `needles` ASCII case-insensitively.
#[inline]
pub(crate) fn any_contains_ascii_ci(haystack: &str, needles: &[&str]) -> bool {
    let bytes = haystack.as_bytes();
    needles
        .iter()
        .any(|n| contains_ascii_ci(bytes, n.as_bytes()))
}

/// Serde `skip_serializing_if` helper for zero `usize` counters.
#[inline]
pub(crate) fn is_zero(value: &usize) -> bool {
    *value == 0
}

/// Shared rustc lint classifier (rustc names a lint only on its first
/// diagnostic and omits it under `--message-format=short`).
pub(crate) fn rustc_lint(message: &str, include_deprecated: bool) -> Option<&'static str> {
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
pub(crate) struct LineRange {
    pub(crate) count: usize,
    pub(crate) first: usize,
    pub(crate) last: usize,
}

impl LineRange {
    #[inline]
    pub(crate) fn add(&mut self, n: usize) {
        if self.first == 0 {
            self.first = n;
        }
        self.count += 1;
        self.last = n;
    }

    /// Extend the line span without incrementing `count` (for continuation lines).
    #[inline]
    pub(crate) fn extend_line(&mut self, n: usize) {
        if self.first == 0 {
            self.first = n;
        }
        self.last = n;
    }

    /// Merge a `[first, last]` item span and increment `count`.
    #[inline]
    pub(crate) fn extend(&mut self, first: usize, last: usize) {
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
pub(crate) struct OtherLines {
    pub(crate) range: LineRange,
    kept: Vec<(usize, String)>,
    diagnostics: usize,
    last: Option<(usize, String)>,
}

impl OtherLines {
    const KEPT_LINES: usize = 2;

    pub(crate) fn record(&mut self, line: &str, n: usize, diag: bool, max_diagnostics: usize) {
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
    pub(crate) fn all_shown(&self) -> bool {
        self.kept.len() + usize::from(self.last.is_some()) == self.range.count
    }

    pub(crate) fn push_notes(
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
pub(crate) mod tabular {
    use std::borrow::Cow;
    use std::cmp::Reverse;
    use std::collections::HashMap;

    /// Minimum absolute byte savings when relative savings are below `MIN_SAVED_PCT`.
    pub(crate) const MIN_SAVED_BYTES: usize = 120;
    /// Minimum relative byte savings percentage when absolute savings are below `MIN_SAVED_BYTES`.
    pub(crate) const MIN_SAVED_PCT: usize = 15;

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(crate) struct SourceLine<'a> {
        /// 1-based line number in the raw `stdout` input.
        pub(crate) line_no: usize,
        /// Line text with any trailing `\r` stripped.
        pub(crate) text: &'a str,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(crate) struct ParsedRow<'a> {
        pub(crate) line_no: usize,
        pub(crate) cells: Vec<Cow<'a, str>>,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(crate) enum ColMode<'a> {
        Plain,
        Constant(Cow<'a, str>),
        Default(Cow<'a, str>),
    }

    /// Whether `rendered_len` saves at least `MIN_SAVED_BYTES` or `MIN_SAVED_PCT`% vs `raw_len`.
    #[inline]
    pub(crate) fn saves_enough(rendered_len: usize, raw_len: usize) -> bool {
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
    pub(crate) fn has_disallowed_control_bytes(input: &str) -> bool {
        input.contains('\x1b')
            || input
                .bytes()
                .any(|b| b < 0x20 && !matches!(b, b'\t' | b'\n' | b'\r'))
    }

    pub(crate) fn escape_cell(s: &str) -> Cow<'_, str> {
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

    pub(crate) fn unescape_cell(s: &str) -> Option<Cow<'_, str>> {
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

    pub(crate) fn escape_col_name(s: &str) -> Cow<'_, str> {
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

    pub(crate) fn write_col_spec(name: &str, mode: &ColMode<'_>, out: &mut String) {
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

    pub(crate) fn write_cols_header(
        headers: &[Cow<'_, str>],
        modes: &[ColMode<'_>],
        out: &mut String,
    ) {
        out.push_str("cols: ");
        for (c, name) in headers.iter().enumerate() {
            if c > 0 {
                out.push('\t');
            }
            write_col_spec(name, &modes[c], out);
        }
        out.push('\n');
    }

    pub(crate) fn decode_col_spec(spec: &str) -> Option<(Cow<'_, str>, ColMode<'_>)> {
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

    pub(crate) fn encode_varying_cell<'a>(cell: &'a str, mode: &ColMode<'_>) -> Cow<'a, str> {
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

    pub(crate) fn decode_varying_cell<'a>(
        encoded: &'a str,
        mode: &ColMode<'a>,
    ) -> Option<Cow<'a, str>> {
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

    pub(crate) fn encode_tsv_row(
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

    pub(crate) fn decode_tsv_row<'a>(
        line: &'a str,
        modes: &[ColMode<'a>],
    ) -> Option<Vec<Cow<'a, str>>> {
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

    pub(crate) fn decode_tsv_rows<'a, I: Iterator<Item = &'a str>>(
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

    pub(crate) fn plan_column_mode<'a>(rows: &[ParsedRow<'a>], col: usize) -> ColMode<'a> {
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
}
