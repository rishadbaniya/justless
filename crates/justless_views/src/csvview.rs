//! Universal zero-semantic-loss compactor for RFC 4180 CSV (comma and semicolon)
//! and TSV output, including quoted commas, doubled quotes, and quoted multi-line cells.
//!
//! Two-tier output:
//! - **Tier 1 (bijective lossless):** when the compacted table fits within
//!   `budget`, hoists 100% constant columns into the header (`col=VAL`, omitted
//!   from data rows), `>= 70%` majority-default columns (`col?=VAL`, `.` on
//!   matching rows with literal `.` escaped as `\.`), and 100%-row long shared
//!   prefixes (`col^=PREFIX`), strips redundant RFC 4180 quoting into compact
//!   TSV rows, and round-trip verifies via `decode_csv` that decoding reproduces
//!   the exact header and exact cell matrix.
//! - **Tier 2 (bounded schema + summary preview):** when raw input and Tier 1
//!   exceed `budget`, emits a concise `[CSV <rows> rows × <cols> cols · exact
//!   data in full log]` header (or `TSV` / `CSV;`), a per-column schema summary
//!   (inferred type `int`/`float`/`bool`/`date`/`str`, constant/majority values,
//!   null or empty counts, numeric `min..max` ranges, and distinct counts + top
//!   values for low-cardinality categoricals), plus head K + tail M sample rows
//!   with an exact 1-based `[stdout:A-B]` elision line, and surfaces any hidden
//!   middle anomaly rows with exact `[stdout:L]` pointers when they are absent
//!   from head and tail.
//!
//! Fails closed (`None`) on prose, source code, logs, JSON, CLI tables, NUL or
//! control bytes, malformed RFC 4180 quoting, inconsistent column counts,
//! implausible headers, failed round-trip verification, or insufficient byte
//! savings.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use justless_core::view_util::tabular::{
    ColMode, ParsedRow, escape_cell, has_disallowed_control_bytes, plan_column_mode, saves_enough,
    unescape_cell,
};
use justless_core::view_util::{
    any_eq_ascii_ci, decimal_digits, row_elision_line as elision_line,
    row_elision_line_len as elision_line_len, starts_with_ascii_ci,
};

/// Largest stdout payload inspected by this module (2 MiB, matching `exec::TEXT_SHAPE_LIMIT`).
pub const LIMIT: usize = 2 * 1024 * 1024;
/// Reject inputs with single records wider than this (matches `tableview::MAX_LINE_BYTES`).
const MAX_LINE_BYTES: usize = 256 * 1024;
/// Maximum physical lines spanned by a single RFC 4180 quoted multi-line record.
const MAX_QUOTED_RECORD_LINES: usize = 16;
/// Minimum columns required to treat output as CSV/TSV.
const MIN_COLS: usize = 2;
/// Maximum columns accepted so pathological wide lines fail closed cheaply.
const MAX_COLS: usize = 512;
/// Minimum data rows required (excluding the header row).
const MIN_ROWS: usize = 8;
/// Minimum 100%-row shared string prefix length before hoisting `col^=PREFIX`.
const MIN_CSV_PREFIX_LEN: usize = 9;
/// Maximum head sample rows emitted in Tier 2.
const MAX_TIER2_HEAD: usize = 8;
/// Maximum tail sample rows emitted in Tier 2.
const MAX_TIER2_TAIL: usize = 4;
/// Maximum hidden middle anomaly rows surfaced in Tier 2's `notable:` block.
const MAX_TIER2_NOTABLE: usize = 4;
/// Maximum display characters for a value snippet inside the Tier 2 schema summary.
const MAX_SCHEMA_VAL_CHARS: usize = 40;
/// Cardinality threshold for enumerating top categorical values inline in Tier 2.
const MAX_CATEGORICAL_DISTINCT: usize = 12;
/// Maximum number of top categorical values printed for one column in Tier 2.
const MAX_TOP_VALUES: usize = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Delim {
    Comma,
    Semicolon,
    Tab,
}

impl Delim {
    fn as_byte(self) -> u8 {
        match self {
            Self::Comma => b',',
            Self::Semicolon => b';',
            Self::Tab => b'\t',
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Comma => "CSV",
            Self::Semicolon => "CSV;",
            Self::Tab => "TSV",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum CsvColMode<'a> {
    Base(ColMode<'a>),
    Prefix(Cow<'a, str>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ParsedCsv<'a> {
    delim: Delim,
    headers: Vec<Cow<'a, str>>,
    rows: Vec<ParsedRow<'a>>,
    /// Exact 1-based physical end line number of each row (differs from `row.line_no`
    /// only when a row contains RFC 4180 quoted newlines).
    row_end_lines: Vec<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DecodedCsv<'a> {
    delim: Delim,
    headers: Vec<Cow<'a, str>>,
    rows: Vec<Vec<Cow<'a, str>>>,
}

struct ColumnPlan<'a> {
    modes: Vec<CsvColMode<'a>>,
    varying: Vec<usize>,
    has_const: bool,
    has_default: bool,
    has_prefix: bool,
    cols_line: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MissingKind {
    Present,
    Empty,
    NullToken,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ColType {
    Int,
    Float,
    Bool,
    Date,
    Str,
}

impl ColType {
    fn label(self) -> &'static str {
        match self {
            Self::Int => "int",
            Self::Float => "float",
            Self::Bool => "bool",
            Self::Date => "date",
            Self::Str => "str",
        }
    }
}

/// Compact RFC 4180 CSV or TSV `stdout` to fit within `budget`.
///
/// Returns `Some(compacted)` only when `stdout` parses unambiguously as a
/// single CSV or TSV table, passes strict header and consistency validation,
/// fits within `budget`, passes bijective round-trip verification (Tier 1) or
/// verified sample-row encoding (Tier 2), and saves at least 15% or 120 bytes
/// compared to raw `stdout`.
pub fn format(stdout: &str, budget: usize) -> Option<String> {
    if budget == 0 || stdout.is_empty() || stdout.len() > LIMIT {
        return None;
    }

    let csv = parse_csv(stdout)?;
    let plan = build_column_plan(&csv, csv.rows.len());

    if let Some(tier1) = try_render_tier1(&csv, &plan, budget, stdout.len()) {
        if !verify_round_trip(&csv, &tier1) {
            return None;
        }
        return saves_enough(tier1.len(), stdout.len()).then_some(tier1);
    }

    // Never drop rows via Tier 2 when the raw CSV already fits in `budget`.
    if stdout.len() <= budget {
        return None;
    }

    let tier2 = render_tier2(&csv, budget)?;
    (tier2.len() <= budget && saves_enough(tier2.len(), stdout.len())).then_some(tier2)
}

// ---------------------------------------------------------------------------
// Strict RFC 4180 CSV (comma & semicolon) & TSV parser and validation
// ---------------------------------------------------------------------------

struct RawRecord<'a> {
    start_line: usize,
    end_line: usize,
    cells: Vec<Cow<'a, str>>,
}

fn is_outer_blank_line(s: &str) -> bool {
    let trimmed = s.strip_suffix('\r').unwrap_or(s);
    trimmed.is_empty() || trimmed.bytes().all(|b| b == b' ')
}

fn parse_csv(stdout: &str) -> Option<ParsedCsv<'_>> {
    // Strip a leading UTF-8 BOM (common in Excel/BI CSV exports) before
    // parsing so the first column header is never corrupted and quoted headers
    // like `\u{feff}"id",...` parse cleanly.
    let input = stdout.strip_prefix('\u{feff}').unwrap_or(stdout);
    if has_disallowed_control_bytes(input) {
        return None;
    }

    let raw = input
        .strip_suffix("\r\n")
        .or_else(|| input.strip_suffix('\n'))
        .unwrap_or(input);
    let total_lines = raw.bytes().filter(|&b| b == b'\n').count() + 1;
    if total_lines < MIN_ROWS + 1 {
        return None;
    }

    // Skip leading blank lines (spaces only; keep `\t` intact for TSV) while
    // tracking exact 1-based physical line numbers.
    let mut start_byte = 0usize;
    let mut start_line = 1usize;
    while start_byte < raw.len() {
        let next_nl = raw[start_byte..]
            .find('\n')
            .map_or(raw.len(), |off| start_byte + off);
        let line_slice = &raw[start_byte..next_nl];
        if !is_outer_blank_line(line_slice) {
            break;
        }
        if next_nl == raw.len() {
            return None;
        }
        start_byte = next_nl + 1;
        start_line += 1;
    }

    // Trim trailing blank lines.
    let mut end_byte = raw.len();
    while end_byte > start_byte {
        let prev_nl = raw[start_byte..end_byte]
            .rfind('\n')
            .map(|off| start_byte + off);
        let line_start = prev_nl.map_or(start_byte, |nl| nl + 1);
        if is_outer_blank_line(&raw[line_start..end_byte]) {
            end_byte = prev_nl.unwrap_or(start_byte);
        } else {
            break;
        }
    }
    if end_byte <= start_byte {
        return None;
    }
    let body = &raw[start_byte..end_byte];
    let first_line_end = body.find('\n').unwrap_or(body.len());
    let header_raw = body[..first_line_end]
        .strip_suffix('\r')
        .unwrap_or(&body[..first_line_end]);

    let has_tab = header_raw.contains('\t');
    let has_comma = header_raw.contains(',');
    let has_semicolon = header_raw.contains(';');
    if !has_tab && !has_comma && !has_semicolon {
        return None;
    }

    // Try TSV first when the header contains tabs (TSV values often contain commas),
    // then comma CSV, then semicolon CSV (European/Excel locale exports).
    if has_tab && let Some(parsed) = parse_with_delim(body, start_line, Delim::Tab) {
        return Some(parsed);
    }
    if has_comma && let Some(parsed) = parse_with_delim(body, start_line, Delim::Comma) {
        return Some(parsed);
    }
    if has_semicolon {
        return parse_with_delim(body, start_line, Delim::Semicolon);
    }
    None
}

/// Strict RFC 4180 record-level parser supporting quoted delimiters, doubled quotes
/// (`""`), AND quoted multi-line fields (`\n` / `\r\n` inside quotes), while tracking
/// exact 1-based physical `start_line` and `end_line` for every record.
fn parse_rfc4180_records<'a>(
    body: &'a str,
    start_line: usize,
    delim: u8,
) -> Option<Vec<RawRecord<'a>>> {
    let bytes = body.as_bytes();
    let mut records: Vec<RawRecord<'a>> = Vec::new();
    let mut expected_cols = 0usize;
    let mut i = 0usize;
    let mut line_no = start_line;

    while i <= bytes.len() {
        let rec_start = i;
        let rec_start_line = line_no;

        // Reject internal blank lines between records (prose paragraphs, multi-section output).
        let line_end = body[i..].find('\n').map_or(bytes.len(), |off| i + off);
        if is_outer_blank_line(&body[i..line_end]) {
            return None;
        }

        let mut fields = Vec::with_capacity(if expected_cols > 0 { expected_cols } else { 8 });
        loop {
            if expected_cols > 0 && fields.len() >= expected_cols {
                return None;
            }
            if i - rec_start > MAX_LINE_BYTES {
                return None;
            }
            if i < bytes.len() && bytes[i] == b'"' {
                i += 1;
                let mut owned: Option<String> = None;
                let mut closed = false;
                let mut chunk_start = i;
                while i < bytes.len() {
                    if i - rec_start > MAX_LINE_BYTES {
                        return None;
                    }
                    match bytes[i] {
                        b'"' => {
                            if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                                let buf = match &mut owned {
                                    Some(s) => {
                                        s.push_str(&body[chunk_start..i]);
                                        s
                                    }
                                    None => {
                                        let mut s = String::with_capacity((i - chunk_start) + 16);
                                        s.push_str(&body[chunk_start..i]);
                                        owned.insert(s)
                                    }
                                };
                                buf.push('"');
                                i += 2;
                                chunk_start = i;
                            } else {
                                let cell = match owned {
                                    Some(mut s) => {
                                        s.push_str(&body[chunk_start..i]);
                                        Cow::Owned(s)
                                    }
                                    None => Cow::Borrowed(&body[chunk_start..i]),
                                };
                                fields.push(cell);
                                i += 1;
                                closed = true;
                                break;
                            }
                        }
                        b'\n' => {
                            line_no += 1;
                            if line_no - rec_start_line >= MAX_QUOTED_RECORD_LINES {
                                return None;
                            }
                            i += 1;
                        }
                        _ => {
                            i += 1;
                        }
                    }
                }
                if !closed {
                    return None;
                }
                if i == bytes.len() {
                    break;
                }
                if bytes[i] == delim {
                    i += 1;
                } else if bytes[i] == b'\n' {
                    break;
                } else if bytes[i] == b'\r'
                    && (i + 1 == bytes.len() || bytes.get(i + 1) == Some(&b'\n'))
                {
                    i += 1;
                    break;
                } else {
                    return None;
                }
            } else {
                let start = i;
                while i < bytes.len() && bytes[i] != delim && bytes[i] != b'\n' {
                    if bytes[i] == b'"' {
                        return None;
                    }
                    if bytes[i] == b'\r' {
                        if i + 1 == bytes.len() || bytes.get(i + 1) == Some(&b'\n') {
                            break;
                        }
                        // Bare CR inside an unquoted field violates RFC 4180; fail closed.
                        return None;
                    }
                    i += 1;
                    if i - rec_start > MAX_LINE_BYTES {
                        return None;
                    }
                }
                fields.push(Cow::Borrowed(&body[start..i]));
                if i == bytes.len() {
                    break;
                }
                if bytes[i] == delim {
                    i += 1;
                } else if bytes[i] == b'\n' {
                    break;
                } else if bytes[i] == b'\r'
                    && (i + 1 == bytes.len() || bytes.get(i + 1) == Some(&b'\n'))
                {
                    i += 1;
                    break;
                } else {
                    return None;
                }
            }
        }

        if expected_cols == 0 {
            expected_cols = fields.len();
            if !(MIN_COLS..=MAX_COLS).contains(&expected_cols) {
                return None;
            }
        } else if fields.len() != expected_cols {
            return None;
        }

        let rec_end_line = line_no;
        records.push(RawRecord {
            start_line: rec_start_line,
            end_line: rec_end_line,
            cells: fields,
        });

        if i == bytes.len() {
            break;
        }
        // Advance past record-terminating `\n`.
        debug_assert_eq!(bytes[i], b'\n');
        i += 1;
        line_no += 1;
        if i == bytes.len() {
            break;
        }
    }

    Some(records)
}

fn parse_with_delim<'a>(body: &'a str, start_line: usize, delim: Delim) -> Option<ParsedCsv<'a>> {
    let mut records = parse_rfc4180_records(body, start_line, delim.as_byte())?;
    if records.len() < MIN_ROWS + 1 {
        return None;
    }
    let header_rec = records.remove(0);
    // Reject multi-line headers (keep headers strictly single-line identifiers).
    if header_rec.start_line != header_rec.end_line {
        return None;
    }
    let headers = header_rec.cells;
    if !is_plausible_header(&headers, delim) {
        return None;
    }

    let mut rows = Vec::with_capacity(records.len());
    let mut row_end_lines = Vec::with_capacity(records.len());
    for rec in records {
        rows.push(ParsedRow {
            line_no: rec.start_line,
            cells: rec.cells,
        });
        row_end_lines.push(rec.end_line);
    }

    if rows.len() < MIN_ROWS {
        return None;
    }
    if !is_plausible_table(&headers, &rows, delim) {
        return None;
    }

    Some(ParsedCsv {
        delim,
        headers,
        rows,
        row_end_lines,
    })
}

fn has_balanced_delimiters(s: &str) -> bool {
    let mut parens = 0i32;
    let mut brackets = 0i32;
    for c in s.chars() {
        match c {
            '(' => parens += 1,
            ')' => {
                parens -= 1;
                if parens < 0 {
                    return false;
                }
            }
            '[' => brackets += 1,
            ']' => {
                brackets -= 1;
                if brackets < 0 {
                    return false;
                }
            }
            _ => {}
        }
    }
    parens == 0 && brackets == 0
}

fn is_prose_stopword(word: &str) -> bool {
    matches!(
        word,
        "the"
            | "we"
            | "they"
            | "he"
            | "she"
            | "it"
            | "is"
            | "are"
            | "was"
            | "were"
            | "be"
            | "been"
            | "have"
            | "has"
            | "had"
            | "will"
            | "would"
            | "should"
            | "could"
            | "must"
            | "can"
            | "that"
            | "which"
            | "while"
            | "when"
            | "where"
            | "because"
            | "although"
            | "however"
            | "therefore"
            | "into"
            | "onto"
            | "their"
            | "there"
            | "these"
            | "those"
            | "very"
            | "just"
            | "also"
            | "only"
            | "then"
            | "than"
    )
}

fn is_plausible_header(headers: &[Cow<'_, str>], delim: Delim) -> bool {
    let mut seen: HashSet<&str> = HashSet::with_capacity(headers.len());
    let mut alpha_cols = 0usize;
    let mut year_cols = 0usize;
    let mut total_words = 0usize;

    for (idx, raw) in headers.iter().enumerate() {
        let t = raw.trim();
        if t.is_empty() || t.len() > 64 {
            return false;
        }
        // Reject heavy indentation or alignment padding (e.g., code blocks, formatted tables).
        if raw.len() - t.len() > 2 {
            return false;
        }
        if delim != Delim::Tab && raw.contains('\t') {
            return false;
        }
        if !seen.insert(t) {
            return false;
        }

        // Reject syntax characters characteristic of code, JSON, logfmt, and CLI tables.
        for bad in [
            "{", "}", ";", "=", ":", "|", "│", "`", "=>", "->", "||", "&&", "//", "/*", "*/",
            "<!--", "\\",
        ] {
            if t.contains(bad) {
                return false;
            }
        }

        // Reject sentence-ending punctuation and markdown/comment/log prefixes.
        if t.ends_with('.') || t.ends_with('!') || t.ends_with(';') || t.ends_with(':') {
            return false;
        }
        if t.starts_with("# ")
            || t.starts_with("---")
            || t.starts_with("+++")
            || t.starts_with("@@")
            || t.starts_with("```")
            || t.starts_with("~~~")
            || t.starts_with("- ")
            || t.starts_with("* ")
            || t.starts_with("> ")
            || t.starts_with("+--")
            || t.starts_with('[')
        {
            return false;
        }

        for prefix in [
            "fn ",
            "pub ",
            "let ",
            "use ",
            "impl ",
            "struct ",
            "enum ",
            "trait ",
            "mod ",
            "const ",
            "static ",
            "match ",
            "if ",
            "else ",
            "for ",
            "while ",
            "loop ",
            "return ",
            "def ",
            "class ",
            "import ",
            "from ",
            "async ",
            "await ",
            "function ",
            "var ",
            "package ",
            "func ",
            "SELECT ",
            "INSERT ",
            "UPDATE ",
            "DELETE ",
            "INFO ",
            "WARN ",
            "WARNING ",
            "ERROR ",
            "DEBUG ",
            "TRACE ",
            "FATAL ",
            "Traceback",
        ] {
            if t.starts_with(prefix) {
                return false;
            }
        }

        if matches!(
            t,
            "INFO" | "WARN" | "WARNING" | "ERROR" | "DEBUG" | "TRACE" | "FATAL"
        ) {
            return false;
        }

        if !has_balanced_delimiters(t) {
            return false;
        }

        // Reject emails and IPv4 addresses masquerading as column headers.
        if t.contains('@') && t.split('@').nth(1).is_some_and(|dom| dom.contains('.')) {
            return false;
        }
        if looks_like_ipv4(t) {
            return false;
        }

        let mut word_count = 0usize;
        let mut has_stopword = false;
        for w in t.split_whitespace() {
            word_count += 1;
            if is_prose_stopword(w) {
                has_stopword = true;
            }
        }
        if word_count > 5 || (headers.len() == 2 && word_count > 4) {
            return false;
        }
        if word_count >= 3 && has_stopword {
            return false;
        }
        total_words += word_count;

        // Reject header cells that look like data values (booleans, nulls, dates, floats,
        // or non-year integers).
        if is_bool_value(t) || is_null_token(t) || is_date_value(t) {
            return false;
        }
        if let Some(n) = parse_int_value(t) {
            if idx > 0 && (1900..=2100).contains(&n) && t.len() == 4 {
                year_cols += 1;
            } else {
                return false;
            }
        } else if parse_float_value(t).is_some() {
            return false;
        } else if t.chars().any(char::is_alphabetic) {
            alpha_cols += 1;
        }
    }

    if alpha_cols == 0 {
        return false;
    }
    if (alpha_cols + year_cols) * 2 < headers.len() {
        return false;
    }
    if headers.len() == 2 && total_words > 6 {
        return false;
    }

    true
}

fn looks_like_ipv4(s: &str) -> bool {
    let mut parts = s.split('.');
    let mut count = 0;
    for p in &mut parts {
        if p.is_empty() || p.len() > 3 || !p.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        if p.parse::<u8>().is_err() {
            return false;
        }
        count += 1;
    }
    count == 4
}

fn is_plausible_table(headers: &[Cow<'_, str>], rows: &[ParsedRow<'_>], delim: Delim) -> bool {
    let n = rows.len();
    let ncols = headers.len();

    // If a header cell equals >= 50% of data cells in its own column, line 1 is almost
    // certainly a headerless data row (e.g., `alice,us-east,prod` followed by `bob,us-east,prod`).
    for (c, header) in headers.iter().enumerate() {
        let header_str = header.as_ref();
        let matches = rows
            .iter()
            .filter(|r| r.cells[c].as_ref() == header_str)
            .count();
        if matches.saturating_mul(2) >= n {
            return false;
        }
    }

    // Reject code blocks where >= 50% of lines terminate with statement syntax (`;`, `{`, `}`).
    let code_endings = rows
        .iter()
        .filter(|r| {
            let last = r.cells[ncols - 1].trim_end();
            last.ends_with(';') || last.ends_with('{') || last.ends_with('}')
        })
        .count();
    if code_endings.saturating_mul(2) >= n {
        return false;
    }

    // Extra guard for semicolon-delimited CSV so semicolon-separated code statements fail closed.
    if delim == Delim::Semicolon {
        if ncols == 2 {
            let empty_last = rows.iter().filter(|r| r.cells[1].trim().is_empty()).count();
            if empty_last.saturating_mul(2) >= n {
                return false;
            }
        }
        let code_rows = rows
            .iter()
            .filter(|r| {
                r.cells.iter().any(|c| {
                    c.contains(" = ")
                        || c.contains("=>")
                        || c.contains("->")
                        || c.contains("::")
                        || c.contains("==")
                })
            })
            .count();
        if code_rows.saturating_mul(2) >= n {
            return false;
        }
    }

    // Reject 2-column comma-separated English prose where rows are punctuated multi-word clauses.
    if delim == Delim::Comma && ncols == 2 {
        let prose_rows = rows
            .iter()
            .filter(|r| {
                let c0 = r.cells[0].trim();
                let c1 = r.cells[1].as_ref();
                let c1_trimmed = c1.trim();
                let space_after_comma = c1.starts_with(' ');
                let punctuated = c1_trimmed.ends_with('.')
                    || c1_trimmed.ends_with('!')
                    || c1_trimmed.ends_with('?');
                let words0 = c0.split_whitespace().count();
                let words1 = c1_trimmed.split_whitespace().count();
                space_after_comma
                    && ((punctuated && words0 + words1 >= 5) || (words0 >= 3 && words1 >= 4))
            })
            .count();
        if prose_rows.saturating_mul(2) >= n {
            return false;
        }
    }

    true
}

// ---------------------------------------------------------------------------
// Column planning, Tier 1 bijective encoding & decoding
// ---------------------------------------------------------------------------

fn utf8_lcp<'a>(a: &'a str, b: &str) -> &'a str {
    let mut len = 0usize;
    for (ca, cb) in a.chars().zip(b.chars()) {
        if ca != cb {
            break;
        }
        len += ca.len_utf8();
    }
    &a[..len]
}

fn trim_mid_number_prefix<'a>(prefix: &'a str, rows: &[ParsedRow<'_>], col: usize) -> &'a str {
    let splits_number = prefix.as_bytes().last().is_some_and(u8::is_ascii_digit)
        && rows.iter().any(|r| {
            r.cells[col]
                .as_bytes()
                .get(prefix.len())
                .is_some_and(u8::is_ascii_digit)
        });
    if splits_number {
        prefix.trim_end_matches(|c: char| c.is_ascii_digit())
    } else {
        prefix
    }
}

fn is_structured_csv_prefix(prefix: &str) -> bool {
    if prefix.len() >= 16 {
        return true;
    }
    if prefix
        .bytes()
        .any(|b| matches!(b, b'/' | b':' | b',' | b'.' | b'\\' | b'@'))
    {
        return true;
    }
    // ISO date prefix like `2026-01-01T` or `2026-01-01 `
    let b = prefix.as_bytes();
    b.len() >= 11
        && b[0..4].iter().all(u8::is_ascii_digit)
        && b[4] == b'-'
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[7] == b'-'
        && b[8..10].iter().all(u8::is_ascii_digit)
        && matches!(b[10], b'T' | b' ')
}

fn plan_csv_col_mode<'a>(
    rows: &[ParsedRow<'a>],
    col: usize,
    emitted_row_count: usize,
) -> CsvColMode<'a> {
    let base = plan_column_mode(rows, col);
    if !matches!(base, ColMode::Plain) {
        return CsvColMode::Base(base);
    }
    let mut prefix: &str = rows[0].cells[col].as_ref();
    if prefix.len() < MIN_CSV_PREFIX_LEN {
        return CsvColMode::Base(ColMode::Plain);
    }
    for row in &rows[1..] {
        prefix = utf8_lcp(prefix, row.cells[col].as_ref());
        if prefix.len() < MIN_CSV_PREFIX_LEN {
            return CsvColMode::Base(ColMode::Plain);
        }
    }
    prefix = trim_mid_number_prefix(prefix, rows, col);
    if prefix.len() < MIN_CSV_PREFIX_LEN || !is_structured_csv_prefix(prefix) {
        return CsvColMode::Base(ColMode::Plain);
    }
    let esc_len = escape_cell(prefix).len();
    if emitted_row_count.saturating_mul(esc_len) > esc_len + 22 {
        let cow = match &rows[0].cells[col] {
            Cow::Borrowed(s) => Cow::Borrowed(&s[..prefix.len()]),
            Cow::Owned(_) => Cow::Owned(prefix.to_owned()),
        };
        CsvColMode::Prefix(cow)
    } else {
        CsvColMode::Base(ColMode::Plain)
    }
}

fn escape_csv_col_name(s: &str) -> Cow<'_, str> {
    if !s
        .bytes()
        .any(|b| matches!(b, b'\\' | b'\t' | b'\n' | b'\r' | b'=' | b'?' | b'^'))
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
            '^' => out.push_str("\\^"),
            other => out.push(other),
        }
    }
    Cow::Owned(out)
}

fn write_csv_cols_header(headers: &[Cow<'_, str>], modes: &[CsvColMode<'_>], out: &mut String) {
    out.push_str("cols: ");
    for (c, name) in headers.iter().enumerate() {
        if c > 0 {
            out.push('\t');
        }
        out.push_str(&escape_csv_col_name(name));
        match &modes[c] {
            CsvColMode::Base(ColMode::Plain) => {}
            CsvColMode::Base(ColMode::Constant(val)) => {
                out.push('=');
                out.push_str(&escape_cell(val));
            }
            CsvColMode::Base(ColMode::Default(val)) => {
                out.push_str("?=");
                out.push_str(&escape_cell(val));
            }
            CsvColMode::Prefix(prefix) => {
                out.push_str("^=");
                out.push_str(&escape_cell(prefix));
            }
        }
    }
    out.push('\n');
}

fn decode_csv_col_spec(spec: &str) -> Option<(Cow<'_, str>, CsvColMode<'_>)> {
    if !spec
        .bytes()
        .any(|b| matches!(b, b'\\' | b'\t' | b'\n' | b'\r' | b'=' | b'?' | b'^'))
    {
        return Some((Cow::Borrowed(spec), CsvColMode::Base(ColMode::Plain)));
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
                '^' => name.push('^'),
                _ => return None,
            },
            '=' => {
                let val = unescape_cell(&spec[idx + 1..])?;
                return Some((Cow::Owned(name), CsvColMode::Base(ColMode::Constant(val))));
            }
            '?' => {
                let rest = spec[idx + 1..].strip_prefix('=')?;
                let val = unescape_cell(rest)?;
                return Some((Cow::Owned(name), CsvColMode::Base(ColMode::Default(val))));
            }
            '^' => {
                let rest = spec[idx + 1..].strip_prefix('=')?;
                let prefix = unescape_cell(rest)?;
                if prefix.is_empty() {
                    return None;
                }
                return Some((Cow::Owned(name), CsvColMode::Prefix(prefix)));
            }
            '\t' | '\n' | '\r' => return None,
            other => name.push(other),
        }
    }
    Some((Cow::Owned(name), CsvColMode::Base(ColMode::Plain)))
}

fn encode_csv_row_into(
    cells: &[Cow<'_, str>],
    varying: &[usize],
    modes: &[CsvColMode<'_>],
    out: &mut String,
) {
    for (i, &c) in varying.iter().enumerate() {
        if i > 0 {
            out.push('\t');
        }
        let cell = cells[c].as_ref();
        match &modes[c] {
            CsvColMode::Base(ColMode::Plain) => out.push_str(&escape_cell(cell)),
            CsvColMode::Base(ColMode::Default(default_val)) => {
                if cell == default_val.as_ref() {
                    out.push('.');
                } else if cell == "." {
                    out.push_str("\\.");
                } else {
                    out.push_str(&escape_cell(cell));
                }
            }
            CsvColMode::Prefix(prefix) => {
                let suffix = cell.strip_prefix(prefix.as_ref()).unwrap_or(cell);
                out.push_str(&escape_cell(suffix));
            }
            CsvColMode::Base(ColMode::Constant(_)) => {
                unreachable!("constant columns are omitted from rows")
            }
        }
    }
}

fn decode_csv_row<'a>(line: &'a str, modes: &[CsvColMode<'a>]) -> Option<Vec<Cow<'a, str>>> {
    let mut parts = line.split('\t');
    let mut full_row = Vec::with_capacity(modes.len());
    for mode in modes {
        match mode {
            CsvColMode::Base(ColMode::Constant(val)) => full_row.push(val.clone()),
            CsvColMode::Base(ColMode::Plain) => {
                full_row.push(unescape_cell(parts.next()?)?);
            }
            CsvColMode::Base(ColMode::Default(default_val)) => {
                let part = parts.next()?;
                if part == "." {
                    full_row.push(default_val.clone());
                } else if part == "\\." {
                    full_row.push(Cow::Borrowed("."));
                } else {
                    full_row.push(unescape_cell(part)?);
                }
            }
            CsvColMode::Prefix(prefix) => {
                let suffix = unescape_cell(parts.next()?)?;
                let mut full = String::with_capacity(prefix.len() + suffix.len());
                full.push_str(prefix);
                full.push_str(&suffix);
                full_row.push(Cow::Owned(full));
            }
        }
    }
    if parts.next().is_some() {
        return None;
    }
    Some(full_row)
}

fn decode_csv_rows<'a, I: Iterator<Item = &'a str>>(
    lines: &mut I,
    row_count: usize,
    modes: &[CsvColMode<'a>],
    has_varying: bool,
) -> Option<Vec<Vec<Cow<'a, str>>>> {
    let mut rows = Vec::with_capacity(row_count);
    if !has_varying {
        let const_row: Vec<Cow<'_, str>> = modes
            .iter()
            .map(|m| match m {
                CsvColMode::Base(ColMode::Constant(v)) => v.clone(),
                _ => unreachable!(),
            })
            .collect();
        for _ in 0..row_count {
            rows.push(const_row.clone());
        }
    } else {
        for _ in 0..row_count {
            rows.push(decode_csv_row(lines.next()?, modes)?);
        }
    }
    Some(rows)
}

fn build_column_plan<'a>(csv: &'a ParsedCsv<'a>, emitted_row_count: usize) -> ColumnPlan<'a> {
    let ncols = csv.headers.len();
    let modes: Vec<CsvColMode<'a>> = (0..ncols)
        .map(|c| plan_csv_col_mode(&csv.rows, c, emitted_row_count))
        .collect();
    let varying: Vec<usize> = (0..ncols)
        .filter(|&c| !matches!(modes[c], CsvColMode::Base(ColMode::Constant(_))))
        .collect();
    let has_const = modes
        .iter()
        .any(|m| matches!(m, CsvColMode::Base(ColMode::Constant(_))));
    let has_default = modes
        .iter()
        .any(|m| matches!(m, CsvColMode::Base(ColMode::Default(_))));
    let has_prefix = modes.iter().any(|m| matches!(m, CsvColMode::Prefix(_)));

    let est_cols_len: usize = 7
        + csv.headers.iter().map(|h| h.len() + 1).sum::<usize>()
        + modes
            .iter()
            .map(|m| match m {
                CsvColMode::Base(ColMode::Plain) => 0,
                CsvColMode::Base(ColMode::Constant(v)) => v.len() + 1,
                CsvColMode::Base(ColMode::Default(v)) | CsvColMode::Prefix(v) => v.len() + 2,
            })
            .sum::<usize>();
    let mut cols_line = String::with_capacity(est_cols_len);
    write_csv_cols_header(&csv.headers, &modes, &mut cols_line);

    ColumnPlan {
        modes,
        varying,
        has_const,
        has_default,
        has_prefix,
        cols_line,
    }
}

fn encode_row(row: &ParsedRow<'_>, plan: &ColumnPlan<'_>) -> String {
    let est: usize = plan.varying.iter().map(|&c| row.cells[c].len() + 1).sum();
    let mut line = String::with_capacity(est);
    encode_csv_row_into(&row.cells, &plan.varying, &plan.modes, &mut line);
    line
}

fn tier1_legend_suffix(
    delim: Delim,
    has_varying: bool,
    has_const: bool,
    has_default: bool,
    has_prefix: bool,
) -> String {
    let mut out = String::new();
    if delim != Delim::Tab && has_varying {
        out.push_str(" · TSV");
    }
    let mut first_note = true;
    let mut push_note = |note: &str| {
        out.push_str(if first_note { " · " } else { ", " });
        first_note = false;
        out.push_str(note);
    };
    if has_const {
        push_note("col=V const");
    }
    if has_default {
        push_note("col?=V default (.=V)");
    }
    if has_prefix {
        push_note("col^=P prefix");
    }
    out
}

/// Attempts to render the full Tier 1 bijective lossless view, bailing out early
/// as soon as the output would exceed `budget`.
fn try_render_tier1(
    csv: &ParsedCsv<'_>,
    plan: &ColumnPlan<'_>,
    budget: usize,
    raw_len: usize,
) -> Option<String> {
    let has_varying = !plan.varying.is_empty();
    let suffix = tier1_legend_suffix(
        csv.delim,
        has_varying,
        plan.has_const,
        plan.has_default,
        plan.has_prefix,
    );
    let est_cap = if has_varying {
        raw_len.min(budget).max(plan.cols_line.len() + 96)
    } else {
        plan.cols_line.len() + 96
    };
    let mut out = String::with_capacity(est_cap);
    let _ = writeln!(
        out,
        "[{} {} rows × {} cols{suffix}]",
        csv.delim.label(),
        csv.rows.len(),
        csv.headers.len()
    );
    out.push_str(&plan.cols_line);
    if out.len() > budget {
        return None;
    }
    if has_varying {
        for row in &csv.rows {
            encode_csv_row_into(&row.cells, &plan.varying, &plan.modes, &mut out);
            out.push('\n');
            if out.len() > budget {
                return None;
            }
        }
    }
    Some(out)
}

fn decode_csv(view: &str) -> Option<DecodedCsv<'_>> {
    let mut lines = view.strip_suffix('\n')?.split('\n');

    // 1. Legend line: `[CSV 50 rows × 6 cols · TSV · col=V const, col?=V default (.=V), col^=P prefix]`
    let legend = lines.next()?;
    let inner = legend.strip_prefix('[')?.strip_suffix(']')?;
    let (delim, rest) = if let Some(r) = inner.strip_prefix("CSV; ") {
        (Delim::Semicolon, r)
    } else if let Some(r) = inner.strip_prefix("CSV ") {
        (Delim::Comma, r)
    } else {
        (Delim::Tab, inner.strip_prefix("TSV ")?)
    };
    let (rows_str, rest) = rest.split_once(" rows × ")?;
    if rows_str.is_empty() || !rows_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let row_count: usize = rows_str.parse().ok()?;
    if row_count < MIN_ROWS {
        return None;
    }
    let (cols_str, mut rest) = rest.split_once(" cols")?;
    if cols_str.is_empty() || !cols_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let col_count: usize = cols_str.parse().ok()?;
    if !(MIN_COLS..=MAX_COLS).contains(&col_count) {
        return None;
    }

    let has_tsv_flag = if let Some(after) = rest.strip_prefix(" · TSV") {
        rest = after;
        true
    } else {
        false
    };
    let (expect_const, expect_default, expect_prefix) = if rest.is_empty() {
        (false, false, false)
    } else {
        let mut notes = rest.strip_prefix(" · ")?;
        let mut c = false;
        let mut d = false;
        let mut p = false;
        if let Some(after) = notes.strip_prefix("col=V const") {
            c = true;
            notes = after.strip_prefix(", ").unwrap_or(after);
        }
        if let Some(after) = notes.strip_prefix("col?=V default (.=V)") {
            d = true;
            notes = after.strip_prefix(", ").unwrap_or(after);
        }
        if let Some(after) = notes.strip_prefix("col^=P prefix") {
            p = true;
            notes = after;
        }
        if !notes.is_empty() || (!c && !d && !p) {
            return None;
        }
        (c, d, p)
    };

    // 2. Schema line (`cols: ...`)
    let cols_line = lines.next()?.strip_prefix("cols: ")?;
    let mut headers = Vec::with_capacity(col_count);
    let mut modes = Vec::with_capacity(col_count);
    for spec in cols_line.split('\t') {
        let (name, mode) = decode_csv_col_spec(spec)?;
        headers.push(name);
        modes.push(mode);
    }
    if headers.len() != col_count {
        return None;
    }

    let has_const = modes
        .iter()
        .any(|m| matches!(m, CsvColMode::Base(ColMode::Constant(_))));
    let has_default = modes
        .iter()
        .any(|m| matches!(m, CsvColMode::Base(ColMode::Default(_))));
    let has_prefix = modes.iter().any(|m| matches!(m, CsvColMode::Prefix(_)));
    if has_const != expect_const || has_default != expect_default || has_prefix != expect_prefix {
        return None;
    }

    let has_varying = modes
        .iter()
        .any(|m| !matches!(m, CsvColMode::Base(ColMode::Constant(_))));
    let expect_tsv_flag = delim != Delim::Tab && has_varying;
    if has_tsv_flag != expect_tsv_flag {
        return None;
    }

    // 3. Exact `row_count` data rows
    let rows = decode_csv_rows(&mut lines, row_count, &modes, has_varying)?;

    // Reject trailing garbage lines.
    if lines.next().is_some() {
        return None;
    }

    Some(DecodedCsv {
        delim,
        headers,
        rows,
    })
}

fn verify_round_trip(csv: &ParsedCsv<'_>, rendered: &str) -> bool {
    let Some(decoded) = decode_csv(rendered) else {
        return false;
    };
    if decoded.delim != csv.delim
        || decoded.headers != csv.headers
        || decoded.rows.len() != csv.rows.len()
    {
        return false;
    }
    decoded
        .rows
        .iter()
        .zip(&csv.rows)
        .all(|(dec, orig)| dec == &orig.cells)
}

// ---------------------------------------------------------------------------
// Type inference & Tier 2 bounded schema + summary preview
// ---------------------------------------------------------------------------

fn classify_missing(cell: &str) -> MissingKind {
    let t = cell.trim();
    if t.is_empty() {
        MissingKind::Empty
    } else if is_null_token(t) {
        MissingKind::NullToken
    } else {
        MissingKind::Present
    }
}

fn is_null_token(t: &str) -> bool {
    t == "\\N" || any_eq_ascii_ci(t, &["null", "na", "n/a", "none", "nan"])
}

fn is_bool_value(t: &str) -> bool {
    any_eq_ascii_ci(t, &["true", "false", "yes", "no"])
}

fn parse_int_value(t: &str) -> Option<i64> {
    if t.is_empty() {
        return None;
    }
    let digits = t
        .strip_prefix('-')
        .or_else(|| t.strip_prefix('+'))
        .unwrap_or(t);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    // Preserve leading-zero identifiers (ZIP codes, padded IDs) as strings.
    if digits.len() > 1 && digits.starts_with('0') {
        return None;
    }
    t.parse::<i64>().ok()
}

fn parse_float_value(t: &str) -> Option<f64> {
    if t.is_empty() {
        return None;
    }
    let unsigned = t
        .strip_prefix('-')
        .or_else(|| t.strip_prefix('+'))
        .unwrap_or(t);
    let b = unsigned.as_bytes();
    if b.is_empty() {
        return None;
    }
    // Reject leading-zero multi-digit integer part like `001.5` or `0042`.
    if b.len() >= 2 && b[0] == b'0' && b[1].is_ascii_digit() {
        return None;
    }
    t.parse::<f64>().ok().filter(|v| v.is_finite())
}

fn parse_2_digits(b: &[u8]) -> Option<u32> {
    if b.len() == 2 && b[0].is_ascii_digit() && b[1].is_ascii_digit() {
        Some(u32::from(b[0] - b'0') * 10 + u32::from(b[1] - b'0'))
    } else {
        None
    }
}

fn is_date_value(t: &str) -> bool {
    let b = t.as_bytes();
    if b.len() < 10 || b.len() > 35 {
        return false;
    }
    if !b[0..4].iter().all(u8::is_ascii_digit) {
        return false;
    }
    let sep = b[4];
    if sep != b'-' && sep != b'/' {
        return false;
    }
    let Some(month) = parse_2_digits(&b[5..7]) else {
        return false;
    };
    if !(1..=12).contains(&month) || b[7] != sep {
        return false;
    }
    let Some(day) = parse_2_digits(&b[8..10]) else {
        return false;
    };
    if !(1..=31).contains(&day) {
        return false;
    }
    if b.len() == 10 {
        return true;
    }
    if sep != b'-' || (b[10] != b'T' && b[10] != b' ') {
        return false;
    }
    // `HH:MM`
    if b.len() < 16 || b[13] != b':' {
        return false;
    }
    let Some(hour) = parse_2_digits(&b[11..13]) else {
        return false;
    };
    let Some(minute) = parse_2_digits(&b[14..16]) else {
        return false;
    };
    if hour > 23 || minute > 59 {
        return false;
    }
    let mut i = 16usize;
    // Optional `:SS`
    if i < b.len() && b[i] == b':' {
        if i + 3 > b.len() {
            return false;
        }
        let Some(sec) = parse_2_digits(&b[i + 1..i + 3]) else {
            return false;
        };
        if sec > 60 {
            return false;
        }
        i += 3;
        // Optional `.fractional`
        if i < b.len() && (b[i] == b'.' || b[i] == b',') {
            i += 1;
            let frac_start = i;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            if i == frac_start || i - frac_start > 9 {
                return false;
            }
        }
    }
    if i == b.len() {
        return true;
    }
    // Optional timezone `Z` / `z` / `[+-]HH:?MM`
    if (b[i] == b'Z' || b[i] == b'z') && i + 1 == b.len() {
        return true;
    }
    if b[i] == b'+' || b[i] == b'-' {
        let rest = &b[i + 1..];
        let (hh, mm) = if rest.len() == 5 && rest[2] == b':' {
            (&rest[0..2], &rest[3..5])
        } else if rest.len() == 4 {
            (&rest[0..2], &rest[2..4])
        } else {
            return false;
        };
        let Some(tz_h) = parse_2_digits(hh) else {
            return false;
        };
        let Some(tz_m) = parse_2_digits(mm) else {
            return false;
        };
        return tz_h <= 23 && tz_m <= 59;
    }
    false
}

fn sanitize_schema_val(s: &str) -> String {
    let mut cleaned = String::with_capacity(s.len().min(MAX_SCHEMA_VAL_CHARS + 4));
    let mut truncated = false;
    for (count, c) in s.chars().enumerate() {
        if count >= MAX_SCHEMA_VAL_CHARS {
            truncated = true;
            break;
        }
        match c {
            '\t' => cleaned.push_str("\\t"),
            '\n' => cleaned.push_str("\\n"),
            '\r' => cleaned.push_str("\\r"),
            other => cleaned.push(other),
        }
    }
    if truncated {
        cleaned.push('…');
    }
    cleaned
}

fn format_column_summary(csv: &ParsedCsv<'_>, col: usize) -> String {
    let n = csv.rows.len();
    let name = csv.headers[col].as_ref();

    let mut counts: HashMap<&str, usize> = HashMap::with_capacity(n.min(64));
    let mut empty_count = 0usize;
    let mut null_token_count = 0usize;
    let mut non_missing = 0usize;

    let mut all_int = true;
    let mut all_float = true;
    let mut all_bool_tf = true;
    let mut all_bool_yn = true;
    let mut all_date = true;

    let mut min_int = i64::MAX;
    let mut max_int = i64::MIN;
    let mut min_float: Option<(f64, &str)> = None;
    let mut max_float: Option<(f64, &str)> = None;
    let mut min_date: Option<&str> = None;
    let mut max_date: Option<&str> = None;
    let mut date_sep: Option<u8> = None;
    let mut date_same_sep = true;

    for r in &csv.rows {
        let cell = r.cells[col].as_ref();
        *counts.entry(cell).or_insert(0) += 1;
        match classify_missing(cell) {
            MissingKind::Empty => {
                empty_count += 1;
                continue;
            }
            MissingKind::NullToken => {
                null_token_count += 1;
                continue;
            }
            MissingKind::Present => {}
        }
        non_missing += 1;
        let t = cell.trim();

        if all_bool_tf && !(t.eq_ignore_ascii_case("true") || t.eq_ignore_ascii_case("false")) {
            all_bool_tf = false;
        }
        if all_bool_yn && !(t.eq_ignore_ascii_case("yes") || t.eq_ignore_ascii_case("no")) {
            all_bool_yn = false;
        }
        if all_int {
            if let Some(v) = parse_int_value(t) {
                min_int = min_int.min(v);
                max_int = max_int.max(v);
            } else {
                all_int = false;
            }
        }
        if all_float {
            if let Some(v) = parse_float_value(t) {
                if min_float.is_none_or(|(cur, _)| v.total_cmp(&cur).is_lt()) {
                    min_float = Some((v, t));
                }
                if max_float.is_none_or(|(cur, _)| v.total_cmp(&cur).is_gt()) {
                    max_float = Some((v, t));
                }
            } else {
                all_float = false;
            }
        }
        if all_date {
            if is_date_value(t) {
                let sep = t.as_bytes()[4];
                if let Some(prev) = date_sep {
                    if prev != sep {
                        date_same_sep = false;
                    }
                } else {
                    date_sep = Some(sep);
                }
                if min_date.is_none_or(|cur| t < cur) {
                    min_date = Some(t);
                }
                if max_date.is_none_or(|cur| t > cur) {
                    max_date = Some(t);
                }
            } else {
                all_date = false;
            }
        }
    }

    let col_type = if non_missing == 0 {
        ColType::Str
    } else if all_bool_tf || all_bool_yn {
        ColType::Bool
    } else if all_int {
        ColType::Int
    } else if all_float {
        ColType::Float
    } else if all_date {
        ColType::Date
    } else {
        ColType::Str
    };

    let missing_total = empty_count + null_token_count;
    let missing_tag = if missing_total == 0 {
        None
    } else if null_token_count == 0 {
        Some(format!("empty={empty_count}"))
    } else {
        Some(format!("null={missing_total}"))
    };

    let mut ranked: Vec<(&str, usize)> = counts.into_iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));

    let distinct = ranked.len();
    let (top_val, top_count) = ranked[0];

    let safe_name = sanitize_schema_val(name);
    let mut line = format!("  {safe_name} ({}): ", col_type.label());
    let mut parts: Vec<String> = Vec::with_capacity(4);

    if distinct == 1 {
        if top_val.is_empty() {
            parts.push(format!("{safe_name}= (all empty)"));
        } else {
            parts.push(format!("{safe_name}={}", sanitize_schema_val(top_val)));
        }
    } else {
        let is_majority =
            !top_val.is_empty() && top_count.saturating_mul(10) >= n.saturating_mul(7);
        if is_majority {
            let pct = ((top_count * 100 + n / 2) / n).min(99);
            parts.push(format!(
                "{safe_name}?={} {pct}%",
                sanitize_schema_val(top_val)
            ));
        }

        match col_type {
            ColType::Int => {
                if non_missing > 0 {
                    parts.push(format!("{min_int}..{max_int}"));
                }
                if distinct <= MAX_CATEGORICAL_DISTINCT && !is_majority {
                    parts.push(format!("{distinct} distinct"));
                }
            }
            ColType::Float => {
                if let (Some((_, lo)), Some((_, hi))) = (min_float, max_float) {
                    parts.push(format!("{lo}..{hi}"));
                }
            }
            ColType::Date => {
                if date_same_sep && let (Some(lo), Some(hi)) = (min_date, max_date) {
                    parts.push(format!("{lo}..{hi}"));
                } else {
                    parts.push(format!("{distinct} distinct"));
                }
            }
            ColType::Bool => {
                if !is_majority {
                    parts.push(format_top_values(&ranked, MAX_TOP_VALUES, true));
                }
            }
            ColType::Str => {
                if distinct <= MAX_CATEGORICAL_DISTINCT && distinct < n {
                    parts.push(format!(
                        "{distinct} distinct [{}]",
                        format_top_values(&ranked, MAX_TOP_VALUES, false)
                    ));
                } else if distinct == n {
                    parts.push(format!("{distinct} unique"));
                } else if ranked[0].1 >= 2 {
                    parts.push(format!(
                        "{distinct} distinct, top [{}]",
                        format_top_values(&ranked, 3, false)
                    ));
                } else {
                    parts.push(format!("{distinct} distinct"));
                }
            }
        }

        // For majority columns with low cardinality, also surface the distribution.
        if is_majority && col_type != ColType::Str && distinct <= MAX_CATEGORICAL_DISTINCT {
            parts.push(format!(
                "{distinct} distinct [{}]",
                format_top_values(&ranked, MAX_TOP_VALUES, false)
            ));
        }

        if let Some(tag) = missing_tag {
            parts.push(tag);
        }
    }

    line.push_str(&parts.join(", "));
    line.push('\n');
    line
}

fn format_top_values(ranked: &[(&str, usize)], limit: usize, skip_empty: bool) -> String {
    let mut items: Vec<String> = Vec::with_capacity(limit + 1);
    let mut shown = 0usize;
    let mut total_eligible = 0usize;
    for &(val, count) in ranked {
        if skip_empty && val.is_empty() {
            continue;
        }
        total_eligible += 1;
        if shown < limit {
            let label = if val.is_empty() {
                String::from("<empty>")
            } else {
                sanitize_schema_val(val)
            };
            items.push(format!("{label}:{count}"));
            shown += 1;
        }
    }
    if total_eligible > shown {
        items.push(format!("+{} more", total_eligible - shown));
    }
    items.join(", ")
}

fn is_csv_status_header(header: &str) -> bool {
    any_eq_ascii_ci(
        header.trim(),
        &[
            "status",
            "state",
            "health",
            "result",
            "level",
            "severity",
            "phase",
            "conclusion",
            "condition",
            "outcome",
            "error",
            "code",
        ],
    )
}

fn is_csv_healthy_token(val: &str) -> bool {
    any_eq_ascii_ci(
        val.trim(),
        &[
            "running",
            "healthy",
            "ok",
            "active",
            "pass",
            "passed",
            "ready",
            "success",
            "succeeded",
            "true",
            "up",
            "open",
            "online",
            "normal",
            "completed",
            "200",
        ],
    )
}

fn is_csv_anomaly_token(val: &str) -> bool {
    let t = val.trim();
    if t.is_empty() {
        return false;
    }
    if any_eq_ascii_ci(
        t,
        &[
            "error",
            "err",
            "fail",
            "failed",
            "failing",
            "failure",
            "fatal",
            "panic",
            "critical",
            "crit",
            "crash",
            "crashloopbackoff",
            "oomkilled",
            "imagepullbackoff",
            "evicted",
            "unhealthy",
            "degraded",
            "warn",
            "warning",
            "timeout",
            "timed_out",
            "down",
            "aborted",
            "killed",
            "rejected",
            "denied",
            "exception",
        ],
    ) {
        return true;
    }
    if t.len() == 3 && t.starts_with('5') && t.bytes().all(|b| b.is_ascii_digit()) {
        return true;
    }
    starts_with_ascii_ci(t, "err") || starts_with_ascii_ci(t, "fail")
}

/// Find omitted middle rows whose anomaly `(col, value)` does not already appear
/// in the emitted head or tail sample rows, returning up to `MAX_TIER2_NOTABLE`
/// distinct-category rows with exact 1-based physical line ranges.
fn hidden_middle_anomalies(
    csv: &ParsedCsv<'_>,
    plan: &ColumnPlan<'_>,
    head_k: usize,
    tail_m: usize,
) -> Vec<usize> {
    let n = csv.rows.len();
    let mid_end = n.saturating_sub(tail_m);
    if head_k >= mid_end {
        return Vec::new();
    }
    let ncols = csv.headers.len();
    let status_cols: Vec<bool> = (0..ncols)
        .map(|c| {
            is_csv_status_header(&csv.headers[c])
                || matches!(&plan.modes[c], CsvColMode::Base(ColMode::Default(d)) if is_csv_healthy_token(d))
        })
        .collect();
    if !status_cols.iter().any(|&s| s) {
        return Vec::new();
    }

    let mut seen_in_sample: HashSet<(usize, &str)> = HashSet::new();
    let sample_indices = (0..head_k).chain(mid_end..n);
    for idx in sample_indices {
        let row = &csv.rows[idx];
        for (c, cell) in row.cells.iter().enumerate() {
            if !status_cols[c] {
                continue;
            }
            let is_default = matches!(
                &plan.modes[c],
                CsvColMode::Base(ColMode::Default(d)) if d.as_ref() == cell.as_ref()
            );
            if !is_default && is_csv_anomaly_token(cell) {
                seen_in_sample.insert((c, cell.trim()));
            }
        }
    }

    let mut chosen: Vec<usize> = Vec::with_capacity(MAX_TIER2_NOTABLE);
    for idx in head_k..mid_end {
        let row = &csv.rows[idx];
        let mut adds_hidden = false;
        for (c, cell) in row.cells.iter().enumerate() {
            if !status_cols[c] {
                continue;
            }
            let is_default = matches!(
                &plan.modes[c],
                CsvColMode::Base(ColMode::Default(d)) if d.as_ref() == cell.as_ref()
            );
            if !is_default && is_csv_anomaly_token(cell) && seen_in_sample.insert((c, cell.trim()))
            {
                adds_hidden = true;
            }
        }
        if adds_hidden {
            chosen.push(idx);
            if chosen.len() >= MAX_TIER2_NOTABLE {
                break;
            }
        }
    }
    chosen
}

fn sample_header_line(has_const: bool, has_default: bool, has_prefix: bool) -> String {
    let mut out = String::from("sample (TSV");
    let mut first = true;
    let mut push = |note: &str| {
        out.push_str(if first { "; " } else { ", " });
        first = false;
        out.push_str(note);
    };
    if has_const {
        push("col=V const");
    }
    if has_default {
        push("col?=V default (.=V)");
    }
    if has_prefix {
        push("col^=P prefix");
    }
    out.push_str("):\n");
    out
}

fn render_tier2(csv: &ParsedCsv<'_>, budget: usize) -> Option<String> {
    let n = csv.rows.len();
    if n < 2 {
        return None;
    }

    let max_head = MAX_TIER2_HEAD.min(n - 1);
    let max_tail = MAX_TIER2_TAIL.min(n - 1);
    let expected_sample_rows = (max_head + max_tail).min(n - 1);
    let plan = build_column_plan(csv, expected_sample_rows);
    if plan.varying.is_empty() {
        return None;
    }

    let header_line = format!(
        "[{} {} rows × {} cols · exact data in full log]\n",
        csv.delim.label(),
        n,
        csv.headers.len()
    );

    let sample_header = sample_header_line(plan.has_const, plan.has_default, plan.has_prefix);

    // Lazily encode only the candidate head and tail sample rows, verifying every
    // encoded sample row round-trips back to its exact original cells.
    let mut head_rows = Vec::with_capacity(max_head);
    for row in &csv.rows[..max_head] {
        let enc = encode_row(row, &plan);
        if decode_csv_row(&enc, &plan.modes).as_deref() != Some(row.cells.as_slice()) {
            return None;
        }
        head_rows.push(enc);
    }

    let mut tail_rows = Vec::with_capacity(max_tail);
    for row in &csv.rows[n - max_tail..] {
        let enc = encode_row(row, &plan);
        if decode_csv_row(&enc, &plan.modes).as_deref() != Some(row.cells.as_slice()) {
            return None;
        }
        tail_rows.push(enc);
    }

    let sample_prefix_len = sample_header.len() + plan.cols_line.len();
    let row0_bytes = head_rows[0].len() + 1;
    let last_row_bytes = tail_rows[max_tail - 1].len() + 1;

    let min_elision_1_1 = if n >= 3 {
        elision_line_len(n - 2, csv.rows[1].line_no, csv.row_end_lines[n - 2])
    } else {
        usize::MAX / 4
    };
    let min_elision_1_0 = elision_line_len(n - 1, csv.rows[1].line_no, csv.row_end_lines[n - 1]);

    let min_sample_1_1 = sample_prefix_len + row0_bytes + min_elision_1_1 + last_row_bytes;
    let min_sample_1_0 = sample_prefix_len + row0_bytes + min_elision_1_0;
    let min_sample_needed = if n >= 3 && header_line.len() + min_sample_1_1 <= budget {
        min_sample_1_1
    } else if header_line.len() + min_sample_1_0 <= budget {
        min_sample_1_0
    } else {
        return None;
    };

    // Build per-column schema lines, staying within remaining budget so sample rows always fit.
    let schema_budget = budget.saturating_sub(header_line.len() + min_sample_needed);
    let schema_lines: Vec<String> = (0..csv.headers.len())
        .map(|c| format_column_summary(csv, c))
        .collect();
    let total_schema_bytes: usize =
        "schema:\n".len() + schema_lines.iter().map(String::len).sum::<usize>();
    let schema_block = if total_schema_bytes <= schema_budget {
        let mut s = String::with_capacity(total_schema_bytes);
        s.push_str("schema:\n");
        for l in &schema_lines {
            s.push_str(l);
        }
        s
    } else if schema_budget > "schema:\n".len() + 32 {
        let mut s = String::with_capacity(schema_budget);
        s.push_str("schema:\n");
        let mut included = 0usize;
        for (idx, l) in schema_lines.iter().enumerate() {
            let remaining_cols = schema_lines.len() - idx - 1;
            let more_len = if remaining_cols > 0 {
                "  ... + more columns\n".len() + decimal_digits(remaining_cols)
            } else {
                0
            };
            if s.len() + l.len() + more_len <= schema_budget {
                s.push_str(l);
                included += 1;
            } else {
                let omitted_cols = schema_lines.len() - included;
                let _ = writeln!(s, "  ... +{omitted_cols} more columns");
                break;
            }
        }
        if included == 0 {
            s.clear();
        }
        s
    } else {
        String::new()
    };

    let fixed_bytes = header_line.len() + schema_block.len() + sample_prefix_len;

    let total_for = |head_k: usize, tail_m: usize, head_bytes: usize, tail_bytes: usize| -> usize {
        let omitted = n - (head_k + tail_m);
        let first_line = csv.rows[head_k].line_no;
        let last_line = csv.row_end_lines[n - tail_m - 1];
        let elision_len = elision_line_len(omitted, first_line, last_line);
        fixed_bytes + head_bytes + elision_len + tail_bytes
    };

    let (mut head_k, mut tail_m, mut head_bytes, mut tail_bytes) =
        if n >= 3 && total_for(1, 1, row0_bytes, last_row_bytes) <= budget {
            (1, 1, row0_bytes, last_row_bytes)
        } else if total_for(1, 0, row0_bytes, 0) <= budget {
            (1, 0, row0_bytes, 0)
        } else {
            return None;
        };

    // Greedily grow head and tail in ~2:1 ratio up to (MAX_TIER2_HEAD, MAX_TIER2_TAIL)
    // while keeping >= 1 row omitted.
    while head_k + tail_m + 1 < n && (head_k < max_head || tail_m < max_tail) {
        let can_head = head_k < max_head;
        let can_tail = tail_m < max_tail;
        let prefer_head = can_head && (!can_tail || head_k <= tail_m * 2);

        let try_head = |hk: usize, tm: usize, hb: usize, tb: usize| -> Option<usize> {
            if hk >= max_head {
                return None;
            }
            let next_bytes = head_rows[hk].len() + 1;
            (total_for(hk + 1, tm, hb + next_bytes, tb) <= budget).then_some(next_bytes)
        };
        let try_tail = |hk: usize, tm: usize, hb: usize, tb: usize| -> Option<usize> {
            if tm >= max_tail {
                return None;
            }
            let next_bytes = tail_rows[max_tail - tm - 1].len() + 1;
            (total_for(hk, tm + 1, hb, tb + next_bytes) <= budget).then_some(next_bytes)
        };

        if prefer_head {
            if let Some(add) = try_head(head_k, tail_m, head_bytes, tail_bytes) {
                head_k += 1;
                head_bytes += add;
            } else if let Some(add) = try_tail(head_k, tail_m, head_bytes, tail_bytes) {
                tail_m += 1;
                tail_bytes += add;
            } else {
                break;
            }
        } else if let Some(add) = try_tail(head_k, tail_m, head_bytes, tail_bytes) {
            tail_m += 1;
            tail_bytes += add;
        } else if let Some(add) = try_head(head_k, tail_m, head_bytes, tail_bytes) {
            head_k += 1;
            head_bytes += add;
        } else {
            break;
        }
    }

    let omitted = n - (head_k + tail_m);
    let first_line = csv.rows[head_k].line_no;
    let last_line = csv.row_end_lines[n - tail_m - 1];

    // Surface hidden middle anomaly rows (not already visible in head/tail) with
    // exact 1-based `[stdout:L]` pointers when they fit inside remaining budget.
    let base_len = total_for(head_k, tail_m, head_bytes, tail_bytes);
    let mut notable_block = String::new();
    let hidden = hidden_middle_anomalies(csv, &plan, head_k, tail_m);
    if !hidden.is_empty() {
        let mut remaining = budget.saturating_sub(base_len);
        let title = "notable (hidden anomaly rows):\n";
        if remaining > title.len() {
            let mut buf = String::new();
            for row_idx in hidden {
                let row = &csv.rows[row_idx];
                let enc = encode_row(row, &plan);
                if decode_csv_row(&enc, &plan.modes).as_deref() != Some(row.cells.as_slice()) {
                    continue;
                }
                let start_l = row.line_no;
                let end_l = csv.row_end_lines[row_idx];
                let entry = if start_l == end_l {
                    format!("[stdout:{start_l}] {enc}\n")
                } else {
                    format!("[stdout:{start_l}-{end_l}] {enc}\n")
                };
                let needed = if buf.is_empty() {
                    title.len() + entry.len()
                } else {
                    entry.len()
                };
                if needed <= remaining {
                    if buf.is_empty() {
                        buf.push_str(title);
                        remaining -= title.len();
                    }
                    buf.push_str(&entry);
                    remaining -= entry.len();
                }
            }
            notable_block = buf;
        }
    }

    let mut out = String::with_capacity(budget.min(base_len + notable_block.len() + 32));
    out.push_str(&header_line);
    out.push_str(&schema_block);
    out.push_str(&sample_header);
    out.push_str(&plan.cols_line);
    for row in &head_rows[..head_k] {
        out.push_str(row);
        out.push('\n');
    }
    out.push_str(&elision_line(omitted, first_line, last_line));
    for row in &tail_rows[max_tail - tail_m..] {
        out.push_str(row);
        out.push('\n');
    }
    out.push_str(&notable_block);

    (out.len() <= budget).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tier1_realistic_50_row_csv_round_trips_losslessly() {
        let mut csv = String::from(
            "\"id\",\"service\",\"env\",\"region\",\"status\",\"customer\",\"latency_ms\",\"amount_usd\"\n",
        );
        let regions = ["us-east-1", "eu-west-1", "us-west-2", "ap-south-1"];
        for i in 1..=50 {
            let status = match i {
                12 => "timeout",
                27 => ".",
                39 => "error",
                45 => "",
                _ => "ok",
            };
            let customer = if i % 7 == 0 {
                format!("\"Smith, Alice \"\"VIP\"\" #{i}\"")
            } else {
                format!("\"customer_{i:03}\"")
            };
            let region = regions[i % regions.len()];
            let latency = 10 + (i * 7) % 180;
            let amount = format!("{:.2}", 9.5 + (i as f64) * 3.25);
            let _ = writeln!(
                csv,
                "\"{i}\",\"orders-api\",\"production\",\"{region}\",\"{status}\",{customer},\"{latency}\",\"{amount}\""
            );
        }

        let parsed = parse_csv(&csv).expect("should parse 50-row RFC 4180 CSV");
        assert_eq!(parsed.delim, Delim::Comma);
        assert_eq!(parsed.headers.len(), 8);
        assert_eq!(parsed.rows.len(), 50);

        let compacted = format(&csv, 8192).expect("expected Tier 1 compaction");
        assert!(
            compacted
                .starts_with("[CSV 50 rows × 8 cols · TSV · col=V const, col?=V default (.=V)]\n"),
            "{compacted}"
        );
        assert!(
            !compacted.contains("exact data in full log"),
            "50-row CSV should use lossless Tier 1:\n{compacted}"
        );
        assert!(
            compacted.contains("service=orders-api") && compacted.contains("env=production"),
            "expected hoisted constants:\n{compacted}"
        );
        assert!(
            compacted.contains("status?=ok"),
            "expected hoisted majority default:\n{compacted}"
        );
        assert!(
            compacted.contains("\\."),
            "expected literal `.` escaped as `\\.`:\n{compacted}"
        );
        assert!(
            compacted.contains("Smith, Alice \"VIP\" #7"),
            "expected stripped RFC 4180 quoting:\n{compacted}"
        );
        assert!(
            compacted.len() * 10 < csv.len() * 6,
            "expected >40% lossless reduction: raw={}, compacted={}",
            csv.len(),
            compacted.len()
        );

        let decoded = decode_csv(&compacted).expect("Tier 1 must decode bijectively");
        assert_eq!(decoded.delim, Delim::Comma);
        assert_eq!(decoded.headers, parsed.headers);
        assert_eq!(decoded.rows.len(), 50);
        for (i, (dec, orig)) in decoded.rows.iter().zip(&parsed.rows).enumerate() {
            assert_eq!(dec, &orig.cells, "row {i} mismatch");
        }
    }

    #[test]
    fn tier2_realistic_1000_row_100kb_csv_achieves_over_95_percent_reduction() {
        let mut csv = String::from(
            "id,timestamp,service,env,region,status,active,latency_ms,amount_usd,request_note\n",
        );
        let regions = ["us-east-1", "eu-west-1", "us-west-2", "ap-south-1"];
        for i in 1..=1000usize {
            let hour = (i / 60) % 24;
            let min = i % 60;
            let region = regions[i % regions.len()];
            let status = if i % 25 == 0 {
                "timeout"
            } else if i % 50 == 1 {
                "err"
            } else {
                "ok"
            };
            let active = if i % 3 == 0 { "false" } else { "true" };
            let latency = if i % 100 == 0 {
                String::new()
            } else {
                format!("{}", 4 + (i * 19) % 1847)
            };
            let amount = format!("{:.2}", 0.99 + ((i % 200) as f64) * 2.50);
            let note = format!("checkout_trace_span_{i:06}_shard_{}", i % 16);
            let _ = writeln!(
                csv,
                "{i},2026-01-01T{hour:02}:{min:02}:00Z,checkout,prod,{region},{status},{active},{latency},{amount},{note}"
            );
        }
        assert!(
            csv.len() >= 95_000,
            "expected ~100 KB CSV fixture, got {} bytes",
            csv.len()
        );

        let view = format(&csv, 4096).expect("expected Tier 2 schema + summary preview");
        assert!(view.len() <= 4096, "view.len()={}", view.len());
        assert!(
            view.len() * 20 < csv.len(),
            "expected >95% reduction: raw={}, view={}\n{view}",
            csv.len(),
            view.len()
        );

        assert!(
            view.starts_with("[CSV 1000 rows × 10 cols · exact data in full log]\n"),
            "{view}"
        );
        // Column types
        assert!(view.contains("id (int): 1..1000"), "{view}");
        assert!(
            view.contains("timestamp (date): 2026-01-01T00:01:00Z..2026-01-01T16:40:00Z"),
            "{view}"
        );
        assert!(view.contains("service (str): service=checkout"), "{view}");
        assert!(view.contains("env (str): env=prod"), "{view}");
        assert!(view.contains("region (str): 4 distinct ["), "{view}");
        assert!(view.contains("status (str): status?=ok 94%"), "{view}");
        assert!(view.contains("active (bool):"), "{view}");
        assert!(
            view.contains("latency_ms (int):") && view.contains("empty=10"),
            "{view}"
        );
        assert!(view.contains("amount_usd (float): 0.99..498.49"), "{view}");

        // Sample rows + exact 1-based line range `[stdout:A-B]`
        // Header is line 1; 8 head rows are lines 2..=9; 4 tail rows are lines 998..=1001.
        // Omitted middle rows are 988 rows at lines 10..=997.
        assert!(
            view.contains("... 988 rows omitted [stdout:10-997] ..."),
            "{view}"
        );
        let raw_lines: Vec<&str> = csv.lines().collect();
        assert!(raw_lines[9].starts_with("9,"));
        assert!(raw_lines[996].starts_with("996,"));
        assert!(
            view.contains("1000\t"),
            "expected last row in tail:\n{view}"
        );

        // Even with a generous budget, Tier 2 stays concise (>95% reduction).
        let generous = format(&csv, 16_384).expect("expected concise Tier 2");
        assert!(
            generous.len() * 20 < csv.len(),
            "expected >95% reduction even with 16 KB budget: raw={}, view={}",
            csv.len(),
            generous.len()
        );
    }

    #[test]
    fn tsv_with_constants_majority_quoted_commas_escapes_empties_and_literal_dot() {
        let mut tsv = String::from("id\tcluster\ttier\tlocation\tquote_note\textra\n");
        for i in 1..=20 {
            let tier = match i {
                3 => ".",
                7 => "\\.",
                11 => "",
                15 => "enterprise",
                _ => "standard",
            };
            let location = match i % 3 {
                0 => "\"Austin, TX\"",
                1 => "\"London, UK\"",
                _ => "\"Tokyo, JP\"",
            };
            let note = match i {
                4 => "\"Say \"\"hello\"\" now\"",
                8 => "\"col\twith\ttab\"",
                12 => "",
                _ => "plain_note",
            };
            let extra = if i % 5 == 0 { "" } else { "v1" };
            let _ = writeln!(
                tsv,
                "{i}\tprod-us-east-1\t{tier}\t{location}\t{note}\t{extra}"
            );
        }

        let parsed = parse_csv(&tsv).expect("should parse TSV");
        assert_eq!(parsed.delim, Delim::Tab);
        assert_eq!(parsed.rows.len(), 20);
        assert_eq!(parsed.rows[0].cells[3], "London, UK");
        assert_eq!(parsed.rows[3].cells[4], "Say \"hello\" now");
        assert_eq!(parsed.rows[7].cells[4], "col\twith\ttab");
        assert_eq!(parsed.rows[4].cells[5], "");

        let view = format(&tsv, 8192).expect("expected Tier 1 TSV compaction");
        assert!(view.starts_with("[TSV 20 rows × 6 cols"), "{view}");
        assert!(view.contains("cluster=prod-us-east-1"), "{view}");
        assert!(view.contains("tier?=standard"), "{view}");
        assert!(view.contains("\\."), "{view}");
        assert!(view.contains("\\\\."), "{view}");
        assert!(view.contains("col\\twith\\ttab"), "{view}");

        let decoded = decode_csv(&view).expect("TSV Tier 1 must decode bijectively");
        assert_eq!(decoded.delim, Delim::Tab);
        assert_eq!(decoded.headers, parsed.headers);
        for (i, (dec, orig)) in decoded.rows.iter().zip(&parsed.rows).enumerate() {
            assert_eq!(dec, &orig.cells, "TSV row {i} mismatch");
        }
    }

    #[test]
    fn edge_cases_all_constant_single_varying_with_empties_and_crlf() {
        // 1. All constant columns -> 0 data lines, exact bijective decode.
        let mut all_const = String::from("service,env,region\n");
        for _ in 0..15 {
            all_const.push_str("billing-service,production,us-east-1\n");
        }
        let view = format(&all_const, 4096).expect("all-constant CSV compacts");
        assert!(
            view.starts_with("[CSV 15 rows × 3 cols · col=V const]\n"),
            "{view}"
        );
        assert_eq!(view.lines().count(), 2, "{view}");
        let decoded = decode_csv(&view).expect("all-constant decodes");
        assert_eq!(decoded.rows.len(), 15);
        assert!(
            decoded
                .rows
                .iter()
                .all(|r| r == &["billing-service", "production", "us-east-1"])
        );

        // 2. Single varying column with empty first, middle, and last cells + CRLF.
        let mut one_var = String::from("service,env,notes\r\n");
        for i in 0..12 {
            let note = match i {
                0 | 5 | 11 => "",
                _ => "note_text",
            };
            let _ = write!(one_var, "billing-service,production,{note}\r\n");
        }
        let view = format(&one_var, 4096).expect("single-varying CSV compacts");
        let decoded = decode_csv(&view).expect("single-varying CSV decodes");
        assert_eq!(decoded.rows.len(), 12);
        assert_eq!(decoded.rows[0][2], "");
        assert_eq!(decoded.rows[5][2], "");
        assert_eq!(decoded.rows[11][2], "");
        assert_eq!(decoded.rows[1][2], "note_text");
    }

    #[test]
    fn adversarial_non_csv_inputs_return_none() {
        // 1. Rust source code with uniform commas
        let rust_code = "\
fn add(a: i32, b: i32) -> i32 {
    let (x, y) = (a, b);
    let (p, q) = (x + 1, y + 1);
    let (r, s) = (p + 2, q + 2);
    let (t, u) = (r + 3, s + 3);
    let (v, w) = (t + 4, u + 4);
    let (m, n) = (v + 5, w + 5);
    let (j, k) = (m + 6, n + 6);
    let (d, e) = (j + 7, k + 7);
    d + e
}
";
        assert!(format(rust_code, 4096).is_none());

        // 2. Rust enum variants with trailing commas
        let rust_enum = "\
    Alpha,
    Beta,
    Gamma,
    Delta,
    Epsilon,
    Zeta,
    Eta,
    Theta,
    Iota,
    Kappa,
";
        assert!(format(rust_enum, 4096).is_none());

        // 3. English prose with commas (punctuated AND unpunctuated)
        let prose_punct = "\
In the beginning, we built a small local utility.
After careful testing, the parser handled every edge case.
When a file arrives, the engine checks its format first.
If the structure fails, the compactor falls back cleanly.
Because false positives hurt, strict rules guard every path.
During normal builds, logs remain untouched by CSV mode.
Before emitting output, round-trip checks verify every cell.
Even under load, memory usage stays strictly bounded here.
For large exports, schema summaries replace raw repetition.
Across every language, exact logs stay archived on disk.
";
        assert!(format(prose_punct, 4096).is_none());

        let prose_no_punct = "\
When the server starts up, the worker pool warms quickly
If the queue grows deep, the scheduler scales out cleanly
While the cache stays hot, the latency remains very low
Before the deploy finishes, the health probe checks ports
After the traffic shifts, the old replicas drain safely
Unless the disk fills up, the archives keep every byte
Until the job completes, the monitor watches for timeouts
Whenever a retry triggers, the backoff doubles each step
Although the payload varies, the schema stays quite small
Because the client retries, the request eventually succeeds
";
        assert!(format(prose_no_punct, 4096).is_none());

        // 4. Structured logs with commas / logfmt
        let mut logs = String::new();
        for i in 1..=20 {
            let _ = writeln!(
                logs,
                "2026-04-01T12:00:{i:02}Z INFO worker, service=api, status=ok, req={i}"
            );
        }
        assert!(format(&logs, 4096).is_none());

        // 5. Irregular column counts (row 6 has an extra column)
        let mut irregular = String::from("id,service,env,status\n");
        for i in 1..=15 {
            if i == 6 {
                let _ = writeln!(irregular, "{i},payments,production,ok,extra_col");
            } else {
                let _ = writeln!(irregular, "{i},payments,production,ok");
            }
        }
        assert!(format(&irregular, 4096).is_none());

        // 6. Malformed RFC 4180 quoting (stray quote / unclosed quote)
        let mut bad_quote = String::from("id,service,env,note\n");
        for i in 1..=12 {
            if i == 5 {
                let _ = writeln!(bad_quote, "{i},payments,production,bad \"quote\" here");
            } else {
                let _ = writeln!(bad_quote, "{i},payments,production,ok");
            }
        }
        assert!(format(&bad_quote, 4096).is_none());

        // 7. JSON / NDJSON
        let mut ndjson = String::new();
        for i in 1..=15 {
            let _ = writeln!(ndjson, r#"{{"id":{i},"service":"payments","env":"prod"}}"#);
        }
        assert!(format(&ndjson, 4096).is_none());

        // 8. CLI table (Markdown pipe table)
        let mut md = String::from("| id | service | env |\n|---|---|---|\n");
        for i in 1..=12 {
            let _ = writeln!(md, "| {i} | payments | prod |");
        }
        assert!(format(&md, 4096).is_none());

        // 9. Headerless numeric dump & headerless string dump
        let mut numeric_no_header = String::new();
        for i in 1..=20 {
            let _ = writeln!(numeric_no_header, "{i},payments,production,200");
        }
        assert!(format(&numeric_no_header, 4096).is_none());

        let mut string_no_header = String::new();
        for i in 1..=20 {
            let _ = writeln!(string_no_header, "user_{i},payments,production");
        }
        assert!(format(&string_no_header, 4096).is_none());

        // 10. NUL byte & ANSI escape sequences
        let with_nul = "id,service,env\n".to_owned() + &"1,payments,production\n".repeat(12) + "\0";
        assert!(format(&with_nul, 4096).is_none());
        let with_ansi =
            "id,service,env\n".to_owned() + &"\x1b[32m1\x1b[0m,payments,production\n".repeat(12);
        assert!(format(&with_ansi, 4096).is_none());

        // 11. Too few rows (< 8) and single column (< 2)
        let too_short = "id,service,env\n".to_owned() + &"1,payments,production\n".repeat(7);
        assert!(format(&too_short, 4096).is_none());
        let single_col = "service\n".to_owned() + &"payments-service-long-name\n".repeat(20);
        assert!(format(&single_col, 4096).is_none());
    }

    #[test]
    fn utf8_bom_csv_unquoted_and_quoted_headers_round_trip_cleanly() {
        // 1. Unquoted Excel UTF-8 BOM CSV with CRLF
        let mut unquoted = String::from("\u{feff}id,service,env,region,status\r\n");
        for i in 1..=20 {
            let status = if i == 10 { "timeout" } else { "ok" };
            let _ = write!(
                unquoted,
                "{i},billing-api,production,us-east-1,{status}\r\n"
            );
        }
        let parsed = parse_csv(&unquoted).expect("BOM-prefixed unquoted CSV should parse");
        assert_eq!(parsed.headers[0], "id", "BOM must not corrupt first header");
        assert!(!parsed.headers[0].contains('\u{feff}'));
        let view = format(&unquoted, 8192).expect("BOM-prefixed unquoted CSV should compact");
        assert!(view.contains("cols: id\tservice=billing-api"), "{view}");
        let decoded = decode_csv(&view).expect("BOM CSV view must decode bijectively");
        assert_eq!(decoded.headers, parsed.headers);
        assert_eq!(decoded.rows.len(), 20);
        for (dec, orig) in decoded.rows.iter().zip(&parsed.rows) {
            assert_eq!(dec, &orig.cells);
        }

        // 2. RFC 4180 quoted Excel UTF-8 BOM CSV (previously failed to parse when BOM preceded `"`)
        let mut quoted =
            String::from("\u{feff}\"id\",\"service\",\"env\",\"customer\",\"status\"\r\n");
        for i in 1..=20 {
            let status = if i == 5 { "error" } else { "ok" };
            let customer = if i % 4 == 0 {
                format!("\"Doe, Jane \"\"#{i}\"\"\"")
            } else {
                format!("\"cust_{i:02}\"")
            };
            let _ = write!(
                quoted,
                "\"{i}\",\"orders-api\",\"production\",{customer},\"{status}\"\r\n"
            );
        }
        let parsed_q = parse_csv(&quoted).expect("BOM-prefixed quoted CSV should parse");
        assert_eq!(parsed_q.headers[0], "id");
        let view_q = format(&quoted, 8192).expect("BOM-prefixed quoted CSV should compact");
        assert!(view_q.contains("cols: id\tservice=orders-api"), "{view_q}");
        let decoded_q = decode_csv(&view_q).expect("BOM quoted CSV must decode bijectively");
        assert_eq!(decoded_q.headers, parsed_q.headers);
        for (dec, orig) in decoded_q.rows.iter().zip(&parsed_q.rows) {
            assert_eq!(dec, &orig.cells);
        }
    }

    #[test]
    fn rfc4180_quoted_multiline_cells_and_prefix_hoisting_round_trip_losslessly() {
        // 1. Wide RFC 4180 CSV with quoted commas, doubled quotes, quoted newlines (\n and \r\n),
        //    constant columns, majority defaults, and long URL prefix hoisting.
        let mut csv = String::from("id,service,env,status,endpoint,notes\n");
        for i in 1..=20 {
            let status = if i == 9 { "error" } else { "ok" };
            let note = match i {
                3 => "\"line one\nline two, with comma\"",
                9 => "\"stack: timeout\nretry \"\"3\"\" failed\"",
                15 => "\"alpha\r\nbeta\r\ngamma\"",
                _ => "\"clean\"",
            };
            let _ = writeln!(
                csv,
                "{i},billing-api,production,{status},https://api.acme.dev/v2/invoices/inv_{i:04},{note}"
            );
        }

        let parsed = parse_csv(&csv).expect("quoted multi-line CSV should parse");
        assert_eq!(parsed.rows.len(), 20);
        assert_eq!(parsed.rows[2].cells[5], "line one\nline two, with comma");
        assert_eq!(parsed.rows[2].line_no, 4);
        assert_eq!(parsed.row_end_lines[2], 5);
        assert_eq!(
            parsed.rows[8].cells[5],
            "stack: timeout\nretry \"3\" failed"
        );
        assert_eq!(parsed.rows[14].cells[5], "alpha\r\nbeta\r\ngamma");

        let view = format(&csv, 8192).expect("quoted multi-line CSV should compact in Tier 1");
        assert!(view.contains("service=billing-api"), "{view}");
        assert!(view.contains("env=production"), "{view}");
        assert!(view.contains("status?=ok"), "{view}");
        assert!(
            view.contains("endpoint^=https://api.acme.dev/v2/invoices/inv_"),
            "{view}"
        );
        assert!(view.contains("col^=P prefix"), "{view}");
        let decoded = decode_csv(&view).expect("multi-line Tier 1 CSV must decode bijectively");
        assert_eq!(decoded.delim, Delim::Comma);
        assert_eq!(decoded.headers, parsed.headers);
        for (i, (dec, orig)) in decoded.rows.iter().zip(&parsed.rows).enumerate() {
            assert_eq!(dec, &orig.cells, "row {i} mismatch");
        }

        // 2. Quoted multi-line TSV parity
        let mut tsv = String::from("id\tregion\tstatus\tdetail\n");
        for i in 1..=14 {
            let detail = if i == 6 {
                "\"row six\nsecond line\twith tab\""
            } else {
                "ok_record"
            };
            let _ = writeln!(tsv, "{i}\tus-east-1\tready\t{detail}");
        }
        let parsed_t = parse_csv(&tsv).expect("multi-line TSV should parse");
        assert_eq!(parsed_t.delim, Delim::Tab);
        assert_eq!(parsed_t.rows[5].cells[3], "row six\nsecond line\twith tab");
        let view_t = format(&tsv, 8192).expect("multi-line TSV should compact");
        let decoded_t = decode_csv(&view_t).expect("multi-line TSV must decode bijectively");
        assert_eq!(decoded_t.delim, Delim::Tab);
        for (dec, orig) in decoded_t.rows.iter().zip(&parsed_t.rows) {
            assert_eq!(dec, &orig.cells);
        }
    }

    #[test]
    fn semicolon_delimited_csv_and_code_false_positive_guard() {
        // European Excel semicolon-delimited CSV with decimal commas and quoted semicolons.
        let mut semi = String::from("id;service;region;amount_eur;status;note\n");
        for i in 1..=24 {
            let status = if i == 12 { "failed" } else { "settled" };
            let note = if i % 6 == 0 {
                format!("\"fee; promo #{i}\"")
            } else {
                format!("txn_ref_2026_{i:04}")
            };
            let _ = writeln!(
                semi,
                "{i};eu-ledger;eu-central-1;{},{:02};{status};{note}",
                10 + i,
                (i * 7) % 100
            );
        }

        let parsed = parse_csv(&semi).expect("semicolon CSV should parse");
        assert_eq!(parsed.delim, Delim::Semicolon);
        assert_eq!(parsed.rows[5].cells[5], "fee; promo #6");
        let view = format(&semi, 8192).expect("semicolon CSV should compact");
        assert!(view.starts_with("[CSV; 24 rows × 6 cols · TSV"), "{view}");
        assert!(view.contains("service=eu-ledger"), "{view}");
        assert!(view.contains("region=eu-central-1"), "{view}");
        assert!(view.contains("status?=settled"), "{view}");
        let decoded = decode_csv(&view).expect("semicolon CSV must decode bijectively");
        assert_eq!(decoded.delim, Delim::Semicolon);
        for (dec, orig) in decoded.rows.iter().zip(&parsed.rows) {
            assert_eq!(dec, &orig.cells);
        }

        // Semicolon-separated code statements must still fail closed!
        let mut code_semi = String::from("alpha;beta;gamma\n");
        for i in 1..=12 {
            let _ = writeln!(code_semi, "x = {i}; y = x + 1; z = y * 2");
        }
        assert!(format(&code_semi, 8192).is_none());
    }

    #[test]
    fn tier2_surfaces_hidden_middle_anomalies_with_exact_line_pointers() {
        // 500-row CSV where head (rows 1..=8) and tail (rows 497..=500) are ALL `status=ok`,
        // while 3 distinct anomalies sit buried in the omitted middle (rows 137, 289, 412).
        let mut csv = String::from("id,service,env,region,status,endpoint,latency_ms\n");
        let regions = ["us-east-1", "eu-west-1", "us-west-2", "ap-south-1"];
        for i in 1..=500 {
            let status = match i {
                137 => "FAILED",
                289 => "TIMEOUT",
                412 => "OOMKilled",
                _ => "ok",
            };
            let _ = writeln!(
                csv,
                "{i},checkout-worker,production,{},{status},https://svc.internal/v1/jobs/job_{i:04},{}",
                regions[i % 4],
                15 + (i % 90)
            );
        }

        let view = format(&csv, 3072).expect("500-row CSV should produce Tier 2 preview");
        assert!(view.len() <= 3072, "len={}", view.len());
        assert!(
            view.contains("... 488 rows omitted [stdout:10-497] ..."),
            "{view}"
        );
        assert!(view.contains("notable (hidden anomaly rows):\n"), "{view}");
        // Header is line 1 -> row `r` is physical line `r + 1`.
        assert!(view.contains("[stdout:138] 137\t"), "{view}");
        assert!(view.contains("FAILED"), "{view}");
        assert!(view.contains("[stdout:290] 289\t"), "{view}");
        assert!(view.contains("TIMEOUT"), "{view}");
        assert!(view.contains("[stdout:413] 412\t"), "{view}");
        assert!(view.contains("OOMKilled"), "{view}");

        let raw_lines: Vec<&str> = csv.lines().collect();
        assert!(raw_lines[137].starts_with("137,") && raw_lines[137].contains(",FAILED,"));
        assert!(raw_lines[289].starts_with("289,") && raw_lines[289].contains(",TIMEOUT,"));
        assert!(raw_lines[412].starts_with("412,") && raw_lines[412].contains(",OOMKilled,"));

        // Corrupted empty prefix spec must fail closed in `decode_csv`.
        assert!(
            decode_csv(
                "[CSV 8 rows × 2 cols · TSV · col^=P prefix]\ncols: a\tb^=\n1\t2\n3\t4\n5\t6\n7\t8\n9\t0\n1\t2\n3\t4\n5\t6\n"
            )
            .is_none()
        );
    }

    #[test]
    fn adversarial_bom_crlf_quoted_trailing_blanks_ragged_rows_and_malformed_quoting() {
        // 1. UTF-8 BOM before BOTH unquoted and quoted first header column, CRLF record
        //    terminators, embedded CRLF inside quoted fields, doubled quotes `""`, and
        //    trailing blank lines.
        let mut bom_crlf = String::from("\u{feff}\"id\",\"service\",\"note\",\"status\"\r\n");
        for i in 1..=14 {
            let note = match i {
                3 => "\"line1\r\nline2\r\n\"\"quoted\"\"\"",
                7 => "\"\"\"\"",
                11 => "\"comma, semi; tab\there\"",
                _ => "\"ok note\"",
            };
            let _ = write!(bom_crlf, "{i},\"billing-api\",{note},\"ok\"\r\n");
        }
        bom_crlf.push_str("\r\n   \r\n\r\n");

        let parsed = parse_csv(&bom_crlf).expect("BOM + CRLF quoted CSV should parse");
        assert_eq!(parsed.headers[0], "id");
        assert_eq!(parsed.rows.len(), 14);
        assert_eq!(parsed.rows[2].cells[2], "line1\r\nline2\r\n\"quoted\"");
        assert_eq!(parsed.rows[6].cells[2], "\"");
        // Row 3 spans physical lines 4..=6 (header line 1, row 1 line 2, row 2 line 3, row 3 lines 4..=6).
        assert_eq!(parsed.rows[2].line_no, 4);
        assert_eq!(parsed.row_end_lines[2], 6);

        let t1 = format(&bom_crlf, 8192).expect("BOM + CRLF CSV Tier 1 should compact");
        assert!(t1.contains("cols: id\tservice=billing-api\t"), "{t1}");
        assert!(verify_round_trip(&parsed, &t1), "round-trip failed:\n{t1}");

        // Unquoted BOM header `\u{feff}id,...` also strips cleanly.
        let mut bom_unquoted = String::from("\u{feff}id,service,env,status\r\n");
        for i in 1..=12 {
            let _ = write!(bom_unquoted, "{i},payments-worker,production,ok\r\n");
        }
        let u_parsed = parse_csv(&bom_unquoted).expect("unquoted BOM header should parse");
        assert_eq!(u_parsed.headers[0], "id");
        let u_view = format(&bom_unquoted, 8192).expect("unquoted BOM CSV should compact");
        assert!(verify_round_trip(&u_parsed, &u_view), "{u_view}");

        // 2. Ragged rows (extra column, missing column, extra trailing comma, extra final row col)
        //    must ALWAYS fail closed cleanly.
        let build_csv = |bad_row_idx: usize, bad_row: &str| -> String {
            let mut s = String::from("id,service,region,status\n");
            for i in 1..=12 {
                if i == bad_row_idx {
                    s.push_str(bad_row);
                    s.push('\n');
                } else {
                    let _ = writeln!(s, "{i},orders-api,us-east-1,ok");
                }
            }
            s
        };
        assert!(format(&build_csv(5, "5,orders-api,us-east-1,ok,EXTRA"), 8192).is_none());
        assert!(format(&build_csv(5, "5,orders-api,us-east-1"), 8192).is_none());
        assert!(format(&build_csv(5, "5,orders-api,us-east-1,ok,"), 8192).is_none());
        assert!(format(&build_csv(12, "12,orders-api,us-east-1,ok,EXTRA"), 8192).is_none());

        // 3. Adversarial / malformed quoting & bare CR inside unquoted fields fail closed.
        assert!(format(&build_csv(4, "4,\"unclosed,us-east-1,ok"), 8192).is_none());
        assert!(format(&build_csv(4, "4,bad\"quote,us-east-1,ok"), 8192).is_none());
        assert!(format(&build_csv(4, "4,\"quoted\"trailing,us-east-1,ok"), 8192).is_none());
        assert!(format(&build_csv(4, "4, \"leading-space\",us-east-1,ok"), 8192).is_none());
        assert!(format(&build_csv(4, "4,\"\"\",us-east-1,ok"), 8192).is_none());
        assert!(format(&build_csv(4, "4,orders\rapi,us-east-1,ok"), 8192).is_none());
    }
}
