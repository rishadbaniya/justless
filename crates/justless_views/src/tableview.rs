//! Universal lossless compactor for CLI tables (ASCII grid, PostgreSQL aligned,
//! Unicode box-drawing / aligned, and standalone Markdown pipe tables).
//!
//! Two-tier output:
//! - **Tier 1 (lossless / bijective):** when the compacted table fits within
//!   `budget`, strips decorative borders and alignment padding, hoists 100%
//!   constant columns into the header (`col=VAL`, omitted from data rows) and
//!   at least 70% majority-default columns (`col?=VAL`, `.` on matching rows
//!   with literal `.` escaped as `\.`), emits compact TSV data rows, and
//!   verifies a full bijective round-trip via `decode_table`.
//! - **Tier 2 (bounded preview):** when Tier 1 exceeds `budget`, emits the same
//!   hoisted header (plus DuckDB column types when present), head + tail rows
//!   that fit inside `budget`, an explicit elision line naming the exact
//!   1-based `[stdout:A-B]` line range of the omitted middle rows, and any
//!   preserved footer lines.
//!
//! Fails closed (`None`) on prose, diffs, logs, code, wrapped multi-line cells,
//! irregular column counts, failed round-trip verification, or insufficient
//! byte savings.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use justless_core::view_util::tabular::{
    ColMode, ParsedRow, SourceLine, escape_cell, has_disallowed_control_bytes, plan_column_mode,
    saves_enough, unescape_cell,
};
use justless_core::view_util::{
    any_eq_ascii_ci, decimal_digits, row_elision_line as elision_line,
    row_elision_line_len as elision_line_len,
    starts_with_ascii_ci as starts_with_ignore_ascii_case, stdout_tag,
};

/// Largest stdout payload inspected by this module (matches `jsonview::LIMIT`).
pub const LIMIT: usize = 8 * 1024 * 1024;
/// Reject inputs with single lines wider than this (matches `logview::MAX_LINE_BYTES`).
const MAX_LINE_BYTES: usize = 256 * 1024;
/// Minimum columns required to treat output as a table.
const MIN_COLS: usize = 2;
/// Minimum data rows for ASCII grid, `psql` aligned, simple underlined, and Unicode tables.
const MIN_ROWS: usize = 4;
/// Minimum data rows for standalone Markdown pipe tables and whitespace-aligned CLI tables.
const MIN_MARKDOWN_ROWS: usize = 6;
/// Minimum data rows for whitespace-aligned ALL-CAPS CLI tables (`kubectl`, `docker`, `helm`).
const MIN_WHITESPACE_ROWS: usize = 6;
/// Maximum leading title or trailing footer metadata lines outside the table.
const MAX_META_LINES: usize = 2;
/// Minimum 100%-row shared string prefix length before hoisting `col^=PREFIX`.
const MIN_TABLE_PREFIX_LEN: usize = 9;
/// Maximum routine head rows kept in bounded Tier 2 previews.
const MAX_TIER2_HEAD: usize = 10;
/// Maximum routine tail rows kept in bounded Tier 2 previews.
const MAX_TIER2_TAIL: usize = 5;
/// Maximum anomaly/error rows pinned from the omitted middle in Tier 2 previews.
const MAX_TIER2_ANOMALIES: usize = 12;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TableKind {
    AsciiGrid,
    PsqlAligned,
    PsqlVertical,
    MysqlVertical,
    UnicodeBox,
    UnicodeAligned,
    MarkdownPipe,
    SimpleUnderlined,
    WhitespaceAligned,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum TableColMode<'a> {
    Base(ColMode<'a>),
    Prefix(Cow<'a, str>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ParsedTable<'a> {
    kind: TableKind,
    titles: Vec<Cow<'a, str>>,
    headers: Vec<Cow<'a, str>>,
    col_types: Option<Vec<Cow<'a, str>>>,
    rows: Vec<ParsedRow<'a>>,
    /// Inclusive 1-based ending line number per row for multi-line vertical
    /// records (`psql \x`, `mysql \G`); `None` for single-line horizontal rows.
    row_end_lines: Option<Vec<usize>>,
    footers: Vec<Cow<'a, str>>,
}

impl ParsedTable<'_> {
    #[inline]
    fn is_vertical(&self) -> bool {
        matches!(
            self.kind,
            TableKind::PsqlVertical | TableKind::MysqlVertical
        )
    }

    #[inline]
    fn row_end_line(&self, idx: usize) -> usize {
        self.row_end_lines
            .as_ref()
            .and_then(|ends| ends.get(idx).copied())
            .unwrap_or(self.rows[idx].line_no)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DecodedTable<'a> {
    titles: Vec<Cow<'a, str>>,
    headers: Vec<Cow<'a, str>>,
    col_types: Option<Vec<Cow<'a, str>>>,
    rows: Vec<Vec<Cow<'a, str>>>,
    footers: Vec<Cow<'a, str>>,
}

struct CompiledTable<'a> {
    modes: Vec<TableColMode<'a>>,
    varying: Vec<usize>,
    has_const: bool,
    has_default: bool,
    has_prefix: bool,
    has_types: bool,
    prefix_block: String,
    encoded_rows: Vec<String>,
    footer_block: String,
}

/// Compact a CLI table from already-redacted `stdout` to fit within `budget`.
///
/// Returns `Some(compacted)` only when `stdout` parses unambiguously as a
/// single table, Tier 1 verifies a 100% bijective round-trip, the chosen tier
/// fits within `budget`, and the result saves at least 15% or 120 bytes vs raw
/// `stdout`.
pub fn format(stdout: &str, budget: usize) -> Option<String> {
    if budget == 0 || stdout.is_empty() || stdout.len() > LIMIT {
        return None;
    }
    let table = parse_table(stdout)?;
    let compiled = compile_table(&table);
    let tier1 = render_tier1(&table, &compiled);

    // Every compacted schema and row encoding must pass bijective round-trip
    // verification before either Tier 1 or Tier 2 may be emitted.
    if !verify_round_trip(&table, &tier1) {
        return None;
    }

    if tier1.len() <= budget {
        return saves_enough(tier1.len(), stdout.len()).then_some(tier1);
    }

    let tier2 = render_tier2(&table, &compiled, budget)?;
    (tier2.len() <= budget && saves_enough(tier2.len(), stdout.len())).then_some(tier2)
}

// ---------------------------------------------------------------------------
// Input scanning & strict table parsers
// ---------------------------------------------------------------------------

fn parse_table(stdout: &str) -> Option<ParsedTable<'_>> {
    // Strip a leading UTF-8 BOM (common on Windows / BI / DuckDB exports) so
    // borders and column 0 headers never corrupt or fail closed.
    let input = stdout.strip_prefix('\u{feff}').unwrap_or(stdout);
    if has_disallowed_control_bytes(input) {
        return None;
    }

    let raw = input.strip_suffix('\n').unwrap_or(input);
    let line_count = raw.bytes().filter(|&b| b == b'\n').count() + 1;
    if line_count < MIN_ROWS + 2 {
        return None;
    }
    let mut lines: Vec<SourceLine<'_>> = Vec::with_capacity(line_count);
    for (idx, piece) in raw.split('\n').enumerate() {
        let text = piece.strip_suffix('\r').unwrap_or(piece);
        if text.len() > MAX_LINE_BYTES {
            return None;
        }
        lines.push(SourceLine {
            line_no: idx + 1,
            text,
        });
    }

    // Trim outer blank lines while preserving original 1-based line numbers.
    let first = lines.iter().position(|l| !l.text.trim().is_empty())?;
    let last = lines.iter().rposition(|l| !l.text.trim().is_empty())?;
    let slice = &lines[first..=last];
    if slice.len() < MIN_ROWS + 2 {
        return None;
    }

    parse_psql_vertical(slice)
        .or_else(|| parse_mysql_vertical(slice))
        .or_else(|| parse_unicode_box(slice))
        .or_else(|| parse_ascii_grid(slice))
        .or_else(|| parse_markdown_pipe(slice))
        .or_else(|| parse_psql_aligned(slice))
        .or_else(|| parse_unicode_aligned(slice))
        .or_else(|| parse_simple_underlined(slice))
        .or_else(|| parse_whitespace_aligned(slice))
}

fn leading_spaces(s: &str) -> usize {
    s.bytes().take_while(|&b| b == b' ').count()
}

fn trim_horizontal_end(s: &str) -> &str {
    s.trim_end_matches([' ', '\t'])
}

fn trim_markdown_line(s: &str) -> &str {
    s.trim_start_matches(' ').trim_end_matches([' ', '\t'])
}

/// True when `trimmed` starts with `|` and ends with an unescaped `|`
/// (preceded by an even number of backslashes), so malformed rows ending in
/// `\|` fail closed instead of stripping the escaped pipe.
fn has_unescaped_closing_pipe(trimmed: &str) -> bool {
    let bytes = trimmed.as_bytes();
    if bytes.len() < 3 || bytes[0] != b'|' || bytes[bytes.len() - 1] != b'|' {
        return false;
    }
    let mut bs = 0usize;
    let mut j = bytes.len() - 1;
    while j > 1 && bytes[j - 1] == b'\\' {
        bs += 1;
        j -= 1;
    }
    bs.is_multiple_of(2)
}

fn is_blank(s: &str) -> bool {
    s.trim().is_empty()
}

/// Validate an optional 1-2 line title/preamble line before a table.
fn is_valid_title_line(line: &str, allow_md_heading: bool) -> bool {
    let t = line.trim();
    if t.is_empty() || t.len() > 160 {
        return false;
    }
    if !allow_md_heading && t.starts_with('#') {
        return false;
    }
    // Reject prose sentences, bullets, fences, diffs, code, and structured logs.
    if t.starts_with("```")
        || t.starts_with("~~~")
        || t.starts_with("- ")
        || t.starts_with("* ")
        || t.starts_with("> ")
        || t.starts_with("diff ")
        || t.starts_with("--- ")
        || t.starts_with("+++ ")
        || t.starts_with("@@ ")
        || t.starts_with("//")
        || t.starts_with("/*")
        || t.starts_with("*/")
        || t.starts_with("<!--")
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
        "def ",
        "class ",
        "import ",
        "from ",
        "return ",
        "match ",
        "error:",
        "Error:",
        "ERROR",
        "WARN",
        "INFO",
        "DEBUG",
        "TRACE",
        "Traceback",
    ] {
        if t.starts_with(prefix) {
            return false;
        }
    }
    for bad in [
        "{", "}", ";", "=>", "->", "::", "||", "&&", "==", "!=", "|", "│",
    ] {
        if t.contains(bad) {
            return false;
        }
    }
    !(t.len() > 80 && t.ends_with('.'))
}

/// Validate an optional trailing footer line after a table (row counts, timing).
fn is_valid_footer_line(line: &str) -> bool {
    let t = line.trim();
    if t.is_empty() || t.len() > 240 {
        return false;
    }
    // Reject code/diff/pipe markers.
    if t.contains('|') || t.contains('│') || t.contains('{') || t.contains('}') || t.contains("=>")
    {
        return false;
    }

    // psql: `(42 rows)` / `(1 row)` / `(0 rows)`
    if let Some(inner) = t.strip_prefix('(').and_then(|s| s.strip_suffix(')')) {
        let mut parts = inner.split_whitespace();
        if let (Some(num), Some(unit), None) = (parts.next(), parts.next(), parts.next())
            && !num.is_empty()
            && num.bytes().all(|b| b.is_ascii_digit())
            && matches!(unit, "row" | "rows")
        {
            return true;
        }
    }

    // mysql: `42 rows in set (0.01 sec)` / `1 row in set (0.00 sec)` / `Empty set (0.00 sec)`
    if starts_with_ignore_ascii_case(t, "empty set") {
        return true;
    }

    // duckdb / mysql / generic leading row count:
    // `50 rows`, `50 rows (40 shown)`, `50 rows (40 shown)   4 columns`,
    // `42 rows in set (0.01 sec)`
    let mut tokens = t.split_whitespace();
    if let (Some(first), Some(second)) = (tokens.next(), tokens.next())
        && first.bytes().all(|b| b.is_ascii_digit())
        && (second.eq_ignore_ascii_case("row") || second.eq_ignore_ascii_case("rows"))
    {
        return true;
    }

    // Timing or summary footers:
    // `Time: 1.234 ms`, `Run Time: real 0.001 user 0.000 sys 0.000`,
    // `Total: 42`, `Showing 1-50 of 50`, `Rows: 42`, etc.
    for prefix in [
        "time:",
        "run time:",
        "elapsed:",
        "query time:",
        "execution time:",
        "total:",
        "total ",
        "showing ",
        "fetched ",
        "returned ",
        "rows:",
        "count:",
    ] {
        if starts_with_ignore_ascii_case(t, prefix) {
            return true;
        }
    }

    false
}

/// Collect and validate optional trailing footer lines after a table's final line.
fn collect_footers<'a>(
    tail: &[SourceLine<'a>],
    existing: &[Cow<'a, str>],
) -> Option<Vec<Cow<'a, str>>> {
    let mut footers = existing.to_vec();
    for line in tail {
        if is_blank(line.text) {
            continue;
        }
        if footers.len() >= MAX_META_LINES || !is_valid_footer_line(line.text) {
            return None;
        }
        footers.push(Cow::Borrowed(line.text.trim()));
    }
    Some(footers)
}

/// Detect DuckDB / Polars / SQL column type names in a 2nd boxed header row.
fn is_column_type(raw: &str) -> bool {
    let t = raw.trim();
    if t.is_empty() || t.len() > 80 {
        return false;
    }
    let lower = t.to_ascii_lowercase();
    let mut s = lower.as_str();

    // Strip repeated trailing array suffixes: `[]`, `[3]`, etc.
    while let Some(prefix) = s.strip_suffix(']') {
        if let Some(open) = prefix.rfind('[') {
            let inside = prefix[open + 1..].trim();
            if inside.is_empty() || inside.bytes().all(|b| b.is_ascii_digit()) {
                s = prefix[..open].trim_end();
                continue;
            }
        }
        break;
    }

    // Check parameterized types: `decimal(10, 2)`, `struct(...)`, `datetime[μs]`, `list[str]`.
    let base = if let Some(open) = s.find('(') {
        if !s.ends_with(')') {
            return false;
        }
        s[..open].trim()
    } else if let Some(open) = s.find('[') {
        if !s.ends_with(']') {
            return false;
        }
        s[..open].trim()
    } else {
        s
    };

    matches!(
        base,
        "any"
            | "array"
            | "bigint"
            | "bignum"
            | "binary"
            | "bit"
            | "bitstring"
            | "blob"
            | "bool"
            | "boolean"
            | "bpchar"
            | "bytea"
            | "cat"
            | "categorical"
            | "char"
            | "character"
            | "character varying"
            | "date"
            | "date32"
            | "datetime"
            | "datetime32"
            | "datetime64"
            | "dec"
            | "decimal"
            | "decimal32"
            | "decimal64"
            | "decimal128"
            | "decimal256"
            | "double"
            | "double precision"
            | "duration"
            | "enum"
            | "enum8"
            | "enum16"
            | "f32"
            | "f64"
            | "fixedstring"
            | "float"
            | "float4"
            | "float8"
            | "float32"
            | "float64"
            | "geometry"
            | "hugeint"
            | "i8"
            | "i16"
            | "i32"
            | "i64"
            | "i128"
            | "int"
            | "int1"
            | "int2"
            | "int4"
            | "int8"
            | "int16"
            | "int32"
            | "int64"
            | "int128"
            | "int256"
            | "integer"
            | "interval"
            | "ipv4"
            | "ipv6"
            | "json"
            | "jsonb"
            | "list"
            | "lowcardinality"
            | "map"
            | "multipolygon"
            | "nested"
            | "null"
            | "nullable"
            | "numeric"
            | "object"
            | "point"
            | "polygon"
            | "real"
            | "ring"
            | "smallint"
            | "sql_null"
            | "str"
            | "string"
            | "struct"
            | "text"
            | "time"
            | "time with time zone"
            | "time without time zone"
            | "timestamp"
            | "timestamp with time zone"
            | "timestamp without time zone"
            | "timestamp_ms"
            | "timestamp_ns"
            | "timestamp_s"
            | "timestamp_tz"
            | "timestamp_us"
            | "timestamptz"
            | "timetz"
            | "tinyint"
            | "tuple"
            | "u8"
            | "u16"
            | "u32"
            | "u64"
            | "u128"
            | "ubigint"
            | "uhugeint"
            | "uint"
            | "uint8"
            | "uint16"
            | "uint32"
            | "uint64"
            | "uint128"
            | "uint256"
            | "uinteger"
            | "union"
            | "usmallint"
            | "utinyint"
            | "uuid"
            | "varbinary"
            | "varchar"
            | "varint"
    )
}

/// Approximate terminal display width for a scalar char (0 for combining marks,
/// invisible format chars, variation selectors, and skin-tone modifiers; 2 for
/// East Asian Wide/Fullwidth & wide emoji symbols; 1 otherwise).
fn char_display_width(c: char) -> usize {
    let cp = c as u32;
    if cp < 0x80 {
        return 1;
    }
    if matches!(
        cp,
        0x0300..=0x036F
            | 0x0483..=0x0489
            | 0x0591..=0x05BD
            | 0x05BF
            | 0x05C1..=0x05C2
            | 0x05C4..=0x05C5
            | 0x05C7
            | 0x0610..=0x061A
            | 0x064B..=0x065F
            | 0x0670
            | 0x0900..=0x0902
            | 0x093A
            | 0x093C
            | 0x0941..=0x0948
            | 0x094D
            | 0x0E31
            | 0x0E34..=0x0E3A
            | 0x0E47..=0x0E4E
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x200B..=0x200F
            | 0x2060..=0x206F
            | 0x20D0..=0x20FF
            | 0xFE00..=0xFE0F
            | 0xFE20..=0xFE2F
            | 0xFEFF
            | 0x1F3FB..=0x1F3FF
            | 0xE0100..=0xE01EF
    ) {
        return 0;
    }
    if matches!(
        cp,
        0x1100..=0x115F
            | 0x231A..=0x231B
            | 0x2329..=0x232A
            | 0x23E9..=0x23EC
            | 0x23F0
            | 0x23F3
            | 0x25FD..=0x25FE
            | 0x2614..=0x2615
            | 0x2648..=0x2653
            | 0x267F
            | 0x2693
            | 0x26A1
            | 0x26AA..=0x26AB
            | 0x26BD..=0x26BE
            | 0x26C4..=0x26C5
            | 0x26CE
            | 0x26D4
            | 0x26EA
            | 0x26F2..=0x26F3
            | 0x26F5
            | 0x26FA
            | 0x26FD
            | 0x2705
            | 0x270A..=0x270B
            | 0x2728
            | 0x274C
            | 0x274E
            | 0x2753..=0x2755
            | 0x2757
            | 0x2795..=0x2797
            | 0x27B0
            | 0x27BF
            | 0x2B1B..=0x2B1C
            | 0x2B50
            | 0x2B55
            | 0x2E80..=0x303E
            | 0x3040..=0xA4CF
            | 0xA960..=0xA97C
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE19
            | 0xFE30..=0xFE6F
            | 0xFF01..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x1F004
            | 0x1F0CF
            | 0x1F18E
            | 0x1F191..=0x1F19A
            | 0x1F1E6..=0x1F1FF
            | 0x1F200..=0x1F2FF
            | 0x1F300..=0x1FAFF
            | 0x20000..=0x3FFFD
    ) {
        return 2;
    }
    1
}

/// Advance display width for one char while treating the emoji immediately
/// following a ZWJ (`\u{200D}`) as width 0 so ZWJ emoji clusters (`👨‍👩‍👧`)
/// align at 2 cells instead of 6.
#[inline]
fn display_width_step(c: char, after_zwj: &mut bool) -> usize {
    if c == '\u{200D}' {
        *after_zwj = true;
        return 0;
    }
    let w = char_display_width(c);
    if *after_zwj {
        *after_zwj = false;
        if w > 0 && !c.is_ascii() {
            return 0;
        }
    }
    w
}

fn slice_by_offset_mode<'a>(
    line: &'a str,
    delim: char,
    joints: &[usize],
    boxed: bool,
    use_display_width: bool,
) -> Option<(Vec<&'a str>, Vec<Cow<'a, str>>)> {
    let mut joint_bytes = Vec::with_capacity(joints.len());
    let mut col = 0usize;
    let mut j_idx = 0usize;
    let mut after_zwj = false;
    for (byte_idx, c) in line.char_indices() {
        let w = if use_display_width {
            display_width_step(c, &mut after_zwj)
        } else {
            1
        };
        if j_idx < joints.len() && col == joints[j_idx] && w > 0 {
            if c != delim {
                return None;
            }
            joint_bytes.push(byte_idx);
            j_idx += 1;
        }
        col += w;
    }
    if j_idx != joints.len() {
        return None;
    }
    let delim_len = delim.len_utf8();
    if boxed {
        if col != *joints.last()? + 1 {
            return None;
        }
        let mut raw = Vec::with_capacity(joints.len() - 1);
        let mut trimmed = Vec::with_capacity(joints.len() - 1);
        for pair in joint_bytes.windows(2) {
            let piece = &line[pair[0] + delim_len..pair[1]];
            raw.push(piece);
            trimmed.push(Cow::Borrowed(piece.trim_matches(' ')));
        }
        Some((raw, trimmed))
    } else {
        let mut raw = Vec::with_capacity(joints.len() + 1);
        let mut trimmed = Vec::with_capacity(joints.len() + 1);
        let mut start_byte = 0;
        for &end_byte in &joint_bytes {
            let piece = &line[start_byte..end_byte];
            raw.push(piece);
            trimmed.push(Cow::Borrowed(piece.trim_matches(' ')));
            start_byte = end_byte + delim_len;
        }
        let last = &line[start_byte..];
        raw.push(last);
        trimmed.push(Cow::Borrowed(last.trim_matches(' ')));
        Some((raw, trimmed))
    }
}

/// Slice a line into cells using exact border/separator column boundary offsets
/// when a cell contains a literal delimiter (e.g. `a | b`), verifying every
/// boundary char matches `delim`.
fn slice_by_char_joints<'a>(
    line: &'a str,
    delim: char,
    joints: &[usize],
    boxed: bool,
) -> Option<(Vec<&'a str>, Vec<Cow<'a, str>>)> {
    slice_by_offset_mode(line, delim, joints, boxed, false)
        .or_else(|| slice_by_offset_mode(line, delim, joints, boxed, true))
}

/// Split a boxed row (`| a | b |` or `│ a │ b │`) into exact `ncols` trimmed cells.
fn split_boxed_row<'a>(
    line: &'a str,
    delim: char,
    joints: &[usize],
    ncols: usize,
) -> Option<Vec<Cow<'a, str>>> {
    let inner = line.strip_prefix(delim)?.strip_suffix(delim)?;
    let mut cells = Vec::with_capacity(ncols);
    let mut overflow = false;
    for piece in inner.split(delim) {
        if cells.len() == ncols {
            overflow = true;
            break;
        }
        cells.push(Cow::Borrowed(piece.trim_matches(' ')));
    }
    if !overflow && cells.len() == ncols {
        return Some(cells);
    }
    if overflow {
        return slice_by_char_joints(line, delim, joints, true).map(|(_, trimmed)| trimmed);
    }
    None
}

/// Split an unboxed aligned row (` a | b | c `) into raw & trimmed cells.
fn split_unboxed_row<'a>(
    line: &'a str,
    delim: char,
    joints: &[usize],
    ncols: usize,
) -> Option<(Vec<&'a str>, Vec<Cow<'a, str>>)> {
    let mut raw = Vec::with_capacity(ncols);
    let mut trimmed = Vec::with_capacity(ncols);
    let mut overflow = false;
    for piece in line.split(delim) {
        if raw.len() == ncols {
            overflow = true;
            break;
        }
        raw.push(piece);
        trimmed.push(Cow::Borrowed(piece.trim_matches(' ')));
    }
    if !overflow && raw.len() == ncols {
        return Some((raw, trimmed));
    }
    if overflow {
        return slice_by_char_joints(line, delim, joints, false);
    }
    None
}

// --- Parser 1: ASCII Grid (`mysql`, `aws --output table`, `tabulate`) ---

#[derive(Clone, Debug, PartialEq, Eq)]
struct AsciiBorder {
    joints: Vec<usize>,
    width: usize,
}

impl AsciiBorder {
    fn ncols(&self) -> usize {
        self.joints.len().saturating_sub(1)
    }
}

fn parse_ascii_border(s: &str) -> Option<AsciiBorder> {
    if s.len() < 3 || !s.starts_with('+') || !s.ends_with('+') {
        return None;
    }
    let bytes = s.as_bytes();
    let mut joints = vec![0usize];
    let mut seg_fill: Option<u8> = None;
    let mut seg_len = 0usize;

    for (i, &b) in bytes.iter().enumerate().skip(1) {
        if b == b'+' {
            if seg_len == 0 {
                return None;
            }
            joints.push(i);
            seg_len = 0;
        } else if b == b'-' || b == b'=' {
            if let Some(fill) = seg_fill {
                if fill != b {
                    return None;
                }
            } else {
                seg_fill = Some(b);
            }
            seg_len += 1;
        } else {
            return None;
        }
    }

    if joints.len() < 2 {
        return None;
    }
    Some(AsciiBorder {
        joints,
        width: s.len(),
    })
}

fn is_aws_dash_banner(s: &str, width: usize) -> bool {
    s.len() == width && width >= 5 && s.bytes().all(|b| b == b'-')
}

fn parse_ascii_grid<'a>(lines: &[SourceLine<'a>]) -> Option<ParsedTable<'a>> {
    let mut titles: Vec<Cow<'a, str>> = Vec::new();
    let mut idx = 0usize;

    // Locate the opening multi-column ASCII border (optionally preceded by up to
    // 2 title lines or an AWS single-cell title banner).
    while idx < lines.len() {
        let raw = lines[idx].text;
        if is_blank(raw) {
            idx += 1;
            continue;
        }
        let trimmed = trim_horizontal_end(raw);
        let indent = leading_spaces(trimmed);
        let body = &trimmed[indent..];

        if let Some(border) = parse_ascii_border(body) {
            if border.ncols() >= MIN_COLS {
                break;
            }
            // Single-cell title box (`+------+` / `| Title |` / `+--+--+`)
            if border.ncols() == 1 && idx + 2 < lines.len() {
                let mid = trim_horizontal_end(lines[idx + 1].text);
                let next = trim_horizontal_end(lines[idx + 2].text);
                if leading_spaces(mid) == indent
                    && leading_spaces(next) == indent
                    && let Some(next_border) = parse_ascii_border(&next[indent..])
                    && next_border.ncols() >= MIN_COLS
                    && next_border.width == border.width
                    && let Some(title_inner) = mid[indent..]
                        .strip_prefix('|')
                        .and_then(|s| s.strip_suffix('|'))
                {
                    let title = title_inner.trim();
                    if !title.is_empty() && titles.len() < MAX_META_LINES {
                        titles.push(Cow::Borrowed(title));
                        idx += 2;
                        break;
                    }
                }
            }
            return None;
        }

        // AWS CLI `--output table` top title banner uses `-----` (all dashes)
        // of the exact same width as the `+---+---+` line two lines below.
        if idx + 2 < lines.len() {
            let mid = trim_horizontal_end(lines[idx + 1].text);
            let next = trim_horizontal_end(lines[idx + 2].text);
            if leading_spaces(mid) == indent
                && leading_spaces(next) == indent
                && let Some(next_border) = parse_ascii_border(&next[indent..])
                && next_border.ncols() >= MIN_COLS
                && is_aws_dash_banner(body, next_border.width)
                && let Some(title_inner) = mid[indent..]
                    .strip_prefix('|')
                    .and_then(|s| s.strip_suffix('|'))
            {
                let title = title_inner.trim();
                if !title.is_empty() && titles.len() < MAX_META_LINES {
                    titles.push(Cow::Borrowed(title));
                    idx += 2;
                    break;
                }
            }
        }

        if titles.len() >= MAX_META_LINES || !is_valid_title_line(raw, false) {
            return None;
        }
        titles.push(Cow::Borrowed(raw.trim()));
        idx += 1;
    }

    if idx + 4 >= lines.len() {
        return None;
    }
    let top_trimmed = trim_horizontal_end(lines[idx].text);
    let indent = leading_spaces(top_trimmed);
    let top = parse_ascii_border(&top_trimmed[indent..])?;
    let ncols = top.ncols();
    if ncols < MIN_COLS {
        return None;
    }
    idx += 1;

    // Header row 1
    let h1_trimmed = trim_horizontal_end(lines.get(idx)?.text);
    if leading_spaces(h1_trimmed) != indent {
        return None;
    }
    let headers = split_boxed_row(&h1_trimmed[indent..], '|', &top.joints, ncols)?;
    if headers.iter().all(|h| h.is_empty()) {
        return None;
    }
    idx += 1;

    // Optional DuckDB-style column type row before header divider
    let mut col_types = None;
    let next_trimmed = trim_horizontal_end(lines.get(idx)?.text);
    if leading_spaces(next_trimmed) != indent {
        return None;
    }
    let next_body = &next_trimmed[indent..];
    if let Some(div) = parse_ascii_border(next_body) {
        if div.joints != top.joints {
            return None;
        }
        idx += 1;
    } else {
        let maybe_types = split_boxed_row(next_body, '|', &top.joints, ncols)?;
        if !maybe_types.iter().all(|c| is_column_type(c)) {
            return None;
        }
        col_types = Some(maybe_types);
        idx += 1;
        let div_trimmed = trim_horizontal_end(lines.get(idx)?.text);
        if leading_spaces(div_trimmed) != indent {
            return None;
        }
        let div = parse_ascii_border(&div_trimmed[indent..])?;
        if div.joints != top.joints {
            return None;
        }
        idx += 1;
    }

    // Data rows + optional per-row dividers + closing bottom border
    let mut rows: Vec<ParsedRow<'a>> = Vec::with_capacity(lines.len().saturating_sub(idx));
    let mut used_row_dividers = false;
    let mut rows_since_divider = 0usize;
    let mut closed = false;

    while idx < lines.len() {
        let raw = lines[idx].text;
        let trimmed = trim_horizontal_end(raw);
        if leading_spaces(trimmed) != indent {
            return None;
        }
        let body = &trimmed[indent..];

        if let Some(border) = parse_ascii_border(body) {
            if border.joints != top.joints {
                return None;
            }
            if rows_since_divider == 0 {
                return None;
            }
            // Determine whether another `|...|` data row immediately follows.
            let has_next_data = lines.get(idx + 1).is_some_and(|next| {
                let nt = trim_horizontal_end(next.text);
                leading_spaces(nt) == indent
                    && nt[indent..].starts_with('|')
                    && nt[indent..].ends_with('|')
            });
            if !has_next_data {
                if used_row_dividers && rows_since_divider != 1 {
                    return None;
                }
                closed = true;
                idx += 1;
                break;
            }
            // Internal row divider: every data block must be strictly 1 line
            // (rejects wrapped multi-line cells).
            if rows_since_divider != 1 || (!used_row_dividers && rows.len() != 1) {
                return None;
            }
            used_row_dividers = true;
            rows_since_divider = 0;
            idx += 1;
            continue;
        }

        if !body.starts_with('|') || !body.ends_with('|') {
            return None;
        }
        if used_row_dividers && rows_since_divider >= 1 {
            // Multiple lines between row dividers -> wrapped multi-line cell.
            return None;
        }
        let cells = split_boxed_row(body, '|', &top.joints, ncols)?;
        rows.push(ParsedRow {
            line_no: lines[idx].line_no,
            cells,
        });
        rows_since_divider += 1;
        idx += 1;
    }

    if !closed || rows.len() < MIN_ROWS {
        return None;
    }

    let footers = collect_footers(&lines[idx..], &[])?;
    Some(ParsedTable {
        kind: TableKind::AsciiGrid,
        titles,
        headers,
        col_types,
        rows,
        row_end_lines: None,
        footers,
    })
}

// --- Parser 2: Unicode Box-Drawing (`duckdb`, `sqlite3 -box`, `rich`, `cli-table`) ---

#[derive(Clone, Debug, PartialEq, Eq)]
struct UnicodeBorder {
    joints: Vec<usize>, // char indices
    char_width: usize,
}

impl UnicodeBorder {
    fn ncols(&self) -> usize {
        self.joints.len().saturating_sub(1)
    }
}

fn is_h_bar(c: char) -> bool {
    matches!(c, '─' | '━' | '═')
}

fn is_v_bar(c: char) -> bool {
    matches!(c, '│' | '┃' | '║')
}

fn is_top_left(c: char) -> bool {
    matches!(c, '┌' | '╭' | '┏' | '╔' | '╒' | '╓' | '┍' | '┎')
}

fn is_top_right(c: char) -> bool {
    matches!(c, '┐' | '╮' | '┓' | '╗' | '╕' | '╖' | '┑' | '┒')
}

fn is_top_joint(c: char) -> bool {
    matches!(c, '┬' | '┳' | '╦' | '╤' | '╥' | '┯' | '┰')
}

fn is_mid_left(c: char) -> bool {
    matches!(c, '├' | '┣' | '╠' | '╞' | '╟' | '┡' | '┢' | '┠' | '┝')
}

fn is_mid_right(c: char) -> bool {
    matches!(c, '┤' | '┫' | '╣' | '╡' | '╢' | '┩' | '┪' | '┨' | '┥')
}

fn is_mid_joint(c: char) -> bool {
    matches!(
        c,
        '┼' | '╋' | '╬' | '╪' | '╫' | '╇' | '╈' | '╉' | '╊' | '╂' | '┿'
    )
}

fn is_bot_left(c: char) -> bool {
    matches!(c, '└' | '╰' | '┗' | '╚' | '╘' | '╙' | '┕' | '┖')
}

fn is_bot_right(c: char) -> bool {
    matches!(c, '┘' | '╯' | '┛' | '╝' | '╛' | '╜' | '┙' | '┚')
}

fn is_bot_joint(c: char) -> bool {
    matches!(c, '┴' | '┻' | '╩' | '╧' | '╨' | '┷' | '┸')
}

fn parse_unicode_border(
    s: &str,
    left_ok: fn(char) -> bool,
    joint_ok: fn(char) -> bool,
    right_ok: fn(char) -> bool,
) -> Option<UnicodeBorder> {
    let mut chars = s.chars();
    let first = chars.next()?;
    if !left_ok(first) {
        return None;
    }
    let last = chars.next_back()?;
    if !right_ok(last) {
        return None;
    }
    let mut joints = vec![0usize];
    let mut seg_len = 0usize;
    let mut char_idx = 1usize;
    for c in chars {
        if joint_ok(c) {
            if seg_len == 0 {
                return None;
            }
            joints.push(char_idx);
            seg_len = 0;
        } else if is_h_bar(c) {
            seg_len += 1;
        } else {
            return None;
        }
        char_idx += 1;
    }
    if seg_len == 0 {
        return None;
    }
    joints.push(char_idx);
    Some(UnicodeBorder {
        joints,
        char_width: char_idx + 1,
    })
}

fn strip_unicode_vbar_outer(s: &str) -> Option<(char, &str)> {
    let mut chars = s.chars();
    let first = chars.next()?;
    let last = chars.next_back()?;
    if first == last && is_v_bar(first) {
        let inner = &s[first.len_utf8()..s.len() - last.len_utf8()];
        Some((first, inner))
    } else {
        None
    }
}

/// Parse a ClickHouse `PrettyCompact` top border with inline column names
/// embedded directly into the top border (`┌─id─┬─name──┬─status─┐` or
/// `┏━id━┳━name━━┳━status━┓`), returning the border joints and extracted headers.
fn parse_unicode_inline_header_border<'a>(
    s: &'a str,
) -> Option<(UnicodeBorder, Vec<Cow<'a, str>>)> {
    let mut chars = s.char_indices();
    let (_, first) = chars.next()?;
    if !is_top_left(first) {
        return None;
    }
    let (last_byte, last) = chars.next_back()?;
    if !is_top_right(last) {
        return None;
    }
    let mut joints = vec![0usize];
    let mut headers = Vec::new();
    let mut seg_start = first.len_utf8();
    let mut col = 1usize;
    let mut after_zwj = false;
    let mut push_segment = |seg: &'a str| -> Option<()> {
        if seg.is_empty() {
            return None;
        }
        // Require leading and trailing horizontal box bars (`─`/`━`/`═`) so prose
        // or malformed borders never match.
        let inner = seg.trim_matches(is_h_bar);
        if inner.len() == seg.len() {
            return None;
        }
        let name = inner.trim();
        if name.is_empty()
            || name.len() > 80
            || name.contains(['|', '│', '{', '}', '\t', '\n', '\r'])
        {
            return None;
        }
        headers.push(Cow::Borrowed(name));
        Some(())
    };
    for (byte_idx, c) in chars {
        if is_top_joint(c) {
            push_segment(&s[seg_start..byte_idx])?;
            joints.push(col);
            seg_start = byte_idx + c.len_utf8();
            col += 1;
            after_zwj = false;
        } else {
            col += display_width_step(c, &mut after_zwj);
        }
    }
    push_segment(&s[seg_start..last_byte])?;
    joints.push(col);
    if headers.len() < MIN_COLS {
        return None;
    }
    Some((
        UnicodeBorder {
            joints,
            char_width: col + 1,
        },
        headers,
    ))
}

fn collapse_boxed_footer(raw: &str) -> Cow<'_, str> {
    let t = raw.trim();
    if !t.contains("   ") {
        return Cow::Borrowed(t);
    }
    let mut out = String::with_capacity(t.len().min(96));
    let mut spaces = 0usize;
    for c in t.chars() {
        if c == ' ' {
            spaces += 1;
            if spaces <= 2 {
                out.push(' ');
            }
        } else {
            spaces = 0;
            out.push(c);
        }
    }
    Cow::Owned(out)
}

fn slice_unicode_boxed_by_joints<'a>(
    line: &'a str,
    outer_bar: char,
    inner_bar: char,
    joints: &[usize],
    use_display_width: bool,
) -> Option<Vec<Cow<'a, str>>> {
    let mut joint_bytes = Vec::with_capacity(joints.len());
    let mut col = 0usize;
    let mut j_idx = 0usize;
    let last_j = joints.len().saturating_sub(1);
    let mut after_zwj = false;
    for (byte_idx, c) in line.char_indices() {
        let w = if use_display_width {
            display_width_step(c, &mut after_zwj)
        } else {
            1
        };
        if j_idx < joints.len() && col == joints[j_idx] && w > 0 {
            let expected = if j_idx == 0 || j_idx == last_j {
                outer_bar
            } else {
                inner_bar
            };
            if c != expected {
                return None;
            }
            joint_bytes.push(byte_idx);
            j_idx += 1;
        }
        col += w;
    }
    if j_idx != joints.len() || col != *joints.last()? + 1 {
        return None;
    }
    let mut trimmed = Vec::with_capacity(joints.len() - 1);
    for (seg_idx, pair) in joint_bytes.windows(2).enumerate() {
        let left_bar = if seg_idx == 0 { outer_bar } else { inner_bar };
        let piece = &line[pair[0] + left_bar.len_utf8()..pair[1]];
        trimmed.push(Cow::Borrowed(piece.trim_matches(' ')));
    }
    Some(trimmed)
}

/// Split a Unicode boxed row (`│ a │ b │`, `║ a │ b ║`, `┃ a │ b ┃`) into exact `ncols` cells.
fn split_unicode_boxed_row<'a>(
    line: &'a str,
    outer_bar: char,
    inner_bar: char,
    joints: &[usize],
    ncols: usize,
) -> Option<Vec<Cow<'a, str>>> {
    let inner = line.strip_prefix(outer_bar)?.strip_suffix(outer_bar)?;
    let mut cells = Vec::with_capacity(ncols);
    let mut overflow = false;
    for piece in inner.split(inner_bar) {
        if cells.len() == ncols {
            overflow = true;
            break;
        }
        cells.push(Cow::Borrowed(piece.trim_matches(' ')));
    }
    if !overflow && cells.len() == ncols {
        return Some(cells);
    }
    if overflow {
        return slice_unicode_boxed_by_joints(line, outer_bar, inner_bar, joints, false)
            .or_else(|| slice_unicode_boxed_by_joints(line, outer_bar, inner_bar, joints, true));
    }
    None
}

/// Detect `(outer_bar, inner_bar)` for a Unicode boxed row (handling double-outer/single-inner
/// like `║ a │ b ║` and heavy-outer/light-inner like `┃ a │ b ┃`).
fn detect_unicode_row_bars<'a>(
    line: &'a str,
    joints: &[usize],
    ncols: usize,
) -> Option<(char, char, Vec<Cow<'a, str>>)> {
    let (outer, _) = strip_unicode_vbar_outer(line)?;
    if let Some(cells) = split_unicode_boxed_row(line, outer, outer, joints, ncols) {
        return Some((outer, outer, cells));
    }
    if outer != '│'
        && let Some(cells) = split_unicode_boxed_row(line, outer, '│', joints, ncols)
    {
        return Some((outer, '│', cells));
    }
    None
}

fn parse_unicode_box<'a>(lines: &[SourceLine<'a>]) -> Option<ParsedTable<'a>> {
    let mut titles: Vec<Cow<'a, str>> = Vec::new();
    let mut idx = 0usize;

    while idx < lines.len() {
        let raw = lines[idx].text;
        if is_blank(raw) {
            idx += 1;
            continue;
        }
        let trimmed = trim_horizontal_end(raw);
        let indent = leading_spaces(trimmed);
        let body = &trimmed[indent..];

        if let Some(border) = parse_unicode_border(body, is_top_left, is_top_joint, is_top_right) {
            if border.ncols() >= MIN_COLS {
                break;
            }
            // Optional single-cell title box (`┌─────┐` / `│ Title │` / `├──┬──┤`)
            if border.ncols() == 1 && idx + 2 < lines.len() {
                let mid = trim_horizontal_end(lines[idx + 1].text);
                let next = trim_horizontal_end(lines[idx + 2].text);
                if leading_spaces(mid) == indent
                    && leading_spaces(next) == indent
                    && let Some((_, title_inner)) = strip_unicode_vbar_outer(&mid[indent..])
                    && let Some(next_border) = parse_unicode_border(
                        &next[indent..],
                        is_mid_left,
                        is_top_joint,
                        is_mid_right,
                    )
                    .or_else(|| {
                        parse_unicode_border(
                            &next[indent..],
                            is_top_left,
                            is_top_joint,
                            is_top_right,
                        )
                    })
                    && next_border.ncols() >= MIN_COLS
                    && next_border.char_width == border.char_width
                {
                    let title = title_inner.trim();
                    if !title.is_empty() && titles.len() < MAX_META_LINES {
                        titles.push(Cow::Borrowed(title));
                        idx += 2;
                        break;
                    }
                }
            }
            return None;
        }

        if parse_unicode_inline_header_border(body).is_some() {
            break;
        }

        if titles.len() >= MAX_META_LINES || !is_valid_title_line(raw, false) {
            return None;
        }
        titles.push(Cow::Borrowed(raw.trim()));
        idx += 1;
    }

    if idx + 4 >= lines.len() {
        return None;
    }
    let top_trimmed = trim_horizontal_end(lines[idx].text);
    let indent = leading_spaces(top_trimmed);
    let top_body = &top_trimmed[indent..];

    let (top, headers, col_types, hdr_outer, hdr_inner) =
        if let Some((inline_top, inline_headers)) = parse_unicode_inline_header_border(top_body) {
            // ClickHouse `PrettyCompact` style: column headers live inside the top border
            // (`┌─id─┬─name─┐`), followed immediately by boxed data rows (`│ ... │`).
            idx += 1;
            let first_body = trim_horizontal_end(lines.get(idx)?.text);
            if leading_spaces(first_body) != indent {
                return None;
            }
            let (bar_out, bar_in, _) = detect_unicode_row_bars(
                &first_body[indent..],
                &inline_top.joints,
                inline_top.ncols(),
            )?;
            (inline_top, inline_headers, None, bar_out, bar_in)
        } else {
            let top = parse_unicode_border(top_body, is_top_left, is_top_joint, is_top_right)
                .or_else(|| {
                    parse_unicode_border(top_body, is_mid_left, is_top_joint, is_mid_right)
                })?;
            let ncols = top.ncols();
            if ncols < MIN_COLS {
                return None;
            }
            idx += 1;

            // Header row 1 (supports uniform `│`/`┃`/`║` as well as mixed `║..│..║` / `┃..│..┃`)
            let h1_trimmed = trim_horizontal_end(lines.get(idx)?.text);
            if leading_spaces(h1_trimmed) != indent {
                return None;
            }
            let (hdr_outer, hdr_inner, headers) =
                detect_unicode_row_bars(&h1_trimmed[indent..], &top.joints, ncols)?;
            if headers.iter().all(|h| h.is_empty()) {
                return None;
            }
            idx += 1;

            // Optional DuckDB column type row before `├─┼─┤` header divider
            let mut col_types = None;
            let next_trimmed = trim_horizontal_end(lines.get(idx)?.text);
            if leading_spaces(next_trimmed) != indent {
                return None;
            }
            let next_body = &next_trimmed[indent..];
            if let Some(div) =
                parse_unicode_border(next_body, is_mid_left, is_mid_joint, is_mid_right)
            {
                if div.joints != top.joints {
                    return None;
                }
                idx += 1;
            } else {
                let maybe_types =
                    split_unicode_boxed_row(next_body, hdr_outer, hdr_inner, &top.joints, ncols)?;
                if !maybe_types.iter().all(|c| is_column_type(c)) {
                    return None;
                }
                col_types = Some(maybe_types);
                idx += 1;

                let div_trimmed = trim_horizontal_end(lines.get(idx)?.text);
                if leading_spaces(div_trimmed) != indent {
                    return None;
                }
                let div = parse_unicode_border(
                    &div_trimmed[indent..],
                    is_mid_left,
                    is_mid_joint,
                    is_mid_right,
                )?;
                if div.joints != top.joints {
                    return None;
                }
                idx += 1;
            }
            (top, headers, col_types, hdr_outer, hdr_inner)
        };
    let ncols = top.ncols();

    // Data rows + optional per-row dividers + bottom border (or DuckDB merged footer band).
    // Supports `HEAVY_HEAD`/`DOUBLE_HEAD` where header uses `┃`/`║` and body consistently uses `│`.
    let mut body_bars: Option<(char, char)> = None;
    let mut rows: Vec<ParsedRow<'a>> = Vec::with_capacity(lines.len().saturating_sub(idx));
    let mut box_footers: Vec<Cow<'a, str>> = Vec::new();
    let mut used_row_dividers = false;
    let mut rows_since_divider = 0usize;
    let mut closed = false;

    while idx < lines.len() {
        let raw = lines[idx].text;
        let trimmed = trim_horizontal_end(raw);
        if leading_spaces(trimmed) != indent {
            return None;
        }
        let body = &trimmed[indent..];

        // Standard bottom border (`└─┴─┘`)
        if let Some(bot) = parse_unicode_border(body, is_bot_left, is_bot_joint, is_bot_right) {
            if bot.joints != top.joints || rows_since_divider == 0 {
                return None;
            }
            if used_row_dividers && rows_since_divider != 1 {
                return None;
            }
            closed = true;
            idx += 1;
            break;
        }

        // DuckDB merged bottom footer band (`├─┴─┴─┤` + 1..=2 single-cell footer lines + `└─────┘`)
        if let Some(foot_div) = parse_unicode_border(body, is_mid_left, is_bot_joint, is_mid_right)
            && foot_div.joints == top.joints
        {
            if rows_since_divider == 0 || (used_row_dividers && rows_since_divider != 1) {
                return None;
            }
            let expected_foot_bar = body_bars.map_or(hdr_outer, |(o, _)| o);
            idx += 1;
            let mut inner_closed = false;
            while idx < lines.len() {
                let ft = trim_horizontal_end(lines[idx].text);
                if leading_spaces(ft) != indent {
                    return None;
                }
                let fb = &ft[indent..];
                if let Some(bot) = parse_unicode_border(fb, is_bot_left, is_bot_joint, is_bot_right)
                    && bot.ncols() == 1
                    && bot.char_width == top.char_width
                {
                    inner_closed = true;
                    idx += 1;
                    break;
                }
                let (bar, inner) = strip_unicode_vbar_outer(fb)?;
                if bar != expected_foot_bar || box_footers.len() >= MAX_META_LINES {
                    return None;
                }
                let text = collapse_boxed_footer(inner);
                if !is_valid_footer_line(&text) {
                    return None;
                }
                box_footers.push(text);
                idx += 1;
            }
            if !inner_closed || box_footers.is_empty() {
                return None;
            }
            closed = true;
            break;
        }

        // Internal row divider (`├─┼─┤`)
        if let Some(mid) = parse_unicode_border(body, is_mid_left, is_mid_joint, is_mid_right) {
            if mid.joints != top.joints {
                return None;
            }
            if rows_since_divider != 1 || (!used_row_dividers && rows.len() != 1) {
                return None;
            }
            used_row_dividers = true;
            rows_since_divider = 0;
            idx += 1;
            continue;
        }

        // Data row (`│ ... │`, `┃ ... ┃`, `║ ... ║`, or mixed outer/inner)
        if used_row_dividers && rows_since_divider >= 1 {
            return None;
        }
        let cells = if let Some((b_out, b_in)) = body_bars {
            split_unicode_boxed_row(body, b_out, b_in, &top.joints, ncols)?
        } else {
            let (b_out, b_in, parsed_cells) = detect_unicode_row_bars(body, &top.joints, ncols)?;
            let compatible = (b_out == hdr_outer && b_in == hdr_inner)
                || (b_out == '│' && b_in == '│' && matches!(hdr_outer, '┃' | '║'));
            if !compatible {
                return None;
            }
            body_bars = Some((b_out, b_in));
            parsed_cells
        };
        rows.push(ParsedRow {
            line_no: lines[idx].line_no,
            cells,
        });
        rows_since_divider += 1;
        idx += 1;
    }

    if !closed || rows.len() < MIN_ROWS {
        return None;
    }

    let footers = collect_footers(&lines[idx..], &box_footers)?;
    Some(ParsedTable {
        kind: TableKind::UnicodeBox,
        titles,
        headers,
        col_types,
        rows,
        row_end_lines: None,
        footers,
    })
}

// --- Parser 3: PostgreSQL Aligned & Unicode Aligned ---

fn parse_aligned_separator(
    s: &str,
    dash_ok: fn(char) -> bool,
    joint_ok: fn(char) -> bool,
) -> Option<Vec<usize>> {
    let mut joints = Vec::new();
    let mut seg_dashes = 0usize;
    let mut total_dashes = 0usize;
    let mut count = 0usize;
    for (i, c) in s.chars().enumerate() {
        count = i + 1;
        if joint_ok(c) {
            if seg_dashes == 0 {
                return None;
            }
            joints.push(i);
            seg_dashes = 0;
        } else if dash_ok(c) {
            seg_dashes += 1;
            total_dashes += 1;
        } else {
            return None;
        }
    }
    if count < 3 || seg_dashes == 0 {
        return None;
    }
    let ncols = joints.len() + 1;
    if ncols < MIN_COLS || total_dashes < ncols * 2 {
        return None;
    }
    Some(joints)
}

fn parse_aligned_table<'a>(
    lines: &[SourceLine<'a>],
    kind: TableKind,
    delim: char,
    dash_ok: fn(char) -> bool,
    joint_ok: fn(char) -> bool,
) -> Option<ParsedTable<'a>> {
    // Locate separator line within the first few lines (allowing 0..=2 title lines
    // and optional blank line before header).
    let max_sep_idx = (MAX_META_LINES + 3).min(lines.len().saturating_sub(MIN_ROWS));
    let mut found = None;
    for (sep_idx, line) in lines.iter().enumerate().take(max_sep_idx + 1).skip(1) {
        let trimmed = trim_horizontal_end(line.text);
        let indent = leading_spaces(trimmed);
        if let Some(joints) = parse_aligned_separator(&trimmed[indent..], dash_ok, joint_ok) {
            found = Some((sep_idx, indent, joints));
            break;
        }
    }
    let (sep_idx, indent, joints) = found?;
    let ncols = joints.len() + 1;

    // Header must sit directly above the separator line. Column 1 may be
    // centered or right-aligned (leading spaces >= separator indent).
    let header_idx = sep_idx - 1;
    let header_raw = lines[header_idx].text.trim_end_matches(' ');
    if is_blank(header_raw) || leading_spaces(header_raw) < indent {
        return None;
    }
    let header_body = &header_raw[indent..];
    // Reject outer-delimited lines (handled by ASCII grid / Markdown / Unicode box).
    let ht = header_body.trim_matches(' ');
    if ht.starts_with(delim) && ht.ends_with(delim) {
        return None;
    }
    let (_, headers) = split_unboxed_row(header_body, delim, &joints, ncols)?;
    if headers.iter().all(|h| h.is_empty()) {
        return None;
    }

    // Any leading non-blank lines before header must be clean title lines
    // without column delimiters (rejects multi-line headers or stray tables).
    let mut titles: Vec<Cow<'a, str>> = Vec::new();
    for line in &lines[..header_idx] {
        if is_blank(line.text) {
            continue;
        }
        if titles.len() >= MAX_META_LINES || !is_valid_title_line(line.text, false) {
            return None;
        }
        titles.push(Cow::Borrowed(line.text.trim()));
    }

    // Parse data rows until blank line or footer.
    let est_rows = lines.len().saturating_sub(sep_idx + 1);
    let mut rows: Vec<ParsedRow<'a>> = Vec::with_capacity(est_rows);
    let mut raw_rows: Vec<Vec<&'a str>> = Vec::with_capacity(est_rows);
    let mut idx = sep_idx + 1;

    while idx < lines.len() {
        let raw = lines[idx].text;
        if is_blank(raw) {
            break;
        }
        let trimmed = raw.trim_end_matches(' ');
        if leading_spaces(trimmed) < indent {
            // Might be an unindented footer like `(50 rows)` or `Time: ...`.
            if is_valid_footer_line(raw) {
                break;
            }
            return None;
        }
        let body = &trimmed[indent..];
        if !body.contains(delim) {
            if is_valid_footer_line(raw) {
                break;
            }
            return None;
        }
        let (raw_cells, cells) = split_unboxed_row(body, delim, &joints, ncols)?;
        raw_rows.push(raw_cells);
        rows.push(ParsedRow {
            line_no: lines[idx].line_no,
            cells,
        });
        idx += 1;
    }

    if rows.len() < MIN_ROWS {
        return None;
    }

    // Detect psql multi-line / wrapped cell continuation markers (`+` or `↵`
    // sitting flush against `|` or at line end before a blank-prefix row).
    if has_psql_continuation(&raw_rows, &rows) {
        return None;
    }

    let footers = collect_footers(&lines[idx..], &[])?;
    Some(ParsedTable {
        kind,
        titles,
        headers,
        col_types: None,
        rows,
        row_end_lines: None,
        footers,
    })
}

fn has_psql_continuation(raw_rows: &[Vec<&str>], rows: &[ParsedRow<'_>]) -> bool {
    let ncols = rows[0].cells.len();
    for col in 0..ncols.saturating_sub(1) {
        let any_space_pad = raw_rows.iter().any(|r| r[col].ends_with(' '));
        if !any_space_pad {
            continue;
        }
        for (i, r) in raw_rows.iter().enumerate() {
            if (r[col].ends_with('+') || r[col].ends_with('↵'))
                && i + 1 < rows.len()
                && rows[i + 1]
                    .cells
                    .iter()
                    .enumerate()
                    .any(|(c, v)| c != col && v.is_empty())
            {
                return true;
            }
        }
    }
    let last_col = ncols - 1;
    for (i, r) in raw_rows.iter().enumerate() {
        let last = r[last_col];
        if (last.ends_with(" +") || last.ends_with('↵'))
            && i + 1 < rows.len()
            && rows[i + 1].cells[..last_col].iter().all(|v| v.is_empty())
        {
            return true;
        }
    }
    false
}

fn parse_psql_aligned<'a>(lines: &[SourceLine<'a>]) -> Option<ParsedTable<'a>> {
    parse_aligned_table(
        lines,
        TableKind::PsqlAligned,
        '|',
        |c| c == '-',
        |c| c == '+',
    )
    .or_else(|| {
        parse_aligned_table(
            lines,
            TableKind::PsqlAligned,
            '|',
            |c| c == '=',
            |c| c == '+',
        )
    })
}

fn parse_unicode_aligned<'a>(lines: &[SourceLine<'a>]) -> Option<ParsedTable<'a>> {
    parse_aligned_table(
        lines,
        TableKind::UnicodeAligned,
        '│',
        is_h_bar,
        is_mid_joint,
    )
}

// --- Parser 4: Standalone Markdown Pipe Table ---

fn parse_markdown_separator(trimmed: &str) -> Option<(usize, Vec<usize>)> {
    if trimmed.len() < 5 || !trimmed.starts_with('|') || !trimmed.ends_with('|') {
        return None;
    }
    let mut joints = Vec::new();
    for (ci, c) in trimmed.chars().enumerate() {
        if c == '|' {
            joints.push(ci);
        }
    }
    let ncols = joints.len().saturating_sub(1);
    if ncols < MIN_COLS {
        return None;
    }
    let inner = &trimmed[1..trimmed.len() - 1];
    let mut total_dashes = 0usize;
    for seg in inner.split('|') {
        let t = seg.trim_matches([' ', '\t']);
        if t.is_empty() {
            return None;
        }
        let no_lead = t.strip_prefix(':').unwrap_or(t);
        let core = no_lead.strip_suffix(':').unwrap_or(no_lead);
        if core.is_empty() || !core.bytes().all(|b| b == b'-') {
            return None;
        }
        total_dashes += core.len();
    }
    if total_dashes < ncols * 2 {
        return None;
    }
    Some((ncols, joints))
}

/// Split a Markdown pipe row on unescaped `|`, falling back to column-aligned
/// `|` offsets when a cell contains an unescaped literal `|`.
fn split_markdown_row<'a>(
    trimmed: &'a str,
    sep_joints: &[usize],
    ncols: usize,
) -> Option<Vec<Cow<'a, str>>> {
    if !has_unescaped_closing_pipe(trimmed) {
        return None;
    }
    let inner = &trimmed[1..trimmed.len() - 1];
    let mut cells: Vec<Cow<'a, str>> = Vec::with_capacity(ncols);
    let mut start = 0usize;
    let bytes = inner.as_bytes();
    let mut i = 0usize;
    let mut overflow = false;
    while i < bytes.len() {
        if bytes[i] == b'|' {
            // Count consecutive preceding backslashes to distinguish `\|` from `\\|`.
            let mut bs = 0usize;
            let mut j = i;
            while j > start && bytes[j - 1] == b'\\' {
                bs += 1;
                j -= 1;
            }
            if bs.is_multiple_of(2) {
                if cells.len() == ncols {
                    overflow = true;
                    break;
                }
                cells.push(Cow::Borrowed(inner[start..i].trim_matches(' ')));
                start = i + 1;
            }
        }
        i += 1;
    }
    if !overflow {
        if cells.len() == ncols {
            overflow = true;
        } else {
            cells.push(Cow::Borrowed(inner[start..].trim_matches(' ')));
        }
    }

    if !overflow && cells.len() == ncols {
        return Some(cells);
    }
    if overflow {
        return slice_by_char_joints(trimmed, '|', sep_joints, true).map(|(_, trimmed)| trimmed);
    }
    None
}

fn parse_markdown_pipe<'a>(lines: &[SourceLine<'a>]) -> Option<ParsedTable<'a>> {
    let mut titles: Vec<Cow<'a, str>> = Vec::new();
    let mut idx = 0usize;

    // Allow at most 1 short heading/title line before a standalone Markdown table.
    while idx < lines.len() {
        let raw = lines[idx].text;
        if is_blank(raw) {
            idx += 1;
            continue;
        }
        let trimmed = trim_markdown_line(raw);
        if has_unescaped_closing_pipe(trimmed) {
            break;
        }
        if !titles.is_empty() || !is_valid_title_line(raw, true) {
            return None;
        }
        titles.push(Cow::Borrowed(raw.trim()));
        idx += 1;
    }

    if idx + 1 + MIN_MARKDOWN_ROWS > lines.len() {
        return None;
    }

    let sep_trimmed = trim_markdown_line(lines[idx + 1].text);
    let (ncols, sep_joints) = parse_markdown_separator(sep_trimmed)?;
    let header_trimmed = trim_markdown_line(lines[idx].text);
    let headers = split_markdown_row(header_trimmed, &sep_joints, ncols)?;
    if headers.iter().all(|h| h.is_empty()) {
        return None;
    }

    let mut rows: Vec<ParsedRow<'a>> = Vec::with_capacity(lines.len().saturating_sub(idx + 2));
    let mut cur = idx + 2;
    while cur < lines.len() {
        let raw = lines[cur].text;
        if is_blank(raw) {
            break;
        }
        let trimmed = trim_markdown_line(raw);
        if !has_unescaped_closing_pipe(trimmed) {
            if is_valid_footer_line(raw) {
                break;
            }
            return None;
        }
        // Reject a second separator row inside the body (concatenated tables).
        if parse_markdown_separator(trimmed).is_some() {
            return None;
        }
        let cells = split_markdown_row(trimmed, &sep_joints, ncols)?;
        rows.push(ParsedRow {
            line_no: lines[cur].line_no,
            cells,
        });
        cur += 1;
    }

    if rows.len() < MIN_MARKDOWN_ROWS {
        return None;
    }

    let footers = collect_footers(&lines[cur..], &[])?;
    Some(ParsedTable {
        kind: TableKind::MarkdownPipe,
        titles,
        headers,
        col_types: None,
        rows,
        row_end_lines: None,
        footers,
    })
}

// --- Parser 5: Simple Underlined Columns (`sqlite3 -column`, `tabulate simple`, `az --output table`) ---

/// Parse a dashed underline line (`----  -------  ----------`) into `(start_col, end_col)` char spans.
fn parse_underline_spans(s: &str) -> Option<Vec<(usize, usize)>> {
    let mut fill: Option<char> = None;
    let mut spans = Vec::new();
    let mut cur_start: Option<usize> = None;
    let mut char_idx = 0usize;
    for c in s.chars() {
        if c == ' ' {
            if let Some(st) = cur_start.take() {
                if char_idx - st < 2 {
                    return None;
                }
                spans.push((st, char_idx));
            }
        } else if matches!(c, '-' | '=' | '─' | '━' | '═') {
            if let Some(f) = fill {
                if f != c {
                    return None;
                }
            } else {
                fill = Some(c);
            }
            if cur_start.is_none() {
                cur_start = Some(char_idx);
            }
        } else {
            return None;
        }
        char_idx += 1;
    }
    if let Some(st) = cur_start {
        if char_idx - st < 2 {
            return None;
        }
        spans.push((st, char_idx));
    }
    (spans.len() >= MIN_COLS).then_some(spans)
}

/// Char at column offset `col` (or `' '` if past line end), using either
/// terminal display width or raw character count, with an O(1) ASCII fast path.
fn char_at_col(s: &str, target_col: usize, use_display_width: bool) -> Option<char> {
    if s.is_ascii() {
        return Some(
            s.as_bytes()
                .get(target_col)
                .copied()
                .map_or(' ', char::from),
        );
    }
    let mut col = 0usize;
    let mut after_zwj = false;
    for c in s.chars() {
        let w = if use_display_width {
            display_width_step(c, &mut after_zwj)
        } else {
            1
        };
        if col == target_col && w > 0 {
            return Some(c);
        }
        if col > target_col {
            return None;
        }
        col += w;
    }
    Some(' ')
}

/// Slice a line at exact column `cuts` (every `cut` must be `' '` or past EOL).
fn slice_by_gutter_cuts<'a>(
    line: &'a str,
    cuts: &[usize],
    use_display_width: bool,
) -> Option<Vec<Cow<'a, str>>> {
    if line.is_ascii() {
        let bytes = line.as_bytes();
        let mut cells = Vec::with_capacity(cuts.len() + 1);
        let mut start = 0usize;
        for &cut in cuts {
            let end = cut.min(bytes.len());
            if cut < bytes.len() && bytes[cut] != b' ' {
                return None;
            }
            cells.push(Cow::Borrowed(line[start..end].trim_matches(' ')));
            start = end;
        }
        cells.push(Cow::Borrowed(line[start..].trim_matches(' ')));
        return Some(cells);
    }
    let mut cut_bytes = Vec::with_capacity(cuts.len());
    let mut col = 0usize;
    let mut c_idx = 0usize;
    let mut after_zwj = false;
    for (byte_idx, ch) in line.char_indices() {
        let w = if use_display_width {
            display_width_step(ch, &mut after_zwj)
        } else {
            1
        };
        while c_idx < cuts.len() && col == cuts[c_idx] && w > 0 {
            if ch != ' ' {
                return None;
            }
            cut_bytes.push(byte_idx);
            c_idx += 1;
        }
        if c_idx < cuts.len() && col > cuts[c_idx] {
            return None;
        }
        col += w;
    }
    while c_idx < cuts.len() {
        cut_bytes.push(line.len());
        c_idx += 1;
    }
    let mut cells = Vec::with_capacity(cuts.len() + 1);
    let mut start = 0usize;
    for &end in &cut_bytes {
        let piece = &line[start..end];
        cells.push(Cow::Borrowed(piece.trim_matches(' ')));
        start = end;
    }
    cells.push(Cow::Borrowed(line[start..].trim_matches(' ')));
    Some(cells)
}

fn find_gutter_cuts_mode(
    lines: &[&str],
    spans: &[(usize, usize)],
    use_display_width: bool,
) -> Option<Vec<usize>> {
    let mut cuts = Vec::with_capacity(spans.len().saturating_sub(1));
    for pair in spans.windows(2) {
        let lo = pair[0].1;
        let hi = pair[1].0;
        if lo >= hi {
            return None;
        }
        // Prefer the column right before the next column starts (keeps trailing spaces cleanly out).
        let mut chosen = None;
        for col in (lo..hi).rev() {
            if lines
                .iter()
                .all(|l| char_at_col(l, col, use_display_width) == Some(' '))
            {
                chosen = Some(col);
                break;
            }
        }
        cuts.push(chosen?);
    }
    Some(cuts)
}

/// Find gutter cuts trying display-width alignment first (wcwidth-padded CJK/emoji
/// tables), falling back to char-count alignment (e.g. `sqlite3 -column` / naive
/// string formatters) if display-width fails.
fn find_gutter_cuts(lines: &[&str], spans: &[(usize, usize)]) -> Option<(Vec<usize>, bool)> {
    if let Some(cuts) = find_gutter_cuts_mode(lines, spans, true) {
        return Some((cuts, true));
    }
    if lines.iter().any(|l| !l.is_ascii())
        && let Some(cuts) = find_gutter_cuts_mode(lines, spans, false)
    {
        return Some((cuts, false));
    }
    None
}

fn parse_simple_underlined<'a>(lines: &[SourceLine<'a>]) -> Option<ParsedTable<'a>> {
    let max_sep_idx = (MAX_META_LINES + 3).min(lines.len().saturating_sub(MIN_ROWS));
    let mut found = None;
    for (sep_idx, line) in lines.iter().enumerate().take(max_sep_idx + 1).skip(1) {
        let trimmed = trim_horizontal_end(line.text);
        let indent = leading_spaces(trimmed);
        if let Some(spans) = parse_underline_spans(&trimmed[indent..]) {
            found = Some((sep_idx, indent, spans));
            break;
        }
    }
    let (sep_idx, indent, spans) = found?;
    let header_idx = sep_idx - 1;
    let header_raw = trim_horizontal_end(lines[header_idx].text);
    if is_blank(header_raw)
        || leading_spaces(header_raw) < indent
        || header_raw.contains('\t')
        || header_raw.contains('|')
        || header_raw.contains('│')
    {
        return None;
    }
    let header_body = &header_raw[indent..];

    let mut titles: Vec<Cow<'a, str>> = Vec::new();
    for line in &lines[..header_idx] {
        if is_blank(line.text) {
            continue;
        }
        if titles.len() >= MAX_META_LINES || !is_valid_title_line(line.text, false) {
            return None;
        }
        titles.push(Cow::Borrowed(line.text.trim()));
    }

    let mut body_slices: Vec<(usize, &'a str)> = Vec::new();
    let mut idx = sep_idx + 1;
    while idx < lines.len() {
        let raw = lines[idx].text;
        if is_blank(raw) {
            break;
        }
        let trimmed = trim_horizontal_end(raw);
        if leading_spaces(trimmed) < indent {
            if is_valid_footer_line(raw) {
                break;
            }
            return None;
        }
        let body = &trimmed[indent..];
        // Stop cleanly at an optional closing underline matching the header separator.
        if parse_underline_spans(body).as_deref() == Some(spans.as_slice()) {
            idx += 1;
            break;
        }
        if body.contains('\t') {
            return None;
        }
        body_slices.push((lines[idx].line_no, body));
        idx += 1;
    }

    if body_slices.len() < MIN_ROWS {
        return None;
    }

    let mut all_lines: Vec<&str> = Vec::with_capacity(body_slices.len() + 1);
    all_lines.push(header_body);
    all_lines.extend(body_slices.iter().map(|(_, s)| *s));
    let (cuts, use_display_width) = find_gutter_cuts(&all_lines, &spans)?;
    let headers = slice_by_gutter_cuts(header_body, &cuts, use_display_width)?;
    if headers.iter().any(|h| h.is_empty()) {
        return None;
    }

    let mut rows = Vec::with_capacity(body_slices.len());
    for (line_no, body) in body_slices {
        let cells = slice_by_gutter_cuts(body, &cuts, use_display_width)?;
        if cells.iter().all(|c| c.is_empty()) {
            return None;
        }
        rows.push(ParsedRow { line_no, cells });
    }

    let footers = collect_footers(&lines[idx..], &[])?;
    Some(ParsedTable {
        kind: TableKind::SimpleUnderlined,
        titles,
        headers,
        col_types: None,
        rows,
        row_end_lines: None,
        footers,
    })
}

// --- Parser 6: Strict ALL-CAPS Whitespace-Aligned CLI Table (`kubectl`, `docker`, `helm`, `gh`) ---

fn is_cli_caps_header_cell(s: &str) -> bool {
    if s.len() < 2 || s.len() > 32 {
        return false;
    }
    let mut has_upper = false;
    let mut prev_space = false;
    for c in s.chars() {
        if c.is_ascii_uppercase() {
            has_upper = true;
            prev_space = false;
        } else if c.is_ascii_digit() || matches!(c, '_' | '-' | '/' | '%' | '.') {
            prev_space = false;
        } else if c == ' ' && !prev_space {
            prev_space = true;
        } else {
            return false;
        }
    }
    has_upper && !prev_space
}

/// Split an ALL-CAPS header line on `>= 2` consecutive spaces into `(start_col, end_col)` spans.
fn parse_caps_header_spans(line: &str) -> Option<Vec<(usize, usize)>> {
    if line.is_empty()
        || line.starts_with(' ')
        || line.contains('\t')
        || line.contains('|')
        || line.contains('│')
        || line.contains('{')
        || line.contains('}')
        || line.contains(';')
        || line.contains('=')
        || line.contains(':')
    {
        return None;
    }
    let bytes = line.as_bytes();
    let mut spans = Vec::new();
    let mut i = 0usize;
    let mut start = 0usize;
    while i < bytes.len() {
        if bytes[i] == b' ' {
            let gap_start = i;
            while i < bytes.len() && bytes[i] == b' ' {
                i += 1;
            }
            if i - gap_start >= 2 {
                let token = &line[start..gap_start];
                if !is_cli_caps_header_cell(token) {
                    return None;
                }
                spans.push((start, gap_start));
                start = i;
            }
        } else {
            i += 1;
        }
    }
    if start < bytes.len() {
        let token = &line[start..];
        if !is_cli_caps_header_cell(token) {
            return None;
        }
        spans.push((start, bytes.len()));
    }
    (3..=64).contains(&spans.len()).then_some(spans)
}

fn parse_whitespace_aligned<'a>(lines: &[SourceLine<'a>]) -> Option<ParsedTable<'a>> {
    if lines.len() < MIN_WHITESPACE_ROWS + 1 {
        return None;
    }
    let header_trimmed = trim_horizontal_end(lines[0].text);
    let indent = leading_spaces(header_trimmed);
    let header_body = &header_trimmed[indent..];
    let spans = parse_caps_header_spans(header_body)?;
    let ncols = spans.len();

    let mut body_slices: Vec<(usize, &'a str)> = Vec::new();
    let mut idx = 1usize;
    while idx < lines.len() {
        let raw = lines[idx].text;
        if is_blank(raw) {
            break;
        }
        let trimmed = trim_horizontal_end(raw);
        if leading_spaces(trimmed) < indent {
            if is_valid_footer_line(raw) {
                break;
            }
            return None;
        }
        let body = &trimmed[indent..];
        if body.contains('\t')
            || body.contains('|')
            || body.contains('│')
            || body.contains('{')
            || body.contains('}')
        {
            return None;
        }
        // Reject indented continuation rows (column 0 must start flush with header col 0).
        if body.starts_with(' ') {
            return None;
        }
        body_slices.push((lines[idx].line_no, body));
        idx += 1;
    }

    if body_slices.len() < MIN_WHITESPACE_ROWS {
        return None;
    }

    let mut all_lines: Vec<&str> = Vec::with_capacity(body_slices.len() + 1);
    all_lines.push(header_body);
    all_lines.extend(body_slices.iter().map(|(_, s)| *s));
    let (cuts, use_display_width) = find_gutter_cuts(&all_lines, &spans)?;
    let headers = slice_by_gutter_cuts(header_body, &cuts, use_display_width)?;
    if headers.len() != ncols || headers.iter().any(|h| h.is_empty()) {
        return None;
    }

    let mut rows = Vec::with_capacity(body_slices.len());
    for (line_no, body) in body_slices {
        let cells = slice_by_gutter_cuts(body, &cuts, use_display_width)?;
        if cells.len() != ncols
            || cells[0].is_empty()
            || cells.iter().filter(|c| !c.is_empty()).count() < 2
        {
            return None;
        }
        rows.push(ParsedRow { line_no, cells });
    }

    let footers = collect_footers(&lines[idx..], &[])?;
    Some(ParsedTable {
        kind: TableKind::WhitespaceAligned,
        titles: Vec::new(),
        headers,
        col_types: None,
        rows,
        row_end_lines: None,
        footers,
    })
}

// --- Parser 7: Expanded Vertical Record Display (`psql \x` & `mysql \G`) ---

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PsqlVerticalStyle {
    delim: char,
    boxed: bool,
}

fn is_valid_vertical_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 128
        && !key.contains(['\t', '\n', '\r', '{', '}', '[', ']', '|', '│'])
        && !key.ends_with(['.', '!', '?'])
}

/// Parse a `psql \x` record header banner (`-[ RECORD N ]----+----`,
/// `+-[ RECORD N ]----+----+`, `─[ RECORD N ]────┼────`,
/// `┌─[ RECORD N ]───┬───┐`, or `├─[ RECORD N ]───┼───┤`).
fn parse_psql_record_header(body: &str, is_first: bool) -> Option<(usize, PsqlVerticalStyle)> {
    // Fast-path guard: every `psql \x` record banner contains `[ RECORD `.
    if !body.contains("[ RECORD ") {
        return None;
    }

    // 1. Boxed ASCII (`+-[ RECORD N ]----+----+`)
    if let Some(after_open) = body.strip_prefix("+-[ RECORD ") {
        let (num_str, rest) = after_open.split_once(" ]")?;
        let rec_no = parse_positive_record_no(num_str)?;
        let inner = rest.strip_suffix('+')?;
        if inner.is_empty() || !inner.bytes().all(|b| b == b'-' || b == b'+') {
            return None;
        }
        return Some((
            rec_no,
            PsqlVerticalStyle {
                delim: '|',
                boxed: true,
            },
        ));
    }

    // 2. Unboxed ASCII (`-[ RECORD N ]----+----` or `-[ RECORD N ]----`)
    if let Some(after_open) = body.strip_prefix("-[ RECORD ") {
        let (num_str, rest) = after_open.split_once(" ]")?;
        let rec_no = parse_positive_record_no(num_str)?;
        if !rest.bytes().all(|b| b == b'-' || b == b'+') {
            return None;
        }
        return Some((
            rec_no,
            PsqlVerticalStyle {
                delim: '|',
                boxed: false,
            },
        ));
    }

    // 3. Unboxed Unicode (`─[ RECORD N ]────┼────`)
    if let Some(after_bar) = body.strip_prefix('─').or_else(|| body.strip_prefix('━'))
        && let Some(after_open) = after_bar.strip_prefix("[ RECORD ")
    {
        let (num_str, rest) = after_open.split_once(" ]")?;
        let rec_no = parse_positive_record_no(num_str)?;
        if !rest
            .chars()
            .all(|c| is_h_bar(c) || is_mid_joint(c) || is_top_joint(c))
        {
            return None;
        }
        return Some((
            rec_no,
            PsqlVerticalStyle {
                delim: '│',
                boxed: false,
            },
        ));
    }

    // 4. Boxed Unicode (`┌─[ RECORD 1 ]───┬───┐` / `├─[ RECORD 2 ]───┼───┤`)
    let mut chars = body.chars();
    let first = chars.next()?;
    let last = chars.next_back()?;
    let outer_ok = if is_first {
        is_top_left(first) && is_top_right(last)
    } else {
        is_mid_left(first) && is_mid_right(last)
    };
    if outer_ok {
        let inner = &body[first.len_utf8()..body.len() - last.len_utf8()];
        let after_bar = inner.trim_start_matches(is_h_bar);
        if after_bar.len() < inner.len()
            && let Some(after_open) = after_bar.strip_prefix("[ RECORD ")
            && let Some((num_str, rest)) = after_open.split_once(" ]")
            && let Some(rec_no) = parse_positive_record_no(num_str)
            && !rest.is_empty()
            && rest
                .chars()
                .all(|c| is_h_bar(c) || is_top_joint(c) || is_mid_joint(c))
        {
            return Some((
                rec_no,
                PsqlVerticalStyle {
                    delim: '│',
                    boxed: true,
                },
            ));
        }
    }

    None
}

fn parse_positive_record_no(num_str: &str) -> Option<usize> {
    if num_str.is_empty() || !num_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n: usize = num_str.parse().ok()?;
    (n >= 1).then_some(n)
}

fn is_psql_vertical_bottom_border(body: &str, style: PsqlVerticalStyle) -> bool {
    if !style.boxed {
        return false;
    }
    if style.delim == '|' {
        parse_ascii_border(body).is_some_and(|b| b.ncols() == 2)
    } else {
        parse_unicode_border(body, is_bot_left, is_bot_joint, is_bot_right)
            .is_some_and(|b| b.ncols() == 2)
    }
}

fn parse_psql_vertical_field<'a>(
    body: &'a str,
    style: PsqlVerticalStyle,
) -> Option<(Cow<'a, str>, Cow<'a, str>)> {
    let inner = if style.boxed {
        body.strip_prefix(style.delim)?.strip_suffix(style.delim)?
    } else {
        body
    };
    let (raw_key, raw_val) = inner.split_once(style.delim)?;
    // Reject psql wrapped/multi-line value continuations (`      | line 2` or
    // `      +` flush against the separator) by requiring a non-empty key cell.
    if raw_key.contains('\t') {
        return None;
    }
    let key = raw_key.trim_matches(' ');
    if !is_valid_vertical_key(key) {
        return None;
    }
    let val = raw_val.trim_matches(' ');
    // Reject psql multi-line explicit continuation marker (`+` or `↵` at EOL of value
    // when immediately followed by a blank-key continuation; also rejected on next line).
    Some((Cow::Borrowed(key), Cow::Borrowed(val)))
}

fn parse_psql_vertical<'a>(lines: &[SourceLine<'a>]) -> Option<ParsedTable<'a>> {
    let mut titles: Vec<Cow<'a, str>> = Vec::new();
    let mut idx = 0usize;

    while idx < lines.len() {
        let raw = lines[idx].text;
        if is_blank(raw) {
            idx += 1;
            continue;
        }
        let trimmed = trim_horizontal_end(raw);
        let indent = leading_spaces(trimmed);
        let body = &trimmed[indent..];
        if parse_psql_record_header(body, true).is_some() {
            break;
        }
        if titles.len() >= MAX_META_LINES || !is_valid_title_line(raw, false) {
            return None;
        }
        titles.push(Cow::Borrowed(raw.trim()));
        idx += 1;
    }

    if idx >= lines.len() {
        return None;
    }
    let first_trimmed = trim_horizontal_end(lines[idx].text);
    let indent = leading_spaces(first_trimmed);
    let (first_rec_no, style) = parse_psql_record_header(&first_trimmed[indent..], true)?;
    if first_rec_no != 1 {
        return None;
    }

    let mut headers: Vec<Cow<'a, str>> = Vec::new();
    let mut rows: Vec<ParsedRow<'a>> = Vec::new();
    let mut row_end_lines: Vec<usize> = Vec::new();
    let mut closed_box = !style.boxed;

    let mut cur_start_line = lines[idx].line_no;
    let mut cur_end_line = cur_start_line;
    let mut cur_keys: Vec<Cow<'a, str>> = Vec::new();
    let mut cur_vals: Vec<Cow<'a, str>> = Vec::new();
    let mut expected_rec_no = 1usize;
    let mut in_record = true;
    idx += 1;

    let finish_record = |headers: &mut Vec<Cow<'a, str>>,
                         rows: &mut Vec<ParsedRow<'a>>,
                         row_end_lines: &mut Vec<usize>,
                         cur_start_line: usize,
                         cur_end_line: usize,
                         cur_keys: &mut Vec<Cow<'a, str>>,
                         cur_vals: &mut Vec<Cow<'a, str>>|
     -> Option<()> {
        if cur_keys.len() < MIN_COLS {
            return None;
        }
        if headers.is_empty() {
            *headers = std::mem::take(cur_keys);
        } else {
            if cur_keys.as_slice() != headers.as_slice() {
                return None;
            }
            cur_keys.clear();
        }
        rows.push(ParsedRow {
            line_no: cur_start_line,
            cells: std::mem::take(cur_vals),
        });
        row_end_lines.push(cur_end_line);
        Some(())
    };

    while idx < lines.len() {
        let raw = lines[idx].text;
        if is_blank(raw) {
            break;
        }
        let trimmed = trim_horizontal_end(raw);
        if leading_spaces(trimmed) < indent {
            if !style.boxed && is_valid_footer_line(raw) {
                break;
            }
            return None;
        }
        if leading_spaces(trimmed) > indent && style.boxed {
            return None;
        }
        let body = &trimmed[indent..];

        if style.boxed && is_psql_vertical_bottom_border(body, style) {
            finish_record(
                &mut headers,
                &mut rows,
                &mut row_end_lines,
                cur_start_line,
                cur_end_line,
                &mut cur_keys,
                &mut cur_vals,
            )?;
            in_record = false;
            closed_box = true;
            idx += 1;
            break;
        }

        if let Some((rec_no, next_style)) = parse_psql_record_header(body, false) {
            if next_style != style || rec_no != expected_rec_no + 1 {
                return None;
            }
            finish_record(
                &mut headers,
                &mut rows,
                &mut row_end_lines,
                cur_start_line,
                cur_end_line,
                &mut cur_keys,
                &mut cur_vals,
            )?;
            expected_rec_no = rec_no;
            cur_start_line = lines[idx].line_no;
            cur_end_line = cur_start_line;
            in_record = true;
            idx += 1;
            continue;
        }

        if !style.boxed && !body.contains(style.delim) {
            if is_valid_footer_line(raw) {
                break;
            }
            return None;
        }

        let (k, v) = parse_psql_vertical_field(body, style)?;
        cur_keys.push(k);
        cur_vals.push(v);
        cur_end_line = lines[idx].line_no;
        idx += 1;
    }

    if in_record {
        finish_record(
            &mut headers,
            &mut rows,
            &mut row_end_lines,
            cur_start_line,
            cur_end_line,
            &mut cur_keys,
            &mut cur_vals,
        )?;
    }

    if !closed_box || rows.len() < MIN_ROWS {
        return None;
    }

    let footers = collect_footers(&lines[idx..], &[])?;
    Some(ParsedTable {
        kind: TableKind::PsqlVertical,
        titles,
        headers,
        col_types: None,
        rows,
        row_end_lines: Some(row_end_lines),
        footers,
    })
}

/// Parse a `mysql \G` record header line (`*** N. row ***` with `>= 3` stars on each side).
fn parse_mysql_record_header(trimmed: &str) -> Option<usize> {
    if !trimmed.starts_with("***") || !trimmed.ends_with("***") {
        return None;
    }
    let inner = trimmed.trim_matches('*').trim();
    let num_str = inner.strip_suffix(". row")?;
    parse_positive_record_no(num_str)
}

/// Parse one `mysql \G` field line (`   key: value` or `   key:` for empty value).
/// Returns `(key, value, colon_col)` where `colon_col` is the character column of `:`.
/// Requires either end-of-line or an ASCII space right after `:` so URLs, ISO
/// timestamps, or prose with `:` never masquerade as field definitions.
fn parse_mysql_vertical_field(line: &str) -> Option<(Cow<'_, str>, Cow<'_, str>, usize)> {
    let (raw_key, raw_rest) = line.split_once(':')?;
    if !raw_rest.is_empty() && !raw_rest.starts_with(' ') {
        return None;
    }
    if raw_key.contains('\t') || raw_key.ends_with(' ') {
        return None;
    }
    let key = raw_key.trim_start_matches(' ');
    if !is_valid_vertical_key(key) {
        return None;
    }
    let colon_col = raw_key.chars().count();
    let val = raw_rest
        .strip_prefix(' ')
        .unwrap_or(raw_rest)
        .trim_matches(' ');
    Some((Cow::Borrowed(key), Cow::Borrowed(val), colon_col))
}

fn parse_mysql_vertical<'a>(lines: &[SourceLine<'a>]) -> Option<ParsedTable<'a>> {
    let mut titles: Vec<Cow<'a, str>> = Vec::new();
    let mut idx = 0usize;

    while idx < lines.len() {
        let raw = lines[idx].text;
        if is_blank(raw) {
            idx += 1;
            continue;
        }
        let trimmed = raw.trim();
        if parse_mysql_record_header(trimmed).is_some() {
            break;
        }
        if titles.len() >= MAX_META_LINES || !is_valid_title_line(raw, false) {
            return None;
        }
        titles.push(Cow::Borrowed(trimmed));
        idx += 1;
    }

    if idx >= lines.len() {
        return None;
    }
    let first_rec_no = parse_mysql_record_header(lines[idx].text.trim())?;
    if first_rec_no != 1 {
        return None;
    }

    let mut headers: Vec<Cow<'a, str>> = Vec::new();
    let mut rows: Vec<ParsedRow<'a>> = Vec::new();
    let mut row_end_lines: Vec<usize> = Vec::new();

    let mut cur_start_line = lines[idx].line_no;
    let mut cur_end_line = cur_start_line;
    let mut cur_keys: Vec<Cow<'a, str>> = Vec::new();
    let mut cur_vals: Vec<Cow<'a, str>> = Vec::new();
    let mut expected_colon_col: Option<usize> = None;
    let mut expected_rec_no = 1usize;
    let mut in_record = true;
    idx += 1;

    let finish_record = |headers: &mut Vec<Cow<'a, str>>,
                         rows: &mut Vec<ParsedRow<'a>>,
                         row_end_lines: &mut Vec<usize>,
                         cur_start_line: usize,
                         cur_end_line: usize,
                         cur_keys: &mut Vec<Cow<'a, str>>,
                         cur_vals: &mut Vec<Cow<'a, str>>|
     -> Option<()> {
        if cur_keys.len() < MIN_COLS {
            return None;
        }
        if headers.is_empty() {
            *headers = std::mem::take(cur_keys);
        } else {
            if cur_keys.as_slice() != headers.as_slice() {
                return None;
            }
            cur_keys.clear();
        }
        rows.push(ParsedRow {
            line_no: cur_start_line,
            cells: std::mem::take(cur_vals),
        });
        row_end_lines.push(cur_end_line);
        Some(())
    };

    while idx < lines.len() {
        let raw = lines[idx].text;
        if is_blank(raw) {
            break;
        }
        let trimmed = raw.trim();
        if let Some(rec_no) = parse_mysql_record_header(trimmed) {
            if rec_no != expected_rec_no + 1 {
                return None;
            }
            finish_record(
                &mut headers,
                &mut rows,
                &mut row_end_lines,
                cur_start_line,
                cur_end_line,
                &mut cur_keys,
                &mut cur_vals,
            )?;
            expected_rec_no = rec_no;
            cur_start_line = lines[idx].line_no;
            cur_end_line = cur_start_line;
            in_record = true;
            idx += 1;
            continue;
        }

        // Once all columns of a subsequent record are parsed, accept any trailing
        // table footer (including `Time: ...` / `Total: ...`) before treating the
        // line as a field.
        if !headers.is_empty() && cur_keys.len() == headers.len() && is_valid_footer_line(raw) {
            break;
        }

        // Check colon-aligned `parse_mysql_vertical_field` BEFORE footer detection
        // during Record 1 (and mid-record) so columns like `   Time: 0` in
        // `SHOW PROCESSLIST\G`, `Total`, `Rows`, `Count`, or `Elapsed` never abort
        // Record 1 early, while misaligned multi-line `key: val` continuations fail
        // closed instead of inventing fake columns.
        if let Some((k, v, colon_col)) = parse_mysql_vertical_field(trim_horizontal_end(raw))
            && expected_colon_col.is_none_or(|col| col == colon_col)
        {
            expected_colon_col.get_or_insert(colon_col);
            cur_keys.push(k);
            cur_vals.push(v);
            cur_end_line = lines[idx].line_no;
            idx += 1;
            continue;
        }

        if headers.is_empty() && !cur_keys.is_empty() && is_valid_footer_line(raw) {
            break;
        }

        return None;
    }

    if in_record {
        finish_record(
            &mut headers,
            &mut rows,
            &mut row_end_lines,
            cur_start_line,
            cur_end_line,
            &mut cur_keys,
            &mut cur_vals,
        )?;
    }

    if rows.len() < MIN_ROWS {
        return None;
    }

    let footers = collect_footers(&lines[idx..], &[])?;
    Some(ParsedTable {
        kind: TableKind::MysqlVertical,
        titles,
        headers,
        col_types: None,
        rows,
        row_end_lines: Some(row_end_lines),
        footers,
    })
}

// ---------------------------------------------------------------------------
// Bijective prefix-aware column planning, Tier 1 & Anomaly-Aware Tier 2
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

fn plan_table_col_mode<'a>(rows: &[ParsedRow<'a>], col: usize) -> TableColMode<'a> {
    let base = plan_column_mode(rows, col);
    if !matches!(base, ColMode::Plain) {
        return TableColMode::Base(base);
    }
    let mut prefix: &str = rows[0].cells[col].as_ref();
    if prefix.len() < MIN_TABLE_PREFIX_LEN {
        return TableColMode::Base(ColMode::Plain);
    }
    for row in &rows[1..] {
        prefix = utf8_lcp(prefix, row.cells[col].as_ref());
        if prefix.len() < MIN_TABLE_PREFIX_LEN {
            return TableColMode::Base(ColMode::Plain);
        }
    }
    prefix = trim_mid_number_prefix(prefix, rows, col);
    if prefix.len() < MIN_TABLE_PREFIX_LEN {
        return TableColMode::Base(ColMode::Plain);
    }
    let esc_len = escape_cell(prefix).len();
    // Require strict savings over header `^=PREFIX` (2 + esc_len) and legend `, col^=P prefix` (15) + margin.
    if rows.len().saturating_mul(esc_len) > esc_len + 22 {
        let cow = match &rows[0].cells[col] {
            Cow::Borrowed(s) => Cow::Borrowed(&s[..prefix.len()]),
            Cow::Owned(_) => Cow::Owned(prefix.to_owned()),
        };
        TableColMode::Prefix(cow)
    } else {
        TableColMode::Base(ColMode::Plain)
    }
}

fn escape_table_col_name(s: &str) -> Cow<'_, str> {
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

fn write_table_cols_header(headers: &[Cow<'_, str>], modes: &[TableColMode<'_>], out: &mut String) {
    out.push_str("cols: ");
    for (c, name) in headers.iter().enumerate() {
        if c > 0 {
            out.push('\t');
        }
        out.push_str(&escape_table_col_name(name));
        match &modes[c] {
            TableColMode::Base(ColMode::Plain) => {}
            TableColMode::Base(ColMode::Constant(val)) => {
                out.push('=');
                out.push_str(&escape_cell(val));
            }
            TableColMode::Base(ColMode::Default(val)) => {
                out.push_str("?=");
                out.push_str(&escape_cell(val));
            }
            TableColMode::Prefix(prefix) => {
                out.push_str("^=");
                out.push_str(&escape_cell(prefix));
            }
        }
    }
    out.push('\n');
}

fn decode_table_col_spec(spec: &str) -> Option<(Cow<'_, str>, TableColMode<'_>)> {
    if !spec
        .bytes()
        .any(|b| matches!(b, b'\\' | b'\t' | b'\n' | b'\r' | b'=' | b'?' | b'^'))
    {
        return Some((Cow::Borrowed(spec), TableColMode::Base(ColMode::Plain)));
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
                return Some((Cow::Owned(name), TableColMode::Base(ColMode::Constant(val))));
            }
            '?' => {
                let rest = spec[idx + 1..].strip_prefix('=')?;
                let val = unescape_cell(rest)?;
                return Some((Cow::Owned(name), TableColMode::Base(ColMode::Default(val))));
            }
            '^' => {
                let rest = spec[idx + 1..].strip_prefix('=')?;
                let prefix = unescape_cell(rest)?;
                if prefix.is_empty() {
                    return None;
                }
                return Some((Cow::Owned(name), TableColMode::Prefix(prefix)));
            }
            '\t' | '\n' | '\r' => return None,
            other => name.push(other),
        }
    }
    Some((Cow::Owned(name), TableColMode::Base(ColMode::Plain)))
}

fn encode_table_row(
    cells: &[Cow<'_, str>],
    varying: &[usize],
    modes: &[TableColMode<'_>],
    out: &mut String,
) {
    for (i, &c) in varying.iter().enumerate() {
        if i > 0 {
            out.push('\t');
        }
        let cell = cells[c].as_ref();
        match &modes[c] {
            TableColMode::Base(ColMode::Plain) => out.push_str(&escape_cell(cell)),
            TableColMode::Base(ColMode::Default(default_val)) => {
                if cell == default_val.as_ref() {
                    out.push('.');
                } else if cell == "." {
                    out.push_str("\\.");
                } else {
                    out.push_str(&escape_cell(cell));
                }
            }
            TableColMode::Prefix(prefix) => {
                let suffix = cell.strip_prefix(prefix.as_ref()).unwrap_or(cell);
                out.push_str(&escape_cell(suffix));
            }
            TableColMode::Base(ColMode::Constant(_)) => {
                unreachable!("constant columns are omitted from rows")
            }
        }
    }
}

fn decode_table_rows<'a, I: Iterator<Item = &'a str>>(
    lines: &mut I,
    row_count: usize,
    modes: &[TableColMode<'a>],
    has_varying: bool,
) -> Option<Vec<Vec<Cow<'a, str>>>> {
    let mut rows = Vec::with_capacity(row_count);
    if !has_varying {
        let const_row: Vec<Cow<'_, str>> = modes
            .iter()
            .map(|m| match m {
                TableColMode::Base(ColMode::Constant(v)) => v.clone(),
                _ => unreachable!(),
            })
            .collect();
        for _ in 0..row_count {
            rows.push(const_row.clone());
        }
        return Some(rows);
    }
    for _ in 0..row_count {
        let line = lines.next()?;
        let mut parts = line.split('\t');
        let mut full_row = Vec::with_capacity(modes.len());
        for mode in modes {
            match mode {
                TableColMode::Base(ColMode::Constant(val)) => full_row.push(val.clone()),
                TableColMode::Base(ColMode::Plain) => {
                    full_row.push(unescape_cell(parts.next()?)?);
                }
                TableColMode::Base(ColMode::Default(default_val)) => {
                    let part = parts.next()?;
                    if part == "." {
                        full_row.push(default_val.clone());
                    } else if part == "\\." {
                        full_row.push(Cow::Borrowed("."));
                    } else {
                        full_row.push(unescape_cell(part)?);
                    }
                }
                TableColMode::Prefix(prefix) => {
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
        rows.push(full_row);
    }
    Some(rows)
}

fn legend_suffix(
    has_tsv: bool,
    has_types: bool,
    has_const: bool,
    has_default: bool,
    has_prefix: bool,
) -> String {
    let mut out = String::new();
    if has_tsv {
        out.push_str(", TSV");
    }
    if has_types {
        out.push_str(", typed");
    }
    let mut first_note = true;
    let mut push_note = |note: &str| {
        out.push_str(if first_note { "; " } else { ", " });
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

fn compile_table<'a>(table: &'a ParsedTable<'a>) -> CompiledTable<'a> {
    let ncols = table.headers.len();
    let modes: Vec<TableColMode<'a>> = (0..ncols)
        .map(|c| plan_table_col_mode(&table.rows, c))
        .collect();
    let varying: Vec<usize> = (0..ncols)
        .filter(|&c| !matches!(modes[c], TableColMode::Base(ColMode::Constant(_))))
        .collect();
    let has_const = modes
        .iter()
        .any(|m| matches!(m, TableColMode::Base(ColMode::Constant(_))));
    let has_default = modes
        .iter()
        .any(|m| matches!(m, TableColMode::Base(ColMode::Default(_))));
    let has_prefix = modes.iter().any(|m| matches!(m, TableColMode::Prefix(_)));
    let has_types = table.col_types.is_some();

    let est_prefix = table.titles.iter().map(|t| t.len() + 8).sum::<usize>()
        + 7
        + table.headers.iter().map(|h| h.len() + 1).sum::<usize>()
        + modes
            .iter()
            .map(|m| match m {
                TableColMode::Base(ColMode::Plain) => 0,
                TableColMode::Base(ColMode::Constant(v)) => v.len() + 1,
                TableColMode::Base(ColMode::Default(v)) | TableColMode::Prefix(v) => v.len() + 2,
            })
            .sum::<usize>()
        + table
            .col_types
            .as_ref()
            .map_or(0, |ts| 8 + ts.iter().map(|t| t.len() + 1).sum::<usize>());
    let mut prefix_block = String::with_capacity(est_prefix);
    for title in &table.titles {
        prefix_block.push_str("title: ");
        prefix_block.push_str(&escape_cell(title));
        prefix_block.push('\n');
    }
    write_table_cols_header(&table.headers, &modes, &mut prefix_block);
    if let Some(types) = &table.col_types {
        prefix_block.push_str("types: ");
        for (c, ty) in types.iter().enumerate() {
            if c > 0 {
                prefix_block.push('\t');
            }
            prefix_block.push_str(&escape_cell(ty));
        }
        prefix_block.push('\n');
    }

    let encoded_rows: Vec<String> = if varying.is_empty() {
        Vec::new()
    } else {
        table
            .rows
            .iter()
            .map(|row| {
                let est: usize = varying.iter().map(|&c| row.cells[c].len() + 1).sum();
                let mut line = String::with_capacity(est);
                encode_table_row(&row.cells, &varying, &modes, &mut line);
                line
            })
            .collect()
    };

    let footer_cap: usize = table.footers.iter().map(|f| f.len() + 1).sum();
    let mut footer_block = String::with_capacity(footer_cap);
    for footer in &table.footers {
        footer_block.push_str(footer);
        footer_block.push('\n');
    }

    CompiledTable {
        modes,
        varying,
        has_const,
        has_default,
        has_prefix,
        has_types,
        prefix_block,
        encoded_rows,
        footer_block,
    }
}

fn render_tier1(table: &ParsedTable<'_>, compiled: &CompiledTable<'_>) -> String {
    let has_tsv = !compiled.varying.is_empty();
    let suffix = legend_suffix(
        has_tsv,
        compiled.has_types,
        compiled.has_const,
        compiled.has_default,
        compiled.has_prefix,
    );
    let rows_bytes: usize = compiled.encoded_rows.iter().map(|r| r.len() + 1).sum();
    let legend_cap = "[table:  rows]\n".len() + decimal_digits(table.rows.len()) + suffix.len();
    let mut out = String::with_capacity(
        legend_cap + compiled.prefix_block.len() + rows_bytes + compiled.footer_block.len(),
    );
    let _ = writeln!(out, "[table: {} rows{suffix}]", table.rows.len());
    out.push_str(&compiled.prefix_block);
    for row in &compiled.encoded_rows {
        out.push_str(row);
        out.push('\n');
    }
    out.push_str(&compiled.footer_block);
    out
}

fn is_status_header(header: &str) -> bool {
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
            "ready",
            "outcome",
            "exit",
            "code",
        ],
    )
}

fn is_healthy_token(val: &str) -> bool {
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

fn is_status_anomaly_value(val: &str) -> bool {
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
            "errimagepull",
            "createcontainerconfigerror",
            "evicted",
            "unhealthy",
            "degraded",
            "warn",
            "warning",
            "timeout",
            "timed_out",
            "down",
            "dead",
            "broken",
            "aborted",
            "killed",
            "rejected",
            "denied",
            "blocked",
            "unready",
            "notready",
            "terminated",
            "exited",
            "stopped",
            "pending",
            "unknown",
            "false",
        ],
    ) {
        return true;
    }
    // Kubernetes READY `0/N` (e.g., `0/1`, `0/2`) or HTTP 5xx status code.
    if let Some(rest) = t.strip_prefix("0/")
        && !rest.is_empty()
        && rest.bytes().all(|b| b.is_ascii_digit())
    {
        return true;
    }
    if t.len() == 3 && t.starts_with('5') && t.bytes().all(|b| b.is_ascii_digit()) {
        return true;
    }
    // Docker `Exited (1) ...` or `Restarting ...` or `Unhealthy`.
    starts_with_ignore_ascii_case(t, "exited (")
        || starts_with_ignore_ascii_case(t, "restarting")
        || starts_with_ignore_ascii_case(t, "err")
        || starts_with_ignore_ascii_case(t, "fail")
}

fn is_error_detail_header(header: &str) -> bool {
    let t = header.trim();
    if any_eq_ascii_ci(
        t,
        &[
            "error",
            "err",
            "errors",
            "error_msg",
            "error_message",
            "last_error",
            "err_msg",
            "err_code",
            "error_code",
            "failure",
            "failure_reason",
            "fail_reason",
            "exception",
            "fault",
            "traceback",
            "stack_trace",
            "stacktrace",
            "warning",
            "warn_msg",
            "warnings",
        ],
    ) {
        return true;
    }
    let lower = t.to_ascii_lowercase();
    lower.contains("error")
        || lower.contains("exception")
        || lower.contains("failure")
        || lower.contains("traceback")
}

fn is_null_cell(val: &str) -> bool {
    let t = val.trim();
    t.is_empty() || any_eq_ascii_ci(t, &["null", "<null>", "(null)", "\\n"])
}

fn is_benign_error_cell(val: &str) -> bool {
    let t = val.trim();
    is_null_cell(t) || any_eq_ascii_ci(t, &["none", "nil", "-", "0", "ok", "false"])
}

fn is_strong_anomaly_value(val: &str) -> bool {
    let t = val.trim();
    any_eq_ascii_ci(
        t,
        &[
            "error",
            "failed",
            "failing",
            "fatal",
            "panic",
            "critical",
            "crashloopbackoff",
            "oomkilled",
            "imagepullbackoff",
            "errimagepull",
            "createcontainerconfigerror",
            "evicted",
            "degraded",
            "unhealthy",
            "timeout",
        ],
    )
}

/// Collect anomaly row indices in priority order: first one representative per
/// distinct `(col, anomaly_value)` pair (status/error/error-detail anomalies
/// first, then rare NULL-outlier rows), then additional anomalies alternating
/// earliest and latest up to `MAX_TIER2_ANOMALIES`.
fn prioritized_anomaly_rows(table: &ParsedTable<'_>, modes: &[TableColMode<'_>]) -> Vec<usize> {
    let n = table.rows.len();
    let ncols = table.headers.len();

    let status_cols: Vec<bool> = (0..ncols)
        .map(|c| {
            is_status_header(&table.headers[c])
                || matches!(&modes[c], TableColMode::Base(ColMode::Default(d)) if is_healthy_token(d))
        })
        .collect();

    // Error-detail columns (`error_msg`, `last_error`, `failure_reason`, ...) where
    // >=70% of rows are NULL/empty/benign: any populated row is a high-signal error.
    let mut error_detail_cols = vec![false; ncols];
    // Non-error columns where >=90% of rows are populated and 1..=5 rows are NULL/empty.
    let mut null_outlier_cols = vec![false; ncols];
    for c in 0..ncols {
        if is_error_detail_header(&table.headers[c]) {
            let benign = table
                .rows
                .iter()
                .filter(|r| is_benign_error_cell(&r.cells[c]))
                .count();
            if benign.saturating_mul(10) >= n.saturating_mul(7) && benign < n {
                error_detail_cols[c] = true;
            }
        } else if n >= 8 {
            let null_cnt = table
                .rows
                .iter()
                .filter(|r| is_null_cell(&r.cells[c]))
                .count();
            if (1..=5).contains(&null_cnt) && null_cnt.saturating_mul(10) <= n {
                null_outlier_cols[c] = true;
            }
        }
    }

    // Frequency table for non-status strong-anomaly checks so routine columns never trigger.
    let mut strong_counts: Vec<HashMap<&str, usize>> = (0..ncols).map(|_| HashMap::new()).collect();
    for row in &table.rows {
        for (c, cell) in row.cells.iter().enumerate() {
            if !status_cols[c] && !error_detail_cols[c] && is_strong_anomaly_value(cell) {
                *strong_counts[c].entry(cell.trim()).or_insert(0) += 1;
            }
        }
    }

    // Priority 1: status/error/error-detail anomalies; Priority 2: rare NULL-outliers.
    let mut primary_tagged: Vec<(usize, (usize, &str))> = Vec::new();
    let mut null_tagged: Vec<(usize, (usize, &str))> = Vec::new();
    for (row_idx, row) in table.rows.iter().enumerate() {
        let mut found_primary: Option<(usize, &str)> = None;
        let mut found_null: Option<(usize, &str)> = None;
        for (c, cell) in row.cells.iter().enumerate() {
            let trimmed = cell.trim();
            if status_cols[c] {
                let is_default = matches!(
                    &modes[c],
                    TableColMode::Base(ColMode::Default(d)) if d.as_ref() == cell.as_ref()
                );
                if !is_default && is_status_anomaly_value(trimmed) {
                    found_primary = Some((c, trimmed));
                    break;
                }
            } else if error_detail_cols[c] {
                if !is_benign_error_cell(trimmed) {
                    found_primary = Some((c, trimmed));
                    break;
                }
            } else if is_strong_anomaly_value(trimmed)
                && strong_counts[c]
                    .get(trimmed)
                    .is_some_and(|&cnt| cnt.saturating_mul(10) < n.saturating_mul(3))
            {
                found_primary = Some((c, trimmed));
                break;
            } else if found_null.is_none() && null_outlier_cols[c] && is_null_cell(trimmed) {
                found_null = Some((c, "<NULL>"));
            }
        }
        if let Some(sig) = found_primary {
            primary_tagged.push((row_idx, sig));
        } else if let Some(sig) = found_null {
            null_tagged.push((row_idx, sig));
        }
    }

    if primary_tagged.is_empty() && null_tagged.is_empty() {
        return Vec::new();
    }

    let mut chosen: Vec<usize> = Vec::with_capacity(MAX_TIER2_ANOMALIES);
    let mut pick_from = |tagged: &[(usize, (usize, &str))]| {
        if tagged.is_empty() || chosen.len() >= MAX_TIER2_ANOMALIES {
            return;
        }
        let mut seen_sigs: HashSet<(usize, &str)> = HashSet::new();
        let mut used = vec![false; tagged.len()];
        for (pos, &(row_idx, sig)) in tagged.iter().enumerate() {
            if seen_sigs.insert(sig) {
                chosen.push(row_idx);
                used[pos] = true;
                if chosen.len() >= MAX_TIER2_ANOMALIES {
                    return;
                }
            }
        }
        let mut lo = 0usize;
        let mut hi = tagged.len();
        let mut take_front = true;
        while chosen.len() < MAX_TIER2_ANOMALIES && lo < hi {
            if take_front {
                while lo < hi && used[lo] {
                    lo += 1;
                }
                if lo < hi {
                    chosen.push(tagged[lo].0);
                    used[lo] = true;
                    lo += 1;
                }
            } else {
                while lo < hi && used[hi - 1] {
                    hi -= 1;
                }
                if lo < hi {
                    hi -= 1;
                    chosen.push(tagged[hi].0);
                    used[hi] = true;
                }
            }
            take_front = !take_front;
        }
    };
    pick_from(&primary_tagged);
    pick_from(&null_tagged);
    chosen
}

fn tier2_size_for_kept(
    table: &ParsedTable<'_>,
    compiled: &CompiledTable<'_>,
    suffix_len: usize,
    kept: &[usize],
    anomaly_mask: &[bool],
) -> usize {
    let n = table.rows.len();
    let shown = kept.len();
    let is_vertical = table.is_vertical();
    let legend_len = "[table preview:  of  rows]\n".len()
        + decimal_digits(shown)
        + decimal_digits(n)
        + suffix_len;
    let mut total = legend_len + compiled.prefix_block.len() + compiled.footer_block.len();
    let mut prev: Option<usize> = None;
    for &idx in kept {
        if let Some(p) = prev
            && idx > p + 1
        {
            let omitted = idx - p - 1;
            total += elision_line_len(
                omitted,
                table.rows[p + 1].line_no,
                table.row_end_line(idx - 1),
            );
        }
        total += compiled.encoded_rows[idx].len() + 1;
        if is_vertical && anomaly_mask[idx] {
            total += 1 + stdout_tag(table.rows[idx].line_no, table.row_end_line(idx)).display_len();
        }
        prev = Some(idx);
    }
    if let Some(last) = prev
        && last + 1 < n
    {
        let omitted = n - 1 - last;
        total += elision_line_len(
            omitted,
            table.rows[last + 1].line_no,
            table.row_end_line(n - 1),
        );
    }
    total
}

fn render_tier2(
    table: &ParsedTable<'_>,
    compiled: &CompiledTable<'_>,
    budget: usize,
) -> Option<String> {
    let n = table.rows.len();
    if compiled.varying.is_empty() || n < 2 {
        return None;
    }

    let suffix = legend_suffix(
        true,
        compiled.has_types,
        compiled.has_const,
        compiled.has_default,
        compiled.has_prefix,
    );

    let anomaly_order = prioritized_anomaly_rows(table, &compiled.modes);
    let mut anomaly_mask = vec![false; n];
    for &idx in &anomaly_order {
        anomaly_mask[idx] = true;
    }

    // Start with (1 head, 1 tail) if it fits, else (1 head, 0 tail).
    let mut kept: Vec<usize> = if n >= 3
        && tier2_size_for_kept(table, compiled, suffix.len(), &[0, n - 1], &anomaly_mask) <= budget
    {
        vec![0, n - 1]
    } else if tier2_size_for_kept(table, compiled, suffix.len(), &[0], &anomaly_mask) <= budget {
        vec![0]
    } else {
        return None;
    };

    let try_insert = |kept: &mut Vec<usize>, idx: usize| -> bool {
        if kept.len() + 1 >= n {
            return false;
        }
        let Err(pos) = kept.binary_search(&idx) else {
            return true;
        };
        kept.insert(pos, idx);
        if tier2_size_for_kept(table, compiled, suffix.len(), kept, &anomaly_mask) <= budget {
            true
        } else {
            kept.remove(pos);
            false
        }
    };

    // 1. Prioritize anomaly/error/null-outlier rows ahead of routine head/tail expansion.
    for anomaly_idx in anomaly_order {
        let _ = try_insert(&mut kept, anomaly_idx);
    }

    // 2. Grow routine head (up to MAX_TIER2_HEAD) and tail (up to MAX_TIER2_TAIL) in ~2:1 ratio.
    let max_head = MAX_TIER2_HEAD.min(n - 1);
    let max_tail = MAX_TIER2_TAIL.min(n - 1);
    let mut head_k = 1usize;
    let mut tail_m = usize::from(kept.last() == Some(&(n - 1)));
    while kept.len() + 1 < n && (head_k < max_head || tail_m < max_tail) {
        let can_head = head_k < max_head && head_k < n - tail_m;
        let can_tail = tail_m < max_tail && n - tail_m > head_k;
        if !can_head && !can_tail {
            break;
        }
        let prefer_head = can_head && (!can_tail || head_k <= tail_m * 2);
        if prefer_head {
            if try_insert(&mut kept, head_k) {
                head_k += 1;
            } else if can_tail && try_insert(&mut kept, n - tail_m - 1) {
                tail_m += 1;
            } else {
                break;
            }
        } else if try_insert(&mut kept, n - tail_m - 1) {
            tail_m += 1;
        } else if can_head && try_insert(&mut kept, head_k) {
            head_k += 1;
        } else {
            break;
        }
    }

    let shown = kept.len();
    if shown >= n {
        return None;
    }

    let final_size = tier2_size_for_kept(table, compiled, suffix.len(), &kept, &anomaly_mask);
    if final_size > budget {
        return None;
    }

    let is_vertical = table.is_vertical();
    let mut out = String::with_capacity(final_size);
    let _ = writeln!(out, "[table preview: {shown} of {n} rows{suffix}]");
    out.push_str(&compiled.prefix_block);
    let mut prev: Option<usize> = None;
    for &idx in &kept {
        if let Some(p) = prev
            && idx > p + 1
        {
            let omitted = idx - p - 1;
            out.push_str(&elision_line(
                omitted,
                table.rows[p + 1].line_no,
                table.row_end_line(idx - 1),
            ));
        }
        out.push_str(&compiled.encoded_rows[idx]);
        if is_vertical && anomaly_mask[idx] {
            let _ = write!(
                out,
                " {}",
                stdout_tag(table.rows[idx].line_no, table.row_end_line(idx))
            );
        }
        out.push('\n');
        prev = Some(idx);
    }
    if let Some(last) = prev
        && last + 1 < n
    {
        let omitted = n - 1 - last;
        out.push_str(&elision_line(
            omitted,
            table.rows[last + 1].line_no,
            table.row_end_line(n - 1),
        ));
    }
    out.push_str(&compiled.footer_block);

    (out.len() <= budget).then_some(out)
}

// ---------------------------------------------------------------------------
// Bijective Tier 1 decoder & round-trip verification
// ---------------------------------------------------------------------------

fn decode_table(view: &str) -> Option<DecodedTable<'_>> {
    let mut lines = view.strip_suffix('\n')?.split('\n').peekable();

    // 1. Legend line
    let legend = lines.next()?;
    let inner = legend.strip_prefix("[table: ")?.strip_suffix(']')?;
    let (count_str, mut rest) = inner.split_once(" rows")?;
    if count_str.is_empty() || !count_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let row_count: usize = count_str.parse().ok()?;
    if row_count < MIN_ROWS {
        return None;
    }
    let has_tsv = if let Some(after) = rest.strip_prefix(", TSV") {
        rest = after;
        true
    } else {
        false
    };
    let has_types = if let Some(after) = rest.strip_prefix(", typed") {
        rest = after;
        true
    } else {
        false
    };
    let (expect_const, expect_default, expect_prefix) = if rest.is_empty() {
        (false, false, false)
    } else {
        let mut notes = rest.strip_prefix("; ")?;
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

    // 2. Optional `title: ` lines
    let mut titles = Vec::new();
    while let Some(next) = lines.peek() {
        let Some(title_raw) = next.strip_prefix("title: ") else {
            break;
        };
        lines.next();
        if titles.len() >= MAX_META_LINES {
            return None;
        }
        titles.push(unescape_cell(title_raw)?);
    }

    // 3. Schema line (`cols: ...`)
    let cols_line = lines.next()?.strip_prefix("cols: ")?;
    let mut headers = Vec::with_capacity(8);
    let mut modes = Vec::with_capacity(8);
    for spec in cols_line.split('\t') {
        let (name, mode) = decode_table_col_spec(spec)?;
        headers.push(name);
        modes.push(mode);
    }
    let ncols = headers.len();
    if ncols < MIN_COLS {
        return None;
    }

    let has_const = modes
        .iter()
        .any(|m| matches!(m, TableColMode::Base(ColMode::Constant(_))));
    let has_default = modes
        .iter()
        .any(|m| matches!(m, TableColMode::Base(ColMode::Default(_))));
    let has_prefix = modes.iter().any(|m| matches!(m, TableColMode::Prefix(_)));
    if has_const != expect_const || has_default != expect_default || has_prefix != expect_prefix {
        return None;
    }

    let has_varying = modes
        .iter()
        .any(|m| !matches!(m, TableColMode::Base(ColMode::Constant(_))));
    if has_tsv != has_varying {
        return None;
    }

    // 4. Optional `types: ` line (present iff legend declared `typed`)
    let col_types = if has_types {
        let types_line = lines.next()?.strip_prefix("types: ")?;
        let mut parsed = Vec::with_capacity(ncols);
        for seg in types_line.split('\t') {
            parsed.push(unescape_cell(seg)?);
        }
        if parsed.len() != ncols {
            return None;
        }
        Some(parsed)
    } else {
        None
    };

    // 5. Exact `row_count` data rows
    let rows = decode_table_rows(&mut lines, row_count, &modes, has_varying)?;

    // 6. Remaining lines are exact footers
    let mut footers = Vec::new();
    for line in lines {
        if footers.len() >= MAX_META_LINES {
            return None;
        }
        footers.push(Cow::Borrowed(line));
    }

    Some(DecodedTable {
        titles,
        headers,
        col_types,
        rows,
        footers,
    })
}

fn verify_round_trip(table: &ParsedTable<'_>, rendered: &str) -> bool {
    let Some(decoded) = decode_table(rendered) else {
        return false;
    };
    if decoded.titles != table.titles
        || decoded.headers != table.headers
        || decoded.col_types != table.col_types
        || decoded.footers != table.footers
        || decoded.rows.len() != table.rows.len()
    {
        return false;
    }
    decoded
        .rows
        .iter()
        .zip(&table.rows)
        .all(|(got, orig)| got == &orig.cells)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_psql_table(row_count: usize) -> String {
        let mut out = String::new();
        out.push_str("  id  |  region   |    env     |     host     |  status   | latency_ms \n");
        out.push_str("------+-----------+------------+--------------+-----------+------------\n");
        for i in 1..=row_count {
            let status = if i % 10 == 0 {
                "degraded"
            } else if i % 15 == 0 {
                "stopped"
            } else {
                "running"
            };
            let _ = writeln!(
                out,
                " {:>4} | {:<9} | {:<10} | {:<12} | {:<9} | {:>10} ",
                i,
                "us-east-1",
                "production",
                format!("web-srv-{i:04}"),
                status,
                12 + (i * 7) % 180
            );
        }
        let _ = writeln!(out, "({row_count} rows)");
        out.push_str("Time: 1.842 ms\n");
        out
    }

    fn build_mysql_table(row_count: usize) -> String {
        let border = "+------+-----------+--------------+-----------+----------+\n";
        let mut out = String::from(border);
        out.push_str("| id   | region    | host         | status    | cpu_pct  |\n");
        out.push_str(border);
        for i in 1..=row_count {
            let status = if i % 8 == 0 { "stopped" } else { "running" };
            let _ = writeln!(
                out,
                "| {:<4} | {:<9} | {:<12} | {:<9} | {:>8} |",
                i,
                "us-east-1",
                format!("db-node-{i:03}"),
                status,
                format!("{:.1}", 10.0 + (i as f64 * 1.7) % 75.0)
            );
        }
        out.push_str(border);
        let _ = writeln!(out, "{row_count} rows in set (0.01 sec)");
        out
    }

    fn build_duckdb_table(row_count: usize) -> String {
        let mut out = String::new();
        out.push_str("┌───────┬───────────┬────────────┬──────────┐\n");
        out.push_str("│  id   │  region   │    host    │  status  │\n");
        out.push_str("│ int32 │  varchar  │  varchar   │ varchar  │\n");
        out.push_str("├───────┼───────────┼────────────┼──────────┤\n");
        for i in 1..=row_count {
            let status = if i % 9 == 0 { "pending" } else { "active" };
            let _ = writeln!(
                out,
                "│ {:>5} │ {:<9} │ {:<10} │ {:<8} │",
                i,
                "eu-west-1",
                format!("worker-{i:03}"),
                status
            );
        }
        out.push_str("├───────┴───────────┴────────────┴──────────┤\n");
        let footer = format!("{row_count} rows ({row_count} shown)");
        let _ = writeln!(out, "│ {:<41} │", footer);
        out.push_str("└───────────────────────────────────────────┘\n");
        out
    }

    fn build_markdown_table(row_count: usize) -> String {
        let mut out = String::new();
        out.push_str("| id | region | service | status | p99_ms |\n");
        out.push_str("| ---: | --- | --- | :---: | ---: |\n");
        for i in 1..=row_count {
            let status = if i % 7 == 0 { "warn" } else { "healthy" };
            let _ = writeln!(
                out,
                "| {i:>4} | us-west-2 | {:<12} | {:<7} | {:>6} |",
                format!("svc-api-{i:02}"),
                status,
                20 + i * 3
            );
        }
        out
    }

    fn assert_bijective(raw: &str, out: &str) {
        let parsed = parse_table(raw).expect("input should parse");
        let decoded = decode_table(out).expect("Tier 1 output should decode");
        assert_eq!(decoded.titles, parsed.titles);
        assert_eq!(decoded.headers, parsed.headers);
        assert_eq!(decoded.col_types, parsed.col_types);
        assert_eq!(decoded.footers, parsed.footers);
        assert_eq!(decoded.rows.len(), parsed.rows.len());
        for (i, (got, orig)) in decoded.rows.iter().zip(&parsed.rows).enumerate() {
            assert_eq!(got, &orig.cells, "row {i} mismatch");
        }
    }

    #[test]
    fn psql_50_rows_tier1_lossless_and_round_trip() {
        let raw = build_psql_table(50);
        let out = format(&raw, 16 * 1024).expect("50-row psql table should compact");
        assert!(out.starts_with("[table: 50 rows, TSV; col=V const, col?=V default (.=V)]\n"));
        assert!(out.contains("region=us-east-1"));
        assert!(out.contains("env=production"));
        assert!(out.contains("status?=running"));
        assert!(out.ends_with("(50 rows)\nTime: 1.842 ms\n"));
        assert_bijective(&raw, &out);

        let pct = (raw.len() - out.len()) * 100 / raw.len();
        assert!(
            pct >= 65,
            "expected >=65% byte reduction on 50-row psql, got {pct}% ({} -> {})",
            raw.len(),
            out.len()
        );
    }

    #[test]
    fn psql_500_rows_tier1_and_tier2_exact_line_range() {
        let raw = build_psql_table(500);

        // Tier 1: large budget -> lossless full table
        let tier1 = format(&raw, 64 * 1024).expect("500-row psql Tier 1 should compact");
        assert!(tier1.starts_with("[table: 500 rows, TSV;"));
        assert_bijective(&raw, &tier1);
        let t1_pct = (raw.len() - tier1.len()) * 100 / raw.len();
        assert!(
            t1_pct >= 65,
            "expected >=65% byte reduction in Tier 1, got {t1_pct}% ({} -> {})",
            raw.len(),
            tier1.len()
        );

        // Tier 2: bounded budget -> head + elision with exact [stdout:A-B] + tail + footers
        let budget = 1_800;
        let tier2 = format(&raw, budget).expect("500-row psql Tier 2 should compact");
        assert!(
            tier2.len() <= budget,
            "Tier 2 exceeded budget: {} > {budget}",
            tier2.len()
        );
        assert!(tier2.starts_with("[table preview: "));
        assert!(tier2.contains(" of 500 rows, TSV;"));
        assert!(tier2.contains("region=us-east-1"));
        assert!(tier2.contains("status?=running"));
        assert!(tier2.ends_with("(500 rows)\nTime: 1.842 ms\n"));

        // Verify exact 1-based line numbers in [stdout:A-B] against raw stdout lines.
        let elision = tier2
            .lines()
            .find(|l| l.starts_with("... ") && l.contains("[stdout:"))
            .expect("Tier 2 must include [stdout:A-B] elision line");
        let after = elision.split("[stdout:").nth(1).unwrap();
        let range = after.split(']').next().unwrap();
        let (a, b): (usize, usize) = range
            .split_once('-')
            .map(|(x, y)| (x.parse().unwrap(), y.parse().unwrap()))
            .unwrap();

        let raw_lines: Vec<&str> = raw.lines().collect();
        // Line 1 is header, line 2 is separator, line 3 is row 1 (`id=1`), so line L is row `L-2`.
        let first_omitted_id = a - 2;
        let last_omitted_id = b - 2;
        assert!(
            raw_lines[a - 1]
                .trim_start()
                .starts_with(&format!("{first_omitted_id} |")),
            "line {a} should be row {first_omitted_id}, got: {}",
            raw_lines[a - 1]
        );
        assert!(
            raw_lines[b - 1]
                .trim_start()
                .starts_with(&format!("{last_omitted_id} |")),
            "line {b} should be row {last_omitted_id}, got: {}",
            raw_lines[b - 1]
        );
        // The row immediately before A must be in head, and the row immediately after B must be in tail.
        let prev_id = first_omitted_id - 1;
        let next_id = last_omitted_id + 1;
        assert!(tier2.contains(&format!("\n{prev_id}\tweb-srv-{prev_id:04}\t")));
        assert!(tier2.contains(&format!("\n{next_id}\tweb-srv-{next_id:04}\t")));
        assert!(!tier2.contains(&format!(
            "\n{first_omitted_id}\tweb-srv-{first_omitted_id:04}\t"
        )));
        assert!(!tier2.contains(&format!(
            "\n{last_omitted_id}\tweb-srv-{last_omitted_id:04}\t"
        )));

        let omitted_count: usize = elision
            .strip_prefix("... ")
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(omitted_count, b - a + 1);
    }

    #[test]
    fn mysql_and_aws_ascii_grid_tables() {
        let mysql = build_mysql_table(30);
        let out = format(&mysql, 16 * 1024).expect("mysql ASCII grid should compact");
        assert!(out.contains("region=us-east-1"));
        assert!(out.contains("status?=running"));
        assert!(out.ends_with("30 rows in set (0.01 sec)\n"));
        assert_bijective(&mysql, &out);
        let mysql_pct = (mysql.len() - out.len()) * 100 / mysql.len();
        assert!(
            mysql_pct >= 60,
            "expected >=60% reduction on mysql, got {mysql_pct}% ({} -> {})",
            mysql.len(),
            out.len()
        );

        // AWS `--output table` with top title banner and per-row borders.
        let aws = "\
----------------------------------------------------------
|                   DescribeInstances                    |
+------------+-----------+---------------+---------------+
| InstanceId |  Region   |    Status     |     Type      |
+------------+-----------+---------------+---------------+
| i-0001a    | us-east-1 | running       | t3.micro      |
+------------+-----------+---------------+---------------+
| i-0002b    | us-east-1 | running       | t3.small      |
+------------+-----------+---------------+---------------+
| i-0003c    | us-east-1 | stopped       | t3.micro      |
+------------+-----------+---------------+---------------+
| i-0004d    | us-east-1 | running       | t3.medium     |
+------------+-----------+---------------+---------------+
| i-0005e    | us-east-1 | running       | t3.micro      |
+------------+-----------+---------------+---------------+
| i-0006f    | us-east-1 | running       | t3.large      |
+------------+-----------+---------------+---------------+
";
        let aws_out = format(aws, 8192).expect("AWS table should compact");
        assert!(aws_out.contains("title: DescribeInstances\n"));
        assert!(aws_out.contains("Region=us-east-1"));
        assert!(aws_out.contains("Status?=running"));
        assert_bijective(aws, &aws_out);
        assert!(aws_out.len() * 100 / aws.len() <= 35);

        // Verify Tier 2 line numbers on a row-divided ASCII grid account for
        // interleaved `+---+---+` border lines accurately!
        let aws_t2 = format(aws, 240).expect("AWS Tier 2 should fit 240 B");
        assert!(aws_t2.len() <= 240);
        // Data row 1 is line 6, row 2 is line 8, row 3 is line 10, row 4 is line 12,
        // row 5 is line 14, row 6 is line 16.
        let elision = aws_t2
            .lines()
            .find(|l| l.contains("[stdout:"))
            .expect("must have elision line");
        let after = elision.split("[stdout:").nth(1).unwrap();
        let range = after.split(']').next().unwrap();
        let (a, b): (usize, usize) = if let Some((x, y)) = range.split_once('-') {
            (x.parse().unwrap(), y.parse().unwrap())
        } else {
            let v: usize = range.parse().unwrap();
            (v, v)
        };
        let aws_lines: Vec<&str> = aws.lines().collect();
        assert!(aws_lines[a - 1].starts_with("| i-000"));
        assert!(aws_lines[b - 1].starts_with("| i-000"));
    }

    #[test]
    fn duckdb_sqlite_rich_and_unicode_aligned_tables() {
        // DuckDB box with column-type row + merged bottom footer band
        let duck = build_duckdb_table(40);
        let out = format(&duck, 16 * 1024).expect("DuckDB table should compact");
        assert!(out.starts_with("[table: 40 rows, TSV, typed;"));
        assert!(out.contains("types: int32\tvarchar\tvarchar\tvarchar\n"));
        assert!(out.contains("region=eu-west-1"));
        assert!(out.contains("status?=active"));
        assert!(out.ends_with("40 rows (40 shown)\n"));
        assert_bijective(&duck, &out);

        // DuckDB Tier 2 preserves `types:` and merged footer
        let duck_t2 = format(&duck, 450).expect("DuckDB Tier 2 should compact");
        assert!(duck_t2.len() <= 450);
        assert!(duck_t2.contains("types: int32\tvarchar\tvarchar\tvarchar\n"));
        assert!(duck_t2.contains("[stdout:"));
        assert!(duck_t2.ends_with("40 rows (40 shown)\n"));

        // Rich rounded Unicode box (`╭─┬─╮` / `╰─┴─╯`) without type row
        let rich = "\
╭────┬───────────┬────────────┬─────────╮
│ id │ region    │ service    │ state   │
├────┼───────────┼────────────┼─────────┤
│  1 │ ap-east-1 │ auth-api   │ healthy │
│  2 │ ap-east-1 │ billing    │ healthy │
│  3 │ ap-east-1 │ checkout   │ healthy │
│  4 │ ap-east-1 │ search-api │ healthy │
│  5 │ ap-east-1 │ mailer     │ failing │
│  6 │ ap-east-1 │ gateway    │ healthy │
╰────┴───────────┴────────────┴─────────╯
";
        let rich_out = format(rich, 8192).expect("Rich rounded table should compact");
        assert!(!rich_out.contains("types: "));
        assert_bijective(rich, &rich_out);

        // psql Unicode linestyle (`border = 1`, no outer borders, centered header)
        let ualigned = "  id │  region   │    host    │ status  \n\
─────┼───────────┼────────────┼─────────\n\
   1 │ us-east-1 │ api-001    │ running\n\
   2 │ us-east-1 │ api-002    │ running\n\
   3 │ us-east-1 │ api-003    │ running\n\
   4 │ us-east-1 │ api-004    │ running\n\
   5 │ us-east-1 │ api-005    │ stopped\n\
(5 rows)\n";
        let ua_out = format(ualigned, 8192).expect("Unicode aligned table should compact");
        assert_eq!(
            parse_table(ualigned).unwrap().kind,
            TableKind::UnicodeAligned
        );
        assert_bijective(ualigned, &ua_out);
    }

    #[test]
    fn markdown_pipe_table_24_rows_and_minimum_row_threshold() {
        let md = build_markdown_table(24);
        let out = format(&md, 16 * 1024).expect("24-row markdown table should compact");
        assert!(out.contains("region=us-west-2"));
        assert!(out.contains("status?=healthy"));
        assert_bijective(&md, &out);
        let pct = (md.len() - out.len()) * 100 / md.len();
        assert!(
            pct >= 50,
            "expected >=50% reduction on markdown, got {pct}%"
        );

        // Fewer than 6 rows must fail closed for Markdown pipe tables.
        let small_md = build_markdown_table(5);
        assert!(format(&small_md, 16 * 1024).is_none());
    }

    #[test]
    fn adversarial_cells_escaping_unicode_nulls_and_grammar_safety() {
        // 1. ASCII grid containing literal `|`, tabs, `.` under majority default,
        // `\.`, backslashes, empty cells, NULL, Unicode UTF-8, and tricky column names!
        let mut raw = String::new();
        let border = "+------+----------------+------------+------------+----------------+\n";
        raw.push_str(border);
        raw.push_str("| id   | expr           | ok?        | k=v        | status         |\n");
        raw.push_str(border);
        raw.push_str("| 1    | a | b          | café       |            | running        |\n");
        raw.push_str("| 2    | foo|bar|baz    | 東京       | NULL       | .              |\n");
        raw.push_str("| 3    | types: int     | a\tb       | \\.         | running        |\n");
        raw.push_str("| 4    | cols: x        | 🚀         | C:\\temp    | running        |\n");
        raw.push_str("| 5    | title: hi      |            |            | running        |\n");
        raw.push_str("| 6    | plain          | naïve      | x=y?z      | running        |\n");
        raw.push_str("| 7    | alpha          | αβγ        |            | running        |\n");
        raw.push_str("| 8    | beta           |            |            | running        |\n");
        raw.push_str("| 9    | gamma          |            |            |                |\n");
        raw.push_str("| 10   | delta          |            |            | running        |\n");
        raw.push_str(border);

        let out = format(&raw, 16 * 1024).expect("adversarial ASCII grid should compact");
        assert!(out.contains("status?=running"));
        // Literal `.` in row 2 must be escaped as `\.`
        assert!(out.contains("\t\\.\n"));
        // Tab in row 3 must be escaped as `\t`
        assert!(out.contains("a\\tb"));
        // Backslash-dot in row 3 must be escaped as `\\.`
        assert!(out.contains("\\\\."));
        assert_bijective(&raw, &out);

        // 2. psql table with literal `|` in a cell + empty trailing cell + CRLF + leading blank lines
        let psql_pipe = "\r\n\r\n id |   pattern    |  region   | note \r\n----+--------------+-----------+------\r\n  1 | foo | bar    | us-east-1 |      \r\n  2 | baz | qux    | us-east-1 | ok   \r\n  3 | one          | us-east-1 | .    \r\n  4 | two          | us-east-1 |      \r\n  5 | three        | us-east-1 |      \r\n(5 rows)\r\n";
        let out2 = format(psql_pipe, 16 * 1024).expect("psql with literal pipe should compact");
        assert_bijective(psql_pipe, &out2);
        let decoded = decode_table(&out2).unwrap();
        assert_eq!(decoded.rows[0][1], "foo | bar");
        assert_eq!(decoded.rows[0][3], "");
        assert_eq!(decoded.rows[1][1], "baz | qux");

        // 3. All-constant table (zero varying columns) round-trips all N rows cleanly!
        let all_const = "\
+-----------+------------+-----------+
|  region   |    env     |  status   |
+-----------+------------+-----------+
| us-east-1 | production | healthy   |
| us-east-1 | production | healthy   |
| us-east-1 | production | healthy   |
| us-east-1 | production | healthy   |
| us-east-1 | production | healthy   |
+-----------+------------+-----------+
(5 rows)
";
        let ac_out = format(all_const, 8192).expect("all-constant table should compact");
        assert!(ac_out.starts_with("[table: 5 rows; col=V const]\n"));
        assert_bijective(all_const, &ac_out);

        // 4. Markdown table with escaped pipe `\|` and duplicate column names
        let md_escaped = "\
| id | id | expr | status |
| --- | --- | --- | --- |
| 1 | 10 | a \\| b | running |
| 2 | 20 | c \\| d | running |
| 3 | 30 | e | running |
| 4 | 40 | f | running |
| 5 | 50 | g | running |
| 6 | 60 | h | stopped |
";
        let md_out = format(md_escaped, 8192).expect("markdown with escaped pipe should compact");
        assert_bijective(md_escaped, &md_out);
        let md_dec = decode_table(&md_out).unwrap();
        assert_eq!(md_dec.headers, vec!["id", "id", "expr", "status"]);
        assert_eq!(md_dec.rows[0][2], "a \\| b");
    }

    #[test]
    fn non_tables_and_ambiguous_inputs_return_none() {
        // 1. Rust match arms containing `|`
        let rust_code = "\
fn classify(x: Token) -> u8 {
    match x {
        Token::Plus | Token::Minus => 1,
        Token::Star | Token::Slash => 2,
        Token::Eq | Token::Ne => 3,
        Token::Lt | Token::Gt => 4,
        Token::And | Token::Or => 5,
        _ => 0,
    }
}
";
        assert!(format(rust_code, 8192).is_none());

        // 2. Unified git diff of a table
        let diff = "\
--- a/README.md
+++ b/README.md
@@ -1,8 +1,8 @@
 | col1 | col2 |
 | --- | --- |
-| a | 1 |
+| a | 2 |
 | b | 3 |
 | c | 4 |
 | d | 5 |
 | e | 6 |
 | f | 7 |
";
        assert!(format(diff, 8192).is_none());

        // 3. Docker Compose pipe-delimited logs
        let compose_logs = "\
api-1    | 2026-11-25T10:00:01Z INFO listening on :8080
worker-1 | 2026-11-25T10:00:02Z INFO connected to redis
api-1    | 2026-11-25T10:00:03Z INFO GET /health 200
api-1    | 2026-11-25T10:00:04Z INFO GET /health 200
api-1    | 2026-11-25T10:00:05Z INFO GET /health 200
worker-1 | 2026-11-25T10:00:06Z INFO job 42 done
";
        assert!(format(compose_logs, 8192).is_none());

        // 4. Markdown document with prose surrounding a table
        let prose_md = format!(
            "# Report\n\nHere are the latest metrics from our production cluster.\nThey were collected over the past 24 hours.\n\n{}\nLet me know if you need more details.\n",
            build_markdown_table(10)
        );
        assert!(format(&prose_md, 16 * 1024).is_none());

        // 5. psql multi-line wrapped cell (`+` continuation in middle and last column)
        let psql_wrapped_mid = " id |   note   | status \n\
----+----------+--------\n\
  1 | line one+| ok\n\
    | line two |\n\
  2 | normal   | ok\n\
  3 | normal   | ok\n\
  4 | normal   | ok\n\
(4 rows)\n";
        assert!(format(psql_wrapped_mid, 8192).is_none());

        let psql_wrapped_last = " id | status | note\n\
----+--------+---------\n\
  1 | ok     | line 1 +\n\
    |        | line 2\n\
  2 | ok     | normal\n\
  3 | ok     | normal\n\
  4 | ok     | normal\n\
(4 rows)\n";
        assert!(format(psql_wrapped_last, 8192).is_none());

        // 6. Row-divided ASCII grid with wrapped multi-line cell
        let grid_wrapped = "\
+----+----------+--------+
| id | note     | status |
+----+----------+--------+
| 1  | line one | ok     |
|    | line two |        |
+----+----------+--------+
| 2  | normal   | ok     |
+----+----------+--------+
| 3  | normal   | ok     |
+----+----------+--------+
| 4  | normal   | ok     |
+----+----------+--------+
";
        assert!(format(grid_wrapped, 8192).is_none());

        // 7. Irregular column count
        let irregular = "\
 id | name | status
----+------+-------
  1 | a    | ok
  2 | b    | ok
  3 | c
  4 | d    | ok
";
        assert!(format(irregular, 8192).is_none());

        // 8. Too few rows (< 4 for psql)
        assert!(format(&build_psql_table(3), 8192).is_none());

        // 9. Single-column table (< 2 cols)
        let one_col = "\
+--------+
| name   |
+--------+
| alpha  |
| beta   |
| gamma  |
| delta  |
+--------+
";
        assert!(format(one_col, 8192).is_none());

        // 10. ANSI colored table fails closed
        let ansi = build_psql_table(10).replace("running", "\x1b[32mrunning\x1b[0m");
        assert!(format(&ansi, 8192).is_none());

        // 11. Two concatenated tables fail closed (never silently drop second table)
        let two_tables = format!("{}\n{}", build_psql_table(5), build_psql_table(5));
        assert!(format(&two_tables, 32 * 1024).is_none());

        // 12. Impossibly tiny budget fails closed
        assert!(format(&build_psql_table(50), 20).is_none());

        // 13. Already ultra-compact small table where savings < 15% and < 120 B
        let tiny_md = "\
|a|b|
|--|--|
|1|2|
|3|4|
|5|6|
|7|8|
|9|0|
|a|b|
";
        assert!(format(tiny_md, 8192).is_none());
    }

    #[test]
    fn decode_table_rejects_corrupted_views() {
        // Missing trailing newline
        assert!(decode_table("[table: 4 rows, TSV]\ncols: a\tb\n1\t2\n3\t4\n5\t6\n7\t8").is_none());
        // Truncated row count
        assert!(decode_table("[table: 4 rows, TSV]\ncols: a\tb\n1\t2\n3\t4\n").is_none());
        // Wrong column count in a row
        assert!(
            decode_table("[table: 4 rows, TSV]\ncols: a\tb\n1\t2\n3\t4\t5\n6\t7\n8\t9\n").is_none()
        );
        // Invalid escape sequence
        assert!(
            decode_table("[table: 4 rows, TSV]\ncols: a\tb\n1\t\\x\n2\t3\n4\t5\n6\t7\n").is_none()
        );
        // Unescaped `?` not followed by `=` in col spec
        assert!(
            decode_table("[table: 4 rows, TSV]\ncols: a?b\tc\n1\t2\n3\t4\n5\t6\n7\t8\n").is_none()
        );
    }

    #[test]
    fn measure_representative_byte_reductions() {
        // Sanity check & print-friendly assertion of realistic compression ratios
        // across all 4 table formats.
        let cases: Vec<(&str, String, usize)> = vec![
            ("psql-50-tier1", build_psql_table(50), 32 * 1024),
            ("psql-500-tier1", build_psql_table(500), 64 * 1024),
            ("psql-500-tier2-2KB", build_psql_table(500), 2_048),
            ("mysql-30-tier1", build_mysql_table(30), 32 * 1024),
            ("duckdb-40-tier1", build_duckdb_table(40), 32 * 1024),
            ("markdown-24-tier1", build_markdown_table(24), 32 * 1024),
        ];
        for (label, raw, budget) in cases {
            let parsed = parse_table(&raw).unwrap_or_else(|| panic!("{label} failed to parse"));
            let out = format(&raw, budget).unwrap_or_else(|| panic!("{label} failed to compact"));
            assert!(out.len() <= budget, "{label} exceeded budget");
            assert!(out.len() < raw.len(), "{label} did not shrink");
            let saved = raw.len() - out.len();
            let saved_pct = saved as f64 * 100.0 / raw.len() as f64;
            assert!(
                saved_pct >= 50.0,
                "{label} ({:?}): expected >=50% reduction, got {saved_pct:.1}% ({} -> {})",
                parsed.kind,
                raw.len(),
                out.len()
            );
        }
    }

    #[test]
    fn markdown_escaped_pipes_trailing_whitespace_and_truncated_row_fidelity() {
        // Escaped pipes in headers & cells (including `\|` adjacent to closing `|`,
        // consecutive `\|\|`, and even backslashes `\\|` before delimiter/closing pipe),
        // mixed with trailing spaces, trailing tabs, and CRLF.
        let md_valid = concat!(
            "| id | expr \\| rule | region | path | status |   \t\r\n",
            "| ---: | --- | --- | --- | :---: |  \t \r\n",
            "| 1 | a \\| b | us-east-1 | C:\\\\| running |   \r\n",
            "| 2 | tail \\| | us-east-1 | /var/log | running |\t\r\n",
            "| 3 | x \\|\\| y | us-east-1 | D:\\\\| running | \t \r\n",
            "| 4 | plain | us-east-1 | /tmp | running |  \r\n",
            "| 5 | a \\\\\\| b | us-east-1 | /opt | running |\r\n",
            "| 6 | last | us-east-1 | /etc | stopped |   \t\r\n",
        );
        let out = format(md_valid, 8192)
            .expect("escaped-pipe markdown table with trailing whitespace should compact");
        assert_bijective(md_valid, &out);
        let dec = decode_table(&out).unwrap();
        assert_eq!(
            dec.headers,
            vec!["id", "expr \\| rule", "region", "path", "status"]
        );
        assert_eq!(dec.rows[0][1], "a \\| b");
        assert_eq!(dec.rows[0][3], "C:\\\\");
        assert_eq!(dec.rows[1][1], "tail \\|");
        assert_eq!(dec.rows[2][1], "x \\|\\| y");
        assert_eq!(dec.rows[4][1], "a \\\\\\| b");

        // Truncated Markdown row ending with an escaped pipe (`\|`) has no unescaped
        // closing delimiter and must fail closed instead of stripping `|` and keeping `\`.
        let md_truncated = "\
| id | expr |
| --- | --- |
| 1 | ok |
| 2 | broken \\|
| 3 | ok |
| 4 | ok |
| 5 | ok |
| 6 | ok |
";
        assert!(parse_table(md_truncated).is_none());
        assert!(format(md_truncated, 8192).is_none());
    }

    #[test]
    fn prefix_hoisting_and_anomaly_priority_on_500_row_psql_table() {
        let mut psql = String::from(
            "  id  |   region   |  status  |        endpoint        \n\
             ------+------------+----------+------------------------\n",
        );
        for i in 1..=500 {
            let status = match i {
                37 => "degraded",
                214 => "failed",
                488 => "warn",
                _ => "healthy",
            };
            let _ = writeln!(
                psql,
                " {i:>4} | us-east-1  | {status:<8} | /v1/orders/shard-{i:03}   "
            );
        }
        psql.push_str("(500 rows)\n");

        // Tier 1 lossless: hoists constant `region`, default `status`, and prefix `endpoint`.
        let tier1 = format(&psql, 32 * 1024).expect("Tier 1 lossless should compact");
        assert!(
            tier1.starts_with(
                "[table: 500 rows, TSV; col=V const, col?=V default (.=V), col^=P prefix]\n"
            ),
            "{tier1}"
        );
        assert!(tier1.contains("region=us-east-1"), "{tier1}");
        assert!(tier1.contains("status?=healthy"), "{tier1}");
        assert!(tier1.contains("endpoint^=/v1/orders/shard-"), "{tier1}");
        assert_bijective(&psql, &tier1);
        assert!(
            tier1.len() < 6_000,
            "expected massive Tier 1 prefix savings (<6KB vs 28KB raw), got {} B",
            tier1.len()
        );

        // Tier 2 bounded (budget 1,200 B): preserves ALL 3 middle anomalies (37, 214, 488)
        // ahead of routine healthy rows, with exact [stdout:A-B] pointers on every gap.
        let tier2 = format(&psql, 1_200).expect("Tier 2 bounded should compact");
        assert!(tier2.len() <= 1_200, "len={}", tier2.len());
        assert!(tier2.contains("37\tdegraded\t037\n"), "{tier2}");
        assert!(tier2.contains("214\tfailed\t214\n"), "{tier2}");
        assert!(tier2.contains("488\twarn\t488\n"), "{tier2}");
        assert!(tier2.ends_with("(500 rows)\n"), "{tier2}");

        // Verify every [stdout:A-B] pointer matches exact 1-based lines in raw stdout.
        let raw_lines: Vec<&str> = psql.lines().collect();
        let mut elision_count = 0usize;
        for line in tier2.lines() {
            if let Some(after) = line.split("[stdout:").nth(1) {
                elision_count += 1;
                let range = after.split(']').next().unwrap();
                let (a, b): (usize, usize) = if let Some((x, y)) = range.split_once('-') {
                    (x.parse().unwrap(), y.parse().unwrap())
                } else {
                    let v: usize = range.parse().unwrap();
                    (v, v)
                };
                assert!(raw_lines[a - 1].contains("/v1/orders/shard-"));
                assert!(raw_lines[b - 1].contains("/v1/orders/shard-"));
            }
        }
        assert!(
            elision_count >= 3,
            "expected split gaps around anomalies:\n{tier2}"
        );
    }

    #[test]
    fn unicode_heavy_double_and_mixed_box_variants_round_trip() {
        // 1. Python `rich` HEAVY_HEAD (heavy header `┃`, light body `│`, mixed `┡━╇━┩`)
        let rich_heavy = "\
┏━━━━┳━━━━━━━━━━━┳━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━┳━━━━━━━━━━┓
┃ id ┃ namespace ┃ image                        ┃ status   ┃
┡━━━━╇━━━━━━━━━━━╇━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━╇━━━━━━━━━━┩
│  1 │ prod-core │ ghcr.io/acme/platform/api    │ Running  │
│  2 │ prod-core │ ghcr.io/acme/platform/web    │ Running  │
│  3 │ prod-core │ ghcr.io/acme/platform/worker │ Failed   │
│  4 │ prod-core │ ghcr.io/acme/platform/cron   │ Running  │
│  5 │ prod-core │ ghcr.io/acme/platform/auth   │ Running  │
└────┴───────────┴──────────────────────────────┴──────────┘
";
        let out_rh = format(rich_heavy, 8192).expect("rich HEAVY_HEAD should compact");
        assert!(out_rh.contains("namespace=prod-core"), "{out_rh}");
        assert!(out_rh.contains("image^=ghcr.io/acme/platform/"), "{out_rh}");
        assert_bijective(rich_heavy, &out_rh);

        // 2. Double-outer / single-inner box (`╔═╤═╗` / `║ a │ b ║` / `╠═╪═╣` / `╚═╧═╝`)
        let double_mixed = "\
╔════╤═══════════╤════════════════════════════╤═════════╗
║ id │ region    │ arn                        │ state   ║
╠════╪═══════════╪════════════════════════════╪═════════╣
║  1 │ us-east-1 │ arn:aws:s3:::acme-prod-01  │ active  ║
║  2 │ us-east-1 │ arn:aws:s3:::acme-prod-02  │ active  ║
║  3 │ us-east-1 │ arn:aws:s3:::acme-prod-03  │ active  ║
║  4 │ us-east-1 │ arn:aws:s3:::acme-prod-04  │ failed  ║
║  5 │ us-east-1 │ arn:aws:s3:::acme-prod-05  │ active  ║
╚════╧═══════════╧════════════════════════════╧═════════╝
";
        let out_dm = format(double_mixed, 8192).expect("double-outer/single-inner should compact");
        assert!(out_dm.contains("region=us-east-1"), "{out_dm}");
        assert!(out_dm.contains("arn^=arn:aws:s3:::acme-prod-"), "{out_dm}");
        assert_bijective(double_mixed, &out_dm);

        // 3. Heavy-outer / light-inner box (`┏━┯━┓` / `┃ a │ b ┃` / `┣━┿━┫` / `┗━┷━┛`)
        let heavy_mixed = "\
┏━━━━┯━━━━━━━━━━━┯━━━━━━━━━━━━┯━━━━━━━━━┓
┃ id │ env       │ service    │ state   ┃
┣━━━━┿━━━━━━━━━━━┿━━━━━━━━━━━━┿━━━━━━━━━┫
┃  1 │ staging   │ auth-api   │ healthy ┃
┃  2 │ staging   │ ledger-api │ healthy ┃
┃  3 │ staging   │ order-api  │ healthy ┃
┃  4 │ staging   │ search-api │ healthy ┃
┃  5 │ staging   │ mail-api   │ warn    ┃
┗━━━━┷━━━━━━━━━━━┷━━━━━━━━━━━━┷━━━━━━━━━┛
";
        let out_hm = format(heavy_mixed, 8192).expect("heavy-outer/light-inner should compact");
        assert!(out_hm.contains("env=staging"), "{out_hm}");
        assert_bijective(heavy_mixed, &out_hm);

        // 4. Full double-line box (`╔═╦═╗` / `║ a ║ b ║` / `╠═╬═╣` / `╚═╩═╝`)
        let double_full = "\
╔════╦═══════════╦════════════╦═════════╗
║ id ║ env       ║ service    ║ state   ║
╠════╬═══════════╬════════════╬═════════╣
║  1 ║ prod      ║ auth-api   ║ healthy ║
║  2 ║ prod      ║ ledger-api ║ healthy ║
║  3 ║ prod      ║ order-api  ║ healthy ║
║  4 ║ prod      ║ search-api ║ healthy ║
║  5 ║ prod      ║ mail-api   ║ healthy ║
╚════╩═══════════╩════════════╩═════════╝
";
        let out_df = format(double_full, 8192).expect("full double box should compact");
        assert!(out_df.contains("env=prod"), "{out_df}");
        assert!(out_df.contains("state=healthy"), "{out_df}");
        assert_bijective(double_full, &out_df);
    }

    #[test]
    fn sqlite_underlined_and_wide_whitespace_cli_tables_preserve_anomalies() {
        // 1. `sqlite3 -header -column` dashed-underline table
        let mut sqlite = String::from(
            "id    region     env         status    endpoint            \n\
             ----  ---------  ----------  --------  --------------------\n",
        );
        for i in 1..=20 {
            let status = if i == 11 { "error" } else { "healthy" };
            let _ = writeln!(
                sqlite,
                "{i:<4}  us-west-2  production  {status:<8}  /v2/billing/node-{i:02}"
            );
        }
        let parsed_sq = parse_table(&sqlite).expect("sqlite3 underlined table should parse");
        assert_eq!(parsed_sq.kind, TableKind::SimpleUnderlined);
        let out_sq = format(&sqlite, 8192).expect("sqlite3 underlined table should compact");
        assert!(out_sq.contains("region=us-west-2"), "{out_sq}");
        assert!(out_sq.contains("env=production"), "{out_sq}");
        assert!(out_sq.contains("endpoint^=/v2/billing/node-"), "{out_sq}");
        assert_bijective(&sqlite, &out_sq);

        // 2. Wide whitespace-padded `kubectl get pods` table (40 rows, 3 anomalies in middle)
        let mut kube = String::from(
            "NAME                                 NAMESPACE    READY   STATUS             RESTARTS   AGE\n",
        );
        for i in 1..=40 {
            let (ready, status, restarts) = match i {
                14 => ("0/1", "CrashLoopBackOff", "9"),
                23 => ("0/1", "OOMKilled", "4"),
                31 => ("0/1", "ImagePullBackOff", "0"),
                _ => ("1/1", "Running", "0"),
            };
            let _ = writeln!(
                kube,
                "payments-worker-7c9d8b5f-{i:03}         production   {ready:<5}   {status:<16}   {restarts:<8}   12d"
            );
        }
        let parsed_k = parse_table(&kube).expect("kubectl whitespace table should parse");
        assert_eq!(parsed_k.kind, TableKind::WhitespaceAligned);

        let k_t1 = format(&kube, 8192).expect("kubectl Tier 1 should compact");
        assert!(k_t1.contains("NAMESPACE=production"), "{k_t1}");
        assert!(k_t1.contains("AGE=12d"), "{k_t1}");
        assert!(k_t1.contains("STATUS?=Running"), "{k_t1}");
        assert!(k_t1.contains("NAME^=payments-worker-7c9d8b5f-"), "{k_t1}");
        assert_bijective(&kube, &k_t1);

        // Tier 2 tight budget: MUST keep CrashLoopBackOff, OOMKilled, and ImagePullBackOff!
        let k_t2 = format(&kube, 650).expect("kubectl Tier 2 should compact");
        assert!(k_t2.len() <= 650, "len={}", k_t2.len());
        assert!(k_t2.contains("CrashLoopBackOff"), "{k_t2}");
        assert!(k_t2.contains("OOMKilled"), "{k_t2}");
        assert!(k_t2.contains("ImagePullBackOff"), "{k_t2}");

        // 3. `docker ps` multi-word ALL-CAPS headers with `Exited (1)` anomaly
        let mut docker = String::from(
            "CONTAINER ID   IMAGE                         STATUS                 NAMES\n",
        );
        for i in 1..=12 {
            let status = if i == 7 {
                "Exited (1) 2m ago"
            } else {
                "Up 3 days"
            };
            let _ = writeln!(
                docker,
                "a1b2c3d4e5{i:02}   ghcr.io/acme/backend/svc-{i:02}   {status:<20}   acme-svc-{i:02}"
            );
        }
        let d_out = format(&docker, 8192).expect("docker ps table should compact");
        assert!(
            d_out.contains("IMAGE^=ghcr.io/acme/backend/svc-"),
            "{d_out}"
        );
        assert!(d_out.contains("STATUS?=Up 3 days"), "{d_out}");
        assert_bijective(&docker, &d_out);

        // 4. Column name containing literal `^` escapes cleanly and round-trips;
        //    corrupted empty prefix `col^=` fails closed.
        assert!(
            decode_table(
                "[table: 4 rows, TSV; col^=P prefix]\ncols: a\tb^=\n1\t2\n3\t4\n5\t6\n7\t8\n"
            )
            .is_none()
        );
        assert!(
            decode_table("[table: 4 rows, TSV]\ncols: a\tb^=abc\n1\t2\n3\t4\n5\t6\n7\t8\n")
                .is_none()
        );
    }

    #[test]
    fn adversarial_bom_wide_cjk_emoji_duckdb_rounded_clickhouse_and_28_cols() {
        // 1. UTF-8 BOM + DuckDB rounded box (`╭─┬─╮` / `╰─┴─╯`) with type-annotation row
        //    (`int64`, `varchar`, `timestamp`, `timestamp_tz`, `decimal(10, 2)`) and merged footer.
        let duckdb_rounded = concat!(
            "\u{feff}╭───────┬──────────────────┬─────────────────────┬────────────────────────┬────────────────╮\n",
            "│  id   │       name       │     created_at      │       updated_at       │     amount     │\n",
            "│ int64 │     varchar      │      timestamp      │      timestamp_tz      │ decimal(10, 2) │\n",
            "├───────┼──────────────────┼─────────────────────┼────────────────────────┼────────────────┤\n",
            "│     1 │ 東京タワー       │ 2026-01-01 00:00:00 │ 2026-01-01 00:00:00+00 │          19.99 │\n",
            "│     2 │ ✅ active        │ 2026-01-02 00:00:00 │ 2026-01-02 00:00:00+00 │          29.99 │\n",
            "│     3 │ ❌ failed        │ 2026-01-03 00:00:00 │ 2026-01-03 00:00:00+00 │          39.99 │\n",
            "│     4 │ 👨‍👩‍👧 family        │ 2026-01-04 00:00:00 │ 2026-01-04 00:00:00+00 │          49.99 │\n",
            "│     5 │ café\u{0301} ok       │ 2026-01-05 00:00:00 │ 2026-01-05 00:00:00+00 │          59.99 │\n",
            "│     6 │ ＡＢＣ full      │ 2026-01-06 00:00:00 │ 2026-01-06 00:00:00+00 │          69.99 │\n",
            "├───────┴──────────────────┴─────────────────────┴────────────────────────┴────────────────┤\n",
            "│ 6 rows                                                                         5 columns │\n",
            "╰──────────────────────────────────────────────────────────────────────────────────────────╯\n",
        );
        let d_view = format(duckdb_rounded, 8192).expect("BOM DuckDB rounded box should compact");
        assert!(d_view.contains("cols: id\tname\t"), "{d_view}");
        assert!(
            d_view.contains("types: int64\tvarchar\ttimestamp\ttimestamp_tz\tdecimal(10, 2)\n"),
            "{d_view}"
        );
        assert!(d_view.contains("東京タワー"), "{d_view}");
        assert!(d_view.contains("✅ active"), "{d_view}");
        assert!(d_view.contains("👨‍👩‍👧 family"), "{d_view}");
        assert!(d_view.contains("6 rows  5 columns\n"), "{d_view}");
        assert_bijective(duckdb_rounded, &d_view);

        // 2. Wide CJK / emoji (`✅`, `❌`, `👨‍👩‍👧`, `東京`) WITH literal `|` inside cells:
        //    display-width joint slicing must align cleanly on exact column boundaries!
        let cjk_pipe_box = concat!(
            "+----+------------------+--------+--------+\n",
            "| id | label            | status | env    |\n",
            "+----+------------------+--------+--------+\n",
            "| 1  | 東京 | a         | ✅ ok  | prod   |\n",
            "| 2  | ❌ err | b       | ❌ bad | prod   |\n",
            "| 3  | 👨‍👩‍👧 team | c      | ✅ ok  | prod   |\n",
            "| 4  | cafe\u{0301} | d         | ✅ ok  | prod   |\n",
            "| 5  | ＡＢ | e         | ✅ ok  | prod   |\n",
            "+----+------------------+--------+--------+\n",
        );
        let cjk_view =
            format(cjk_pipe_box, 8192).expect("wide CJK/emoji + literal | should compact");
        assert!(cjk_view.contains("東京 | a"), "{cjk_view}");
        assert!(cjk_view.contains("❌ err | b"), "{cjk_view}");
        assert!(cjk_view.contains("👨‍👩‍👧 team | c"), "{cjk_view}");
        assert!(cjk_view.contains("ＡＢ | e"), "{cjk_view}");
        assert_bijective(cjk_pipe_box, &cjk_view);

        // 3. Char-count-padded (e.g. `sqlite3 -column`) CJK underlined table falls back cleanly.
        let sqlite_cjk = concat!(
            "id    city        status  region   \n",
            "----  ----------  ------  ---------\n",
            "1     東京タワー       ok      ap-east-1\n",
            "2     大阪城         ok      ap-east-1\n",
            "3     京都駅         ok      ap-east-1\n",
            "4     札幌時計台       ok      ap-east-1\n",
            "5     名古屋城        ok      ap-east-1\n",
            "6     福岡タワー       ok      ap-east-1\n",
        );
        let sq_view =
            format(sqlite_cjk, 8192).expect("char-count-padded CJK sqlite table should compact");
        assert!(sq_view.contains("region=ap-east-1"), "{sq_view}");
        assert!(sq_view.contains("東京タワー"), "{sq_view}");
        assert_bijective(sqlite_cjk, &sq_view);

        // 4. ClickHouse `PrettyCompact` (`┌─id─┬─name─┐`) with inline header in top border
        //    and verbose ClickHouse elapsed/processed footer.
        let ch_pretty_compact = concat!(
            "┌─id─┬─service─────┬─env──┬─status─┬─latency_ms─┐\n",
            "│  1 │ orders-api  │ prod │ ok     │         12 │\n",
            "│  2 │ orders-api  │ prod │ ok     │         15 │\n",
            "│  3 │ orders-api  │ prod │ ok     │         11 │\n",
            "│  4 │ orders-api  │ prod │ error  │        420 │\n",
            "│  5 │ orders-api  │ prod │ ok     │         14 │\n",
            "│  6 │ orders-api  │ prod │ ok     │         13 │\n",
            "└────┴─────────────┴──────┴────────┴────────────┘\n",
            "6 rows in set. Elapsed: 0.004 sec. Processed 12.40 thousand rows, 1.85 MB (3.10 million rows/s., 462.50 MB/s.)\n",
        );
        let ch_view =
            format(ch_pretty_compact, 8192).expect("ClickHouse PrettyCompact should compact");
        assert!(ch_view.contains("service=orders-api"), "{ch_view}");
        assert!(ch_view.contains("env=prod"), "{ch_view}");
        assert!(ch_view.contains("status?=ok"), "{ch_view}");
        assert!(ch_view.contains("6 rows in set. Elapsed:"), "{ch_view}");
        assert_bijective(ch_pretty_compact, &ch_view);

        // 5. Wide 28-column DuckDB table with wide padded merged footer band (width > 300 cols)
        //    and Tier 2 tight-budget preview preserving exact `[stdout:A-B]` pointers and anomalies!
        let ncols = 28usize;
        let col_w = 10usize;
        let seg = "─".repeat(col_w);
        let top = format!(
            "┌{}┐\n",
            std::iter::repeat_n(seg.as_str(), ncols)
                .collect::<Vec<_>>()
                .join("┬")
        );
        let mid = format!(
            "├{}┤\n",
            std::iter::repeat_n(seg.as_str(), ncols)
                .collect::<Vec<_>>()
                .join("┼")
        );
        let fdiv = format!(
            "├{}┤\n",
            std::iter::repeat_n(seg.as_str(), ncols)
                .collect::<Vec<_>>()
                .join("┴")
        );
        let inner_w = ncols * col_w + (ncols - 1);
        let bot = format!("└{}┘\n", "─".repeat(inner_w));
        let hdr_row = format!(
            "│{}│\n",
            (0..ncols)
                .map(|c| {
                    let name = if c == 0 {
                        "id".to_owned()
                    } else if c == 1 {
                        "status".to_owned()
                    } else {
                        format!("col_{c:02}")
                    };
                    format!(" {:<8} ", name)
                })
                .collect::<Vec<_>>()
                .join("│")
        );
        let type_row = format!(
            "│{}│\n",
            (0..ncols)
                .map(|c| {
                    let ty = match c % 4 {
                        0 => "int64",
                        1 => "varchar",
                        2 => "float64",
                        _ => "timestamp",
                    };
                    format!(" {:<8} ", ty)
                })
                .collect::<Vec<_>>()
                .join("│")
        );
        let mut wide_duck = String::new();
        wide_duck.push_str(&top);
        wide_duck.push_str(&hdr_row);
        wide_duck.push_str(&type_row);
        wide_duck.push_str(&mid);
        for r in 1..=40 {
            let status = if r == 22 { "FAILED" } else { "ok" };
            let row = (0..ncols)
                .map(|c| {
                    let v = if c == 0 {
                        format!("{r}")
                    } else if c == 1 {
                        status.to_owned()
                    } else if c % 3 == 0 {
                        "prod".to_owned()
                    } else {
                        format!("v{r}_{c}")
                    };
                    format!(" {:<8} ", v)
                })
                .collect::<Vec<_>>()
                .join("│");
            let _ = writeln!(wide_duck, "│{row}│");
        }
        wide_duck.push_str(&fdiv);
        let left_f = " 40 rows";
        let right_f = "28 columns ";
        let pad = inner_w - left_f.len() - right_f.len();
        let _ = writeln!(wide_duck, "│{left_f}{}{right_f}│", " ".repeat(pad));
        wide_duck.push_str(&bot);

        let w_t1 = format(&wide_duck, 32_768).expect("28-col DuckDB Tier 1 should compact");
        assert!(w_t1.contains("40 rows  28 columns\n"), "{w_t1}");
        assert!(w_t1.contains("status?=ok"), "{w_t1}");
        assert_bijective(&wide_duck, &w_t1);

        let w_t2 = format(&wide_duck, 2400).expect("28-col DuckDB Tier 2 should compact");
        assert!(w_t2.len() <= 2400, "len={}", w_t2.len());
        assert!(
            w_t2.contains("FAILED"),
            "buried anomaly must be pinned:\n{w_t2}"
        );
        assert!(w_t2.contains("[stdout:"), "{w_t2}");
    }

    fn build_psql_vertical(count: usize) -> String {
        let mut out = String::new();
        for i in 1..=count {
            let status = match i {
                23 => "failed",
                77 => "timeout",
                _ => "ok",
            };
            let error_msg = match i {
                23 => "deadlock detected on relation orders",
                77 => "upstream gateway deadline exceeded",
                _ => "",
            };
            let owner = if i == 54 { "" } else { "team-payments" };
            let _ = write!(
                out,
                "-[ RECORD {i} ]----+-------------------------------------\n\
                 id               | {i}\n\
                 region           | us-east-1\n\
                 env              | production\n\
                 status           | {status}\n\
                 owner            | {owner}\n\
                 endpoint         | /v2/orders/shard-{i:04}\n\
                 error_msg        | {error_msg}\n"
            );
        }
        let _ = writeln!(out, "Time: 4.128 ms");
        out
    }

    fn build_mysql_vertical(count: usize) -> String {
        let mut out = String::new();
        for i in 1..=count {
            let status = if i == 19 { "failed" } else { "ok" };
            let last_error = if i == 19 {
                "Lock wait timeout exceeded"
            } else {
                "NULL"
            };
            let email = if i == 41 {
                "NULL".to_owned()
            } else {
                format!("user-{i:04}@acme.example.com")
            };
            let _ = writeln!(
                out,
                "*************************** {i}. row ***************************"
            );
            let _ = writeln!(out, "{:>10}: {i}", "id");
            let _ = writeln!(out, "{:>10}: eu-west-1", "region");
            let _ = writeln!(out, "{:>10}: production", "env");
            let _ = writeln!(out, "{:>10}: {status}", "status");
            let _ = writeln!(out, "{:>10}: {email}", "email");
            let _ = writeln!(out, "{:>10}: {last_error}", "last_error");
        }
        let _ = writeln!(out, "{count} rows in set (0.01 sec)");
        out
    }

    #[test]
    fn psql_vertical_expanded_display_hoists_pins_anomalies_and_verifies_spans() {
        // 1. 100-record `psql \x`: Tier 1 bijective round-trip + massive byte reduction.
        let raw = build_psql_vertical(100);
        let parsed = parse_table(&raw).expect("psql \\x should parse");
        assert_eq!(parsed.kind, TableKind::PsqlVertical);
        assert_eq!(parsed.rows.len(), 100);
        // Record 1 occupies lines 1..=8 (banner + 7 fields), Record 23 occupies lines 177..=184.
        assert_eq!(parsed.rows[0].line_no, 1);
        assert_eq!(parsed.row_end_line(0), 8);
        assert_eq!(parsed.rows[22].line_no, 177);
        assert_eq!(parsed.row_end_line(22), 184);

        let tier1 = format(&raw, 64 * 1024).expect("psql \\x Tier 1 should compact");
        assert!(tier1.contains("region=us-east-1"), "{tier1}");
        assert!(tier1.contains("env=production"), "{tier1}");
        assert!(tier1.contains("status?=ok"), "{tier1}");
        assert!(tier1.contains("owner?=team-payments"), "{tier1}");
        assert!(tier1.contains("endpoint^=/v2/orders/shard-"), "{tier1}");
        assert!(tier1.ends_with("Time: 4.128 ms\n"), "{tier1}");
        assert_bijective(&raw, &tier1);
        let t1_pct = 100.0 * (1.0 - tier1.len() as f64 / raw.len() as f64);
        assert!(
            t1_pct >= 85.0,
            "expected >=85% Tier 1 reduction on psql \\x, got {t1_pct:.1}% ({} -> {} B)",
            raw.len(),
            tier1.len()
        );

        // 2. Tier 2 bounded preview: pins failed (rec 23), timeout (rec 77), AND NULL-outlier
        //    owner (rec 54) with exact [stdout:A-B] record spans AND exact omitted-gap spans!
        let tier2 = format(&raw, 1_100).expect("psql \\x Tier 2 should compact");
        assert!(tier2.len() <= 1_100, "len={}", tier2.len());
        assert!(
            tier2.contains(
                "23\tfailed\t.\t0023\tdeadlock detected on relation orders [stdout:177-184]"
            ),
            "{tier2}"
        );
        assert!(
            tier2.contains("54\t.\t\t0054\t [stdout:425-432]"),
            "NULL-outlier record 54 must be pinned with exact span:\n{tier2}"
        );
        assert!(
            tier2.contains(
                "77\ttimeout\t.\t0077\tupstream gateway deadline exceeded [stdout:609-616]"
            ),
            "{tier2}"
        );
        // Verify every [stdout:A-B] span in Tier 2 points to exact RECORD start & final field!
        let raw_lines: Vec<&str> = raw.lines().collect();
        for line in tier2.lines() {
            if let Some(after) = line.split("[stdout:").nth(1) {
                let range = after.split(']').next().unwrap();
                let (a, b): (usize, usize) = range
                    .split_once('-')
                    .map(|(x, y)| (x.parse().unwrap(), y.parse().unwrap()))
                    .unwrap();
                assert!(
                    raw_lines[a - 1].starts_with("-[ RECORD "),
                    "span start {a} must be RECORD banner, got: {:?}",
                    raw_lines[a - 1]
                );
                assert!(
                    raw_lines[b - 1].starts_with("error_msg"),
                    "span end {b} must be final field, got: {:?}",
                    raw_lines[b - 1]
                );
            }
        }

        // 3. Boxed ASCII (`\pset border 2`) and Unicode (`\pset linestyle unicode`) `psql \x`.
        let mut boxed = String::new();
        for i in 1..=6 {
            let _ = write!(
                boxed,
                "+-[ RECORD {i} ]---+------------+\n\
                 | id             | {i:<10} |\n\
                 | region         | us-east-1  |\n\
                 | status         | ok         |\n"
            );
        }
        boxed.push_str("+----------------+------------+\n");
        let boxed_out = format(&boxed, 8192).expect("boxed psql \\x should compact");
        assert!(boxed_out.contains("region=us-east-1"), "{boxed_out}");
        assert_bijective(&boxed, &boxed_out);

        let mut unicode = String::new();
        for i in 1..=6 {
            let _ = write!(
                unicode,
                "─[ RECORD {i} ]────┼──────────\n\
                 id               │ {i}\n\
                 region           │ us-east-1\n\
                 expr             │ a │ b\n"
            );
        }
        let uni_out = format(&unicode, 8192).expect("unicode psql \\x should compact");
        assert!(uni_out.contains("expr=a │ b"), "{uni_out}");
        assert_bijective(&unicode, &uni_out);

        // 4. Compact unpadded `psql \x` (`id | 1` with `|` not aligned to `+`).
        let mut unpadded = String::new();
        for i in 1..=8 {
            let _ = write!(
                unpadded,
                "-[ RECORD {i} ]----+----\nid | {i}\nregion | prod\nstatus | ok\n"
            );
        }
        let unp_out = format(&unpadded, 8192).expect("unpadded psql \\x should compact");
        assert!(unp_out.contains("region=prod"), "{unp_out}");
        assert_bijective(&unpadded, &unp_out);
    }

    #[test]
    fn mysql_vertical_g_display_hoists_pins_anomalies_and_fails_closed_on_malformed() {
        // 1. 60-record `mysql \G`: Tier 1 bijective + Tier 2 anomaly & NULL-outlier pinning.
        let raw = build_mysql_vertical(60);
        let parsed = parse_table(&raw).expect("mysql \\G should parse");
        assert_eq!(parsed.kind, TableKind::MysqlVertical);
        assert_eq!(parsed.rows.len(), 60);
        // Record 19 spans lines (18*7 + 1)..=(19*7) = 127..=133; Record 41 spans 281..=287.
        assert_eq!(parsed.rows[18].line_no, 127);
        assert_eq!(parsed.row_end_line(18), 133);
        assert_eq!(parsed.rows[40].line_no, 281);
        assert_eq!(parsed.row_end_line(40), 287);

        let tier1 = format(&raw, 64 * 1024).expect("mysql \\G Tier 1 should compact");
        assert!(tier1.contains("region=eu-west-1"), "{tier1}");
        assert!(tier1.contains("env=production"), "{tier1}");
        assert!(tier1.contains("status?=ok"), "{tier1}");
        assert!(tier1.contains("last_error?=NULL"), "{tier1}");
        assert!(tier1.ends_with("60 rows in set (0.01 sec)\n"), "{tier1}");
        assert_bijective(&raw, &tier1);

        let tier2 = format(&raw, 900).expect("mysql \\G Tier 2 should compact");
        assert!(tier2.len() <= 900, "len={}", tier2.len());
        assert!(
            tier2.contains("19\tfailed\tuser-0019@acme.example.com\tLock wait timeout exceeded [stdout:127-133]"),
            "{tier2}"
        );
        assert!(
            tier2.contains("41\t.\tNULL\t. [stdout:281-287]"),
            "NULL-outlier email record 41 must be pinned:\n{tier2}"
        );

        // 2. Fail closed on multi-line values in `psql \x` (blank key continuation line).
        let psql_multiline = "\
-[ RECORD 1 ]----+--------
id               | 1
body             | line one
                 | line two
-[ RECORD 2 ]----+--------
id               | 2
body             | ok
-[ RECORD 3 ]----+--------
id               | 3
body             | ok
-[ RECORD 4 ]----+--------
id               | 4
body             | ok
";
        assert!(parse_table(psql_multiline).is_none());
        assert!(format(psql_multiline, 8192).is_none());

        // 3. Fail closed on multi-line value in `mysql \G` (continuation line without `: ` or extra field).
        let mysql_multiline = "\
*** 1. row ***
  id: 1
body: line one
line two continuation
*** 2. row ***
  id: 2
body: ok
*** 3. row ***
  id: 3
body: ok
*** 4. row ***
  id: 4
body: ok
";
        assert!(parse_table(mysql_multiline).is_none());

        let mysql_multiline_colon = "\
*** 1. row ***
  id: 1
body: line one
http://example.com:8080/path
*** 2. row ***
  id: 2
body: ok
*** 3. row ***
  id: 3
body: ok
*** 4. row ***
  id: 4
body: ok
";
        assert!(parse_table(mysql_multiline_colon).is_none());

        // 4. Fail closed on non-sequential / mismatched-schema / truncated records.
        let psql_nonseq = "\
-[ RECORD 1 ]----+----
id | 1
status | ok
-[ RECORD 3 ]----+----
id | 3
status | ok
-[ RECORD 4 ]----+----
id | 4
status | ok
-[ RECORD 5 ]----+----
id | 5
status | ok
";
        assert!(parse_table(psql_nonseq).is_none());

        let mysql_mismatch = "\
*** 1. row ***
  id: 1
name: a
*** 2. row ***
  id: 2
diff: b
*** 3. row ***
  id: 3
name: c
*** 4. row ***
  id: 4
name: d
";
        assert!(parse_table(mysql_mismatch).is_none());

        let psql_truncated_tail = "\
-[ RECORD 1 ]----+----
id | 1
status | ok
-[ RECORD 2 ]----+----
id | 2
status | ok
-[ RECORD 3 ]----+----
id | 3
status | ok
-[ RECORD 4 ]----+----
id | 4
status | ok
-[ RECORD 5 ]----+----
";
        assert!(parse_table(psql_truncated_tail).is_none());

        // 5. O(N) scale sanity on 1,500 vertical records (12,000+ lines).
        let big = build_psql_vertical(1_500);
        assert!(big.lines().count() > 12_000);
        let big_t2 = format(&big, 1_500).expect("12k-line psql \\x should compact cleanly");
        assert!(big_t2.len() <= 1_500);
        assert!(big_t2.contains("deadlock detected on relation orders"));
        assert!(big_t2.contains("[stdout:"));
    }

    #[test]
    fn mysql_vertical_handles_show_processlist_time_column_and_rejects_misaligned_continuations() {
        // 1. Real `SHOW PROCESSLIST\G` includes built-in `   Time: 0` right in the middle of Record 1.
        let mut proc_raw = String::new();
        for i in 1..=8 {
            let cmd = if i == 5 { "Query" } else { "Sleep" };
            let time = if i == 5 { 47 } else { 0 };
            let state = if i == 5 { "Sending data" } else { "" };
            let info = if i == 5 {
                "SELECT * FROM orders WHERE status = 'pending'"
            } else {
                "NULL"
            };
            let _ = writeln!(
                proc_raw,
                "*************************** {i}. row ***************************"
            );
            let _ = writeln!(proc_raw, "{:>7}: {}", "Id", 100 + i);
            let _ = writeln!(proc_raw, "{:>7}: app_user", "User");
            let _ = writeln!(proc_raw, "{:>7}: 10.0.1.{i}:5432{i}", "Host");
            let _ = writeln!(proc_raw, "{:>7}: prod_db", "db");
            let _ = writeln!(proc_raw, "{:>7}: {cmd}", "Command");
            let _ = writeln!(proc_raw, "{:>7}: {time}", "Time");
            let _ = writeln!(proc_raw, "{:>7}: {state}", "State");
            let _ = writeln!(proc_raw, "{:>7}: {info}", "Info");
        }
        proc_raw.push_str("8 rows in set (0.00 sec)\n");

        let parsed = parse_table(&proc_raw).expect("SHOW PROCESSLIST\\G should parse");
        assert_eq!(parsed.kind, TableKind::MysqlVertical);
        assert_eq!(parsed.rows.len(), 8);
        assert_eq!(
            parsed
                .headers
                .iter()
                .map(|h| h.as_ref())
                .collect::<Vec<_>>(),
            [
                "Id", "User", "Host", "db", "Command", "Time", "State", "Info"
            ]
        );
        let compact = format(&proc_raw, 8192).expect("SHOW PROCESSLIST\\G should compact");
        assert!(compact.contains("User=app_user"), "{compact}");
        assert!(compact.contains("db=prod_db"), "{compact}");
        assert!(compact.contains("Command?=Sleep"), "{compact}");
        assert!(compact.contains("\tTime\t"), "{compact}");
        assert!(compact.contains("Query\t47\tSending data"), "{compact}");
        assert!(compact.ends_with("8 rows in set (0.00 sec)\n"), "{compact}");
        assert_bijective(&proc_raw, &compact);

        // 2. Columns named `Total`, `Rows`, `Count`, `Elapsed`, and `Time` all parse cleanly.
        let mut metrics_raw = String::new();
        for i in 1..=6 {
            let _ = writeln!(
                metrics_raw,
                "*************************** {i}. row ***************************"
            );
            let _ = writeln!(metrics_raw, "{:>7}: {i}", "Id");
            let _ = writeln!(metrics_raw, "{:>7}: {}", "Total", i * 10);
            let _ = writeln!(metrics_raw, "{:>7}: {}", "Rows", i * 2);
            let _ = writeln!(metrics_raw, "{:>7}: {i}", "Count");
            let _ = writeln!(metrics_raw, "{:>7}: 12ms", "Elapsed");
            let _ = writeln!(metrics_raw, "{:>7}: 0", "Time");
        }
        metrics_raw.push_str("6 rows in set (0.01 sec)\n");
        let m_compact = format(&metrics_raw, 8192).expect("footer-like column names should parse");
        assert!(m_compact.contains("Elapsed=12ms"), "{m_compact}");
        assert!(m_compact.contains("Time=0"), "{m_compact}");
        assert_bijective(&metrics_raw, &m_compact);

        // 3. Misaligned multi-line `key: val` continuation repeated identically in EVERY row must
        //    fail closed (`None`) so Tier 1 never splits a text value into fake columns!
        let mut misaligned = String::new();
        for i in 1..=6 {
            let _ = writeln!(
                misaligned,
                "*************************** {i}. row ***************************"
            );
            let _ = writeln!(misaligned, "{:>10}: {i}", "id");
            let _ = writeln!(misaligned, "{:>10}: Request failed", "message");
            let _ = writeln!(misaligned, "note: retry later");
            let _ = writeln!(misaligned, "{:>10}: ok", "status");
        }
        misaligned.push_str("6 rows in set (0.00 sec)\n");
        assert!(
            parse_table(&misaligned).is_none(),
            "misaligned multi-line key: val continuation must fail closed"
        );
        assert!(format(&misaligned, 8192).is_none());
    }
}
