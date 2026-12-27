//! Totals for `cargo test` output: each test binary's `test result:` line, paired
//! with the `Running` or `Doc-tests` line that named the binary, and every other
//! line of both streams accounted for, so a report can stand in for the whole
//! output.
//!
//! Cargo prints a `Running` line on stderr, then the binary prints `running N
//! tests`, its tests and one `test result:` line on stdout. The k-th result
//! belongs to the k-th `Running` line, also when the two streams were archived
//! apart. The totals are given only when they check out: as many names as
//! blocks, each block with one result whose counts add up to its `running N
//! tests`. Captured test output can hold lines that look like these, so any
//! mismatch leaves the ordinary test report.
use std::collections::{BTreeMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::summary::short;
use justless_core::text::Stream;
use justless_core::view_util::{
    LineRange, OtherLines, StreamRangeTag, is_zero, rustc_lint, short_slice, strip_ansi_cow,
};

static RUNNING: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^running (\d+) tests?$").expect("running pattern"));
/// `cargo test -q` prints one character per test, and a count on long lines.
static QUIET: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[.FEi]+(?: \d+/\d+)?$").expect("quiet pattern"));
static DOC_TESTS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^ +Doc-tests (\S+)\s*$").expect("doc-tests pattern"));

static RUST_DIAG_HEADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(error|warning)(?:\[([A-Za-z0-9_:-]+)\])?: (.+)$")
        .expect("rust diagnostic header pattern")
});
static CARGO_WARN_SUMMARY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^warning: `[^`]+` \([^)]+\) generated \d+ warnings?(?: \(.+\))?$")
        .expect("cargo warning summary pattern")
});
static RUST_ARROW: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*(?:-->|:::|╭▸|┌─)\s*(.+?):(\d+)(?::(\d+))?\s*$").expect("rust arrow pattern")
});
static RUST_LINT_ATTR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"#\[(?:warn|deny|forbid|allow|expect)\(([A-Za-z0-9_:]+)\)\]|`-[DWF] ([A-Za-z0-9_:-]+)` implied by|index\.html#([a-z0-9_]+)",
    )
    .expect("rust lint attribute pattern")
});
static RUST_SNIPPET: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*(?:\d*\s*\||\d+\s*[+~-]\s|\.\.\.\s*$)").expect("rust snippet pattern")
});
static QUOTED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"`[^`]*`|'[^']*'|"[^"]*""#).expect("quoted pattern"));

/// Ephemeral TempDir paths normalized ONLY inside root-cause grouping keys.
static EPHEMERAL_PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?:",
        r"(?:/private)?/var/folders/[^/\s\x22'`,;)}\]:]+/[^/\s\x22'`,;)}\]:]+/T/(?:[^/\s\x22'`,;)}\]:]+/)*?\.?tmp[A-Za-z0-9_-]+",
        r"|(?:/private)?/var/folders/[^/\s\x22'`,;)}\]:]+/[^/\s\x22'`,;)}\]:]+/T/\.?[A-Za-z0-9_-]+(?:\.[A-Za-z0-9_-]+)*",
        r"|/(?:var/)?tmp/(?:[^/\s\x22'`,;)}\]:]+/)*?\.tmp[A-Za-z0-9_-]+",
        r"|/(?:var/)?tmp/(?:[^/\s\x22'`,;)}\]:]+/)*?(?:[A-Za-z0-9_-]+[-_])?tmp[A-Za-z0-9_-]+",
        r"|[A-Za-z]:\\Users\\[^\\\s\x22'`,;)}\]:]+\\AppData\\Local\\Temp\\(?:[^\\\s\x22'`,;)}\]:]+\\)*?\.?tmp[A-Za-z0-9_-]+",
        r")",
    ))
    .expect("ephemeral path pattern")
});
/// Hex pointer addresses normalized ONLY inside root-cause grouping keys.
static HEX_ADDR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b0x[0-9a-f]{8,}\b").expect("hex address pattern"));
static THREAD_PANIC_PREFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^thread '[^']*'(?: \(\d+\))? panicked at ").expect("thread panic prefix")
});
/// Rust source location (`path/to/file.rs:line` or `path/to/file.rs:line:col`).
static RUST_LOC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:^|[\s,'(\x22])(?:\./)?([^\s,'()\x22]+?\.rs:\d+(?::\d+)?)")
        .expect("rust location pattern")
});

const KEPT_DIAGNOSTICS: usize = 8;
/// Binaries that ran no test, named in one line when few; more collapse to a range line.
const NAMED_IDLE: usize = 4;
/// Locations shown inline per grouped compiler warning before `+N more`.
const SHOWN_WARNING_LOCS: usize = 4;
/// Bytes of compiler-error lines a stream's notes keep, more than any default
/// preview shows. Past them, lines and whole errors are counted with their ranges,
/// so a build with thousands of errors keeps a small run record while `log` still
/// replays every line. Cargo's and rustc's closing summaries are always kept.
const NOTED_ERROR_BYTES: usize = 64 << 10;
/// Maximum panic/assertion lines collected after `panicked at ...:`.
const MAX_PANIC_LINES: usize = 5;
/// Maximum changed diff lines retained for `pretty_assertions` / `insta` / multi-line `assert_eq!`.
const MAX_DIFF_LINES: usize = 8;
/// Maximum lines buffered per side (`left:` / `right:`) of a multi-line `assert_eq!` panic.
const MAX_ASSERT_SIDE_LINES: usize = 64;
/// Per-section line caps for verbatim `proptest` counterexample blocks so verbose
/// failure messages never crowd out `minimal failing input:` or rejection stats.
const MAX_PROPTEST_HEADER_LINES: usize = 6;
const MAX_PROPTEST_INPUT_LINES: usize = 8;
const MAX_PROPTEST_STAT_LINES: usize = 8;
/// Maximum UTF-8 bytes preserved per `proptest` counterexample line.
const MAX_PROPTEST_LINE_BYTES: usize = 512;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Totals {
    pub binaries: Vec<Binary>,
    /// Cargo's status lines, grouped warnings, verbatim errors, and any other lines per stream.
    pub notes: Vec<String>,
    /// Whether the notes show every other line of stderr, so the report stands
    /// in for stderr too. Otherwise stderr keeps its own preview, which shows
    /// a compiler warning's location lines, and has no notes.
    #[serde(default)]
    pub stderr: bool,
    /// `cargo nextest run` `Summary [...]` line when this run was a nextest run,
    /// or an empty sentinel when `cargo test` owns normalized failure grouping.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nextest_summary: Option<String>,
    /// Rendered `cargo nextest run` failure/timeout lines with stream pointers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nextest_failures: Vec<String>,
    /// Root-cause grouped failure blocks when normalization collapses failures.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    grouped_failures: Vec<String>,
    /// Total failing tests represented by `grouped_failures` for `cargo test`.
    #[serde(default, skip_serializing_if = "is_zero")]
    failure_count: usize,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Binary {
    /// `tests/cli.rs`, `unittests src/main.rs` or `doc-tests NAME`.
    pub name: String,
    pub passed: usize,
    pub failed: usize,
    pub ignored: usize,
    pub measured: usize,
    pub filtered: usize,
    /// The `running N tests` line and the `test result:` line.
    pub first: usize,
    pub last: usize,
}

impl Binary {
    fn ran(&self) -> usize {
        self.passed + self.failed + self.ignored + self.measured
    }
}

struct Block {
    declared: usize,
    first: usize,
    result: Option<Binary>,
}

fn observe_other(other: &mut OtherLines, line: &str, n: usize) {
    // A warning or error and the `-->` line that locates it, not the `= note:`
    // and source lines that quote a lint's name.
    let trimmed = line.trim_end().trim_start();
    let diagnostic = trimmed.starts_with("--> ")
        || justless_shell::filters::diagnostic(line) && !trimmed.starts_with(['=', '|']);
    other.record(line, n, diagnostic, KEPT_DIAGNOSTICS);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DiagKind {
    Warning,
    Error,
}

struct PendingDiag {
    kind: DiagKind,
    rule: Option<String>,
    message: String,
    location: Option<String>,
    first: usize,
    last: usize,
    saw_blank: bool,
    /// Verbatim lines retained for `error:` / `error[E...]:` blocks.
    lines: Vec<String>,
    /// Lines of an error block past [`NOTED_ERROR_BYTES`], counted but not kept,
    /// and the first of them.
    omitted_lines: usize,
    omitted_first: usize,
    /// A line that closes a build or test run, such as `error: aborting due to 3
    /// previous errors`: kept whole, but not an error of its own.
    closing: bool,
}

struct CompilerWarning {
    rule: Option<String>,
    message: String,
    location: Option<String>,
    first: usize,
    last: usize,
}

struct CompilerError {
    first: usize,
    last: usize,
    /// The error's lines, empty for an error past [`NOTED_ERROR_BYTES`].
    lines: Vec<String>,
    omitted_lines: usize,
    omitted_first: usize,
    /// See [`PendingDiag::closing`].
    closing: bool,
}

/// Whether an `error:` message closes a build or a test run and states its totals,
/// as rustc's `aborting due to 3 previous errors`, Cargo's `could not compile …`,
/// `test failed, to rerun pass …` and `2 targets failed:` do.
fn closes_run(message: &str) -> bool {
    static TARGETS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^\d+ targets? failed:?$").expect("failed targets pattern"));
    message.starts_with("aborting due to")
        || message.starts_with("could not compile")
        || message.contains("failed, to rerun pass")
        || TARGETS.is_match(message)
}

/// Streaming parser for rustc/Cargo `warning:` and `error:` / `error[E...]:` blocks.
#[derive(Default)]
struct CompilerDiag {
    pending: Option<PendingDiag>,
    warnings: Vec<CompilerWarning>,
    errors: Vec<CompilerError>,
    warning_span: LineRange,
    error_span: LineRange,
    /// Bytes of error lines kept so far, against [`NOTED_ERROR_BYTES`].
    noted_bytes: usize,
}

impl CompilerDiag {
    fn observe_blank(&mut self) {
        if let Some(pending) = &mut self.pending {
            pending.saw_blank = true;
        }
    }

    fn close(&mut self) {
        let Some(pending) = self.pending.take() else {
            return;
        };
        match pending.kind {
            DiagKind::Warning => {
                self.warning_span.extend(pending.first, pending.last);
                self.warnings.push(CompilerWarning {
                    rule: pending.rule,
                    message: pending.message,
                    location: pending.location,
                    first: pending.first,
                    last: pending.last,
                });
            }
            DiagKind::Error => {
                self.error_span.extend(pending.first, pending.last);
                self.errors.push(CompilerError {
                    first: pending.first,
                    last: pending.last,
                    lines: pending.lines,
                    omitted_lines: pending.omitted_lines,
                    omitted_first: pending.omitted_first,
                    closing: pending.closing,
                });
            }
        }
    }

    /// Consume `line` if it belongs to a rustc warning/error block or Cargo warning summary.
    fn observe(&mut self, line: &str, n: usize) -> bool {
        if CARGO_WARN_SUMMARY.is_match(line) {
            self.close();
            self.warning_span.extend(n, n);
            return true;
        }
        if let Some(cap) = RUST_DIAG_HEADER.captures(line) {
            self.close();
            let kind = if &cap[1] == "error" {
                DiagKind::Error
            } else {
                DiagKind::Warning
            };
            let rule = cap.get(2).map(|m| m.as_str().to_owned());
            let message = short(cap[3].trim(), 240);
            // `error: aborting due to N previous errors`, `error: could not compile …`
            // and `error: test failed, to rerun pass …` close a build or a test run
            // and give its totals, so they are always kept and never counted.
            let closing = closes_run(&cap[3]);
            let lines =
                if kind == DiagKind::Error && (closing || self.noted_bytes < NOTED_ERROR_BYTES) {
                    self.noted_bytes += line.len() + 1;
                    vec![line.trim_end().to_owned()]
                } else {
                    Vec::new()
                };
            self.pending = Some(PendingDiag {
                kind,
                rule,
                message,
                location: None,
                first: n,
                last: n,
                saw_blank: false,
                lines,
                omitted_lines: 0,
                omitted_first: 0,
                closing,
            });
            return true;
        }
        if let Some(pending) = &mut self.pending {
            if is_diag_continuation(line, pending.saw_blank) {
                pending.last = n;
                pending.saw_blank = false;
                if pending.kind == DiagKind::Error {
                    if !pending.lines.is_empty() && self.noted_bytes < NOTED_ERROR_BYTES {
                        self.noted_bytes += line.len() + 1;
                        pending.lines.push(line.trim_end().to_owned());
                    } else {
                        if pending.omitted_lines == 0 {
                            pending.omitted_first = n;
                        }
                        pending.omitted_lines += 1;
                    }
                } else {
                    if pending.location.is_none()
                        && let Some(cap) = RUST_ARROW.captures(line)
                    {
                        pending.location = Some(format!("{}:{}", &cap[1], &cap[2]));
                    }
                    if pending.rule.is_none()
                        && !RUST_SNIPPET.is_match(line)
                        && let Some(rule) = lint_attribute(line)
                    {
                        pending.rule = Some(rule);
                    }
                }
                return true;
            }
            self.close();
        }
        false
    }

    fn has_grouped_warnings(&self) -> bool {
        self.warnings.len() >= 2
    }

    fn push_notes(&self, stream: Stream, notes: &mut Vec<String>) {
        let name = stream.name();
        if !self.errors.is_empty() {
            let range = StreamRangeTag(name, self.error_span.first, self.error_span.last);
            let errors = self.errors.iter().filter(|err| !err.closing).count();
            if errors > 0 {
                notes.push(format!("{name}: {errors} error(s) {range}"));
            } else {
                notes.push(format!(
                    "{name}: {} closing line(s) {range}",
                    self.errors.len()
                ));
            }
            let multiple = self.errors.len() > 1;
            let mut index = 0;
            while let Some(err) = self.errors.get(index) {
                if err.lines.is_empty() {
                    // Errors past the budget, counted with their range as one line.
                    let end = self.errors[index..]
                        .iter()
                        .position(|err| !err.lines.is_empty())
                        .map_or(self.errors.len(), |offset| index + offset);
                    let run = &self.errors[index..end];
                    notes.push(format!(
                        "  +{} more error(s) {}",
                        run.len(),
                        StreamRangeTag(name, run[0].first, run[run.len() - 1].last)
                    ));
                    index = end;
                    continue;
                }
                if multiple {
                    notes.push(format!("  {}", StreamRangeTag(name, err.first, err.last)));
                }
                for line in &err.lines {
                    notes.push(format!("  {line}"));
                }
                if err.omitted_lines > 0 {
                    notes.push(format!(
                        "  … {} more line(s) {}",
                        err.omitted_lines,
                        StreamRangeTag(name, err.omitted_first, err.last)
                    ));
                }
                index += 1;
            }
        }
        if !self.warnings.is_empty() {
            let mut learned: BTreeMap<String, String> = BTreeMap::new();
            for warning in &self.warnings {
                if let Some(rule) = &warning.rule {
                    learned
                        .entry(normalize_warning_msg(&warning.message))
                        .or_insert_with(|| rule.clone());
                }
            }
            let mut groups: BTreeMap<String, Vec<&CompilerWarning>> = BTreeMap::new();
            for warning in &self.warnings {
                let normalized = normalize_warning_msg(&warning.message);
                let key = warning
                    .rule
                    .clone()
                    .or_else(|| learned.get(&normalized).cloned())
                    .or_else(|| rustc_lint(&warning.message, true).map(str::to_owned))
                    .unwrap_or(normalized);
                groups.entry(key).or_default().push(warning);
            }
            let mut ordered: Vec<(String, Vec<&CompilerWarning>)> = groups.into_iter().collect();
            ordered.sort_by(|(ak, av), (bk, bv)| bv.len().cmp(&av.len()).then(ak.cmp(bk)));
            notes.push(format!(
                "{name}: {} compiler warning(s) in {} group(s) {}",
                self.warnings.len(),
                ordered.len(),
                StreamRangeTag(name, self.warning_span.first, self.warning_span.last)
            ));
            for (key, items) in ordered {
                let first = items.iter().map(|w| w.first).min().unwrap_or(0);
                let last = items.iter().map(|w| w.last).max().unwrap_or(0);
                let locs: Vec<&str> = items.iter().filter_map(|w| w.location.as_deref()).collect();
                let range = StreamRangeTag(name, first, last);
                if locs.is_empty() {
                    notes.push(format!("  warning {key} ×{} {range}", items.len()));
                } else {
                    let mut loc_list = locs[..locs.len().min(SHOWN_WARNING_LOCS)].join(", ");
                    if locs.len() > SHOWN_WARNING_LOCS {
                        loc_list.push_str(&format!(" (+{} more)", locs.len() - SHOWN_WARNING_LOCS));
                    }
                    notes.push(format!(
                        "  warning {key} ×{}: {loc_list} {range}",
                        items.len()
                    ));
                }
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum DiffMode {
    #[default]
    None,
    PrettyAssertions,
    Insta,
    AssertLeft,
    AssertRight,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DiffAction {
    NotDiff,
    Consumed { extend_last: bool },
}

#[derive(Default)]
struct PanicDiff {
    mode: DiffMode,
    /// Structured diff lines from `pretty_assertions` or `insta`.
    lines: Vec<String>,
    saw_change: bool,
    /// Lines captured under `left:` (first line starts with `left:`).
    left_lines: Vec<String>,
    /// Lines captured under `right:` (first line starts with `right:`).
    right_lines: Vec<String>,
    /// First line of a diff printed before `thread '...' panicked at` (e.g. `insta` tables).
    pre_panic_first: Option<usize>,
    saw_blank: bool,
}

impl PanicDiff {
    fn reset(&mut self) {
        *self = Self::default();
    }

    fn observe_blank(&mut self) {
        self.saw_blank = true;
    }

    /// Capture diff tables printed right before `panicked at` (such as `insta`'s
    /// `Snapshot Summary:` / `│-` / `│+` block printed to stderr before panicking).
    fn observe_pre_panic(
        &mut self,
        raw_line: &str,
        trimmed: &str,
        n: usize,
        panic_loc: &mut Option<String>,
        has_workspace_loc: &mut bool,
    ) -> DiffAction {
        let active = matches!(self.mode, DiffMode::Insta | DiffMode::PrettyAssertions)
            || trimmed.starts_with("Snapshot Summary:")
            || trimmed.starts_with("Snapshot file:")
            || trimmed.starts_with("Diff < left / right >");
        if !active {
            return DiffAction::NotDiff;
        }
        let action = self.observe(raw_line, trimmed, panic_loc, has_workspace_loc);
        if matches!(action, DiffAction::Consumed { .. }) {
            self.pre_panic_first.get_or_insert(n);
        }
        action
    }

    fn is_rich_diff(&self) -> bool {
        !self.lines.is_empty() || self.left_lines.len() > 1 || self.right_lines.len() > 1
    }

    fn single_line_sides(&self) -> impl Iterator<Item = &str> {
        let single = !self.is_rich_diff();
        single
            .then(|| {
                self.left_lines
                    .first()
                    .map(String::as_str)
                    .into_iter()
                    .chain(self.right_lines.first().map(String::as_str))
            })
            .into_iter()
            .flatten()
    }

    fn render_diff_lines(&self) -> Vec<String> {
        if !self.lines.is_empty() {
            return self.lines.clone();
        }
        if self.left_lines.len() <= 1 && self.right_lines.len() <= 1 {
            return Vec::new();
        }
        let total = self.left_lines.len() + self.right_lines.len();
        if total <= MAX_DIFF_LINES {
            let mut out = Vec::with_capacity(total);
            out.extend(self.left_lines.iter().cloned());
            out.extend(self.right_lines.iter().cloned());
            return out;
        }
        // Large pretty-printed `left:` / `right:` struct: pin the opening lines and the
        // first lines where the two sides actually diverge so identical fields don't hide the diff.
        let mut diverge = 1usize;
        while diverge < self.left_lines.len()
            && diverge < self.right_lines.len()
            && self.left_lines[diverge] == self.right_lines[diverge]
        {
            diverge += 1;
        }
        let mut out = Vec::with_capacity(MAX_DIFF_LINES);
        if let Some(first) = self.left_lines.first() {
            out.push(first.clone());
        }
        if diverge > 1 && diverge < self.left_lines.len() {
            out.push("  …".to_owned());
        }
        let left_start = diverge.min(self.left_lines.len());
        for line in self.left_lines[left_start..].iter().take(3) {
            out.push(line.clone());
        }
        if let Some(first) = self.right_lines.first() {
            out.push(first.clone());
        }
        if diverge > 1 && diverge < self.right_lines.len() {
            out.push("  …".to_owned());
        }
        let right_start = diverge.min(self.right_lines.len());
        for line in self.right_lines[right_start..].iter().take(3) {
            out.push(line.clone());
        }
        out
    }

    fn observe(
        &mut self,
        raw_line: &str,
        trimmed: &str,
        panic_loc: &mut Option<String>,
        has_workspace_loc: &mut bool,
    ) -> DiffAction {
        if let Some(loc) = extract_rust_location(trimmed) {
            record_rust_loc(panic_loc, has_workspace_loc, loc);
        }
        match self.mode {
            DiffMode::PrettyAssertions => {
                if raw_line.starts_with('<') || raw_line.starts_with('>') {
                    self.saw_blank = false;
                    self.saw_change = true;
                    if self.lines.len() < MAX_DIFF_LINES {
                        self.lines.push(short(raw_line.trim_end(), 200));
                    }
                    return DiffAction::Consumed { extend_last: true };
                }
                if self.saw_blank && !raw_line.starts_with([' ', '\t']) {
                    self.mode = DiffMode::None;
                    self.saw_blank = false;
                    return DiffAction::NotDiff;
                }
                self.saw_blank = false;
                return DiffAction::Consumed {
                    extend_last: !self.saw_change,
                };
            }
            DiffMode::Insta => {
                self.saw_blank = false;
                if is_insta_border(trimmed) || is_insta_noise(trimmed) {
                    return DiffAction::Consumed { extend_last: false };
                }
                if trimmed.starts_with("Snapshot file:") {
                    if self.lines.len() < MAX_DIFF_LINES
                        && !self.lines.iter().any(|l| l.starts_with("Snapshot file:"))
                    {
                        self.lines.push(short(trimmed, 200));
                    }
                    return DiffAction::Consumed { extend_last: true };
                }
                if let Some(src) = trimmed.strip_prefix("Source:") {
                    if let Some(loc) = extract_rust_location(src) {
                        record_rust_loc(panic_loc, has_workspace_loc, loc);
                    }
                    return DiffAction::Consumed { extend_last: false };
                }
                if let Some(diff_line) = format_insta_diff_line(trimmed) {
                    self.saw_change = true;
                    if self.lines.len() < MAX_DIFF_LINES {
                        self.lines.push(short(&diff_line, 200));
                    }
                    return DiffAction::Consumed { extend_last: true };
                }
                if trimmed.contains('│')
                    || trimmed.starts_with("Snapshot:")
                    || trimmed.starts_with("Expression:")
                {
                    return DiffAction::Consumed { extend_last: false };
                }
                self.mode = DiffMode::None;
                return DiffAction::NotDiff;
            }
            DiffMode::AssertLeft => {
                if is_proptest_marker(trimmed) {
                    self.mode = DiffMode::None;
                    return DiffAction::NotDiff;
                }
                if trimmed.starts_with("right:") {
                    self.mode = DiffMode::AssertRight;
                    self.saw_blank = false;
                    self.right_lines.push(short(trimmed, 200));
                    return DiffAction::Consumed { extend_last: true };
                }
                if !self.saw_blank || raw_line.starts_with([' ', '\t', '}', ']', ')']) {
                    self.saw_blank = false;
                    if self.left_lines.len() < MAX_ASSERT_SIDE_LINES {
                        self.left_lines.push(short(raw_line.trim_end(), 200));
                    }
                    return DiffAction::Consumed { extend_last: true };
                }
                self.mode = DiffMode::None;
            }
            DiffMode::AssertRight => {
                if is_proptest_marker(trimmed) {
                    self.mode = DiffMode::None;
                    return DiffAction::NotDiff;
                }
                if !self.saw_blank || raw_line.starts_with([' ', '\t', '}', ']', ')']) {
                    self.saw_blank = false;
                    if self.right_lines.len() < MAX_ASSERT_SIDE_LINES {
                        self.right_lines.push(short(raw_line.trim_end(), 200));
                    }
                    return DiffAction::Consumed { extend_last: true };
                }
                self.mode = DiffMode::None;
            }
            DiffMode::None => {}
        }

        // Start a recognized diff block after `panicked at ...:`.
        if trimmed.starts_with("Diff < left / right >") {
            self.mode = DiffMode::PrettyAssertions;
            self.saw_blank = false;
            self.lines.push(short(trimmed, 200));
            return DiffAction::Consumed { extend_last: true };
        }
        if trimmed.starts_with("snapshot assertion for ") {
            self.mode = DiffMode::Insta;
            self.saw_blank = false;
            return DiffAction::NotDiff;
        }
        if trimmed.starts_with("Snapshot Summary:") || trimmed.starts_with("Snapshot file:") {
            self.mode = DiffMode::Insta;
            self.saw_blank = false;
            if trimmed.starts_with("Snapshot file:") && self.lines.len() < MAX_DIFF_LINES {
                self.lines.push(short(trimmed, 200));
                return DiffAction::Consumed { extend_last: true };
            }
            return DiffAction::Consumed { extend_last: false };
        }
        if trimmed.starts_with("left:") {
            self.mode = DiffMode::AssertLeft;
            self.saw_blank = false;
            self.left_lines.push(short(trimmed, 200));
            return DiffAction::Consumed { extend_last: true };
        }
        if trimmed.starts_with("right:") {
            self.mode = DiffMode::AssertRight;
            self.saw_blank = false;
            self.right_lines.push(short(trimmed, 200));
            return DiffAction::Consumed { extend_last: true };
        }
        DiffAction::NotDiff
    }
}

fn is_insta_border(trimmed: &str) -> bool {
    !trimmed.is_empty()
        && trimmed
            .chars()
            .all(|c| matches!(c, '━' | '─' | '┬' | '┴' | '═' | '┼' | ' '))
}

fn is_insta_noise(trimmed: &str) -> bool {
    matches!(
        trimmed,
        "Snapshot Summary:" | "Stored results:" | "-old snapshot" | "+new results"
    ) || trimmed.starts_with("To update snapshots run ")
        || trimmed.starts_with("Stopped on the first failure.")
}

fn format_insta_diff_line(trimmed: &str) -> Option<String> {
    if let Some((gutter, body)) = trimmed.split_once('│')
        && (body.starts_with('-') || body.starts_with('+'))
    {
        let line_no = gutter.split_whitespace().last().unwrap_or("");
        return if line_no.is_empty() {
            Some(format!("│{body}"))
        } else {
            Some(format!("{line_no} │{body}"))
        };
    }
    if ((trimmed.starts_with('-') && !trimmed.starts_with("---"))
        || (trimmed.starts_with('+') && !trimmed.starts_with("+++")))
        && trimmed.len() > 1
    {
        return Some(trimmed.to_owned());
    }
    None
}

fn is_proptest_stat(trimmed: &str) -> bool {
    trimmed.starts_with("successes:")
        || trimmed.starts_with("local rejects:")
        || trimmed.starts_with("global rejects:")
}

fn is_proptest_marker(trimmed: &str) -> bool {
    trimmed.starts_with("minimal failing input:") || is_proptest_stat(trimmed)
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum ProptestStage {
    #[default]
    Inactive,
    Header,
    MinimalInput,
    Stats,
}

#[derive(Default)]
struct ProptestBlock {
    stage: ProptestStage,
    saw_blank: bool,
    header_lines: Vec<String>,
    input_lines: Vec<String>,
    stat_lines: Vec<String>,
}

impl ProptestBlock {
    fn reset(&mut self) {
        *self = Self::default();
    }

    fn stop(&mut self) {
        self.stage = ProptestStage::Inactive;
        self.saw_blank = false;
    }

    fn observe_blank(&mut self) {
        if self.stage != ProptestStage::Inactive {
            self.saw_blank = true;
        }
    }

    fn is_empty(&self) -> bool {
        self.header_lines.is_empty() && self.input_lines.is_empty() && self.stat_lines.is_empty()
    }

    fn render_lines(&self) -> Vec<String> {
        let mut out = Vec::with_capacity(
            self.header_lines.len() + self.input_lines.len() + self.stat_lines.len(),
        );
        out.extend(self.header_lines.iter().cloned());
        out.extend(self.input_lines.iter().cloned());
        out.extend(self.stat_lines.iter().cloned());
        out
    }

    /// Capture `proptest` counterexample blocks (`Test failed:`, `Test aborted:`,
    /// `minimal failing input:`, `successes:`, `local rejects:`, `global rejects:`,
    /// and their indented detail/reject-reason lines) verbatim in source order.
    fn observe(
        &mut self,
        raw_line: &str,
        trimmed: &str,
        panic_loc: &mut Option<String>,
        has_workspace_loc: &mut bool,
    ) -> bool {
        if self.stage == ProptestStage::Inactive {
            if trimmed.starts_with("Test failed:") || trimmed.starts_with("Test aborted:") {
                if let Some(loc) = extract_rust_location(trimmed) {
                    record_rust_loc(panic_loc, has_workspace_loc, loc);
                }
                self.stage = ProptestStage::Header;
                self.saw_blank = false;
                self.header_lines
                    .push(short(trimmed, MAX_PROPTEST_LINE_BYTES));
                return true;
            }
            if trimmed.starts_with("minimal failing input:") {
                if let Some(loc) = extract_rust_location(trimmed) {
                    record_rust_loc(panic_loc, has_workspace_loc, loc);
                }
                self.stage = ProptestStage::MinimalInput;
                self.saw_blank = false;
                self.input_lines
                    .push(short(trimmed, MAX_PROPTEST_LINE_BYTES));
                return true;
            }
            return false;
        }

        if let Some(loc) = extract_rust_location(trimmed) {
            record_rust_loc(panic_loc, has_workspace_loc, loc);
        }

        if trimmed.starts_with("minimal failing input:") {
            self.stage = ProptestStage::MinimalInput;
            self.saw_blank = false;
            if self.input_lines.len() < MAX_PROPTEST_INPUT_LINES {
                self.input_lines
                    .push(short(trimmed, MAX_PROPTEST_LINE_BYTES));
            }
            return true;
        }

        if is_proptest_stat(trimmed) {
            self.stage = ProptestStage::Stats;
            self.saw_blank = false;
            if self.stat_lines.len() < MAX_PROPTEST_STAT_LINES {
                self.stat_lines
                    .push(short(trimmed, MAX_PROPTEST_LINE_BYTES));
            }
            return true;
        }

        match self.stage {
            ProptestStage::Inactive => false,
            ProptestStage::Header => {
                if self.saw_blank && !raw_line.starts_with([' ', '\t']) {
                    self.stage = ProptestStage::Inactive;
                    return false;
                }
                self.saw_blank = false;
                if self.header_lines.len() < MAX_PROPTEST_HEADER_LINES {
                    let formatted = if raw_line.starts_with('\t') {
                        format!("  {trimmed}")
                    } else {
                        raw_line.trim_end().to_owned()
                    };
                    self.header_lines
                        .push(short(&formatted, MAX_PROPTEST_LINE_BYTES));
                }
                true
            }
            ProptestStage::MinimalInput => {
                if self.saw_blank && !raw_line.starts_with([' ', '\t', '}', ']', ')']) {
                    self.stage = ProptestStage::Inactive;
                    return false;
                }
                if !raw_line.starts_with([' ', '\t', '}', ']', ')']) {
                    self.stage = ProptestStage::Inactive;
                    return false;
                }
                self.saw_blank = false;
                if self.input_lines.len() < MAX_PROPTEST_INPUT_LINES {
                    let formatted = if raw_line.starts_with('\t') {
                        format!("  {trimmed}")
                    } else {
                        raw_line.trim_end().to_owned()
                    };
                    self.input_lines
                        .push(short(&formatted, MAX_PROPTEST_LINE_BYTES));
                }
                true
            }
            ProptestStage::Stats => {
                if self.saw_blank || !raw_line.starts_with([' ', '\t']) {
                    self.stage = ProptestStage::Inactive;
                    return false;
                }
                self.saw_blank = false;
                if self.stat_lines.len() < MAX_PROPTEST_STAT_LINES {
                    self.stat_lines
                        .push(short(&format!("  {trimmed}"), MAX_PROPTEST_LINE_BYTES));
                }
                true
            }
        }
    }
}

struct CargoFailure {
    block: usize,
    name: String,
    stream: Stream,
    first: usize,
    last: usize,
    detail_lines: Vec<String>,
    diff: PanicDiff,
    proptest: ProptestBlock,
    panic_loc: Option<String>,
    has_workspace_loc: bool,
    in_backtrace: bool,
    saw_panic: bool,
    rich_detail: bool,
}

impl CargoFailure {
    fn has_rich_detail(&self) -> bool {
        self.rich_detail || self.diff.is_rich_diff() || !self.proptest.is_empty()
    }

    fn detail(&self) -> String {
        let mut parts: Vec<&str> = self.detail_lines.iter().map(String::as_str).collect();
        parts.extend(self.diff.single_line_sides());
        let mut joined = parts.join(" ");
        if let Some(loc) = &self.panic_loc
            && !joined.contains(loc.as_str())
        {
            if !joined.is_empty() {
                joined.push_str(" (at ");
                joined.push_str(loc);
                joined.push(')');
            } else {
                joined.push_str(loc);
            }
        }
        short_preserving_loc(&joined, 440, self.panic_loc.as_deref())
    }

    fn append_diff(&self, block: &mut String) {
        for line in self.diff.render_diff_lines() {
            block.push_str("\n  ");
            block.push_str(&line);
        }
        for line in self.proptest.render_lines() {
            block.push_str("\n  ");
            block.push_str(&line);
        }
    }

    fn normalized_key(&self) -> String {
        let mut detail = self.detail();
        for line in self.diff.render_diff_lines() {
            detail.push('\n');
            detail.push_str(&line);
        }
        for line in self.proptest.render_lines() {
            detail.push('\n');
            detail.push_str(&line);
        }
        if detail.is_empty() {
            String::new()
        } else {
            normalize_root_cause(&detail)
        }
    }
}

struct NextestFailure {
    kind: String,
    name: String,
    stream: Stream,
    first: usize,
    last: usize,
    excerpt: Vec<String>,
    diff: PanicDiff,
    proptest: ProptestBlock,
    panic_loc: Option<String>,
    has_workspace_loc: bool,
    in_backtrace: bool,
    saw_panic: bool,
    stopped: bool,
}

impl NextestFailure {
    fn append_excerpt(&self, block: &mut String) {
        let mut has_loc = false;
        for line in &self.excerpt {
            if let Some(loc) = &self.panic_loc
                && line.contains(loc.as_str())
            {
                has_loc = true;
            }
            block.push_str("\n  ");
            block.push_str(line);
        }
        for line in self.diff.single_line_sides() {
            if let Some(loc) = &self.panic_loc
                && line.contains(loc.as_str())
            {
                has_loc = true;
            }
            block.push_str("\n  ");
            block.push_str(line);
        }
        for line in self.diff.render_diff_lines() {
            if let Some(loc) = &self.panic_loc
                && line.contains(loc.as_str())
            {
                has_loc = true;
            }
            block.push_str("\n  ");
            block.push_str(&line);
        }
        for line in self.proptest.render_lines() {
            if let Some(loc) = &self.panic_loc
                && line.contains(loc.as_str())
            {
                has_loc = true;
            }
            block.push_str("\n  ");
            block.push_str(&line);
        }
        if let Some(loc) = &self.panic_loc
            && !has_loc
        {
            block.push_str("\n  at ");
            block.push_str(loc);
        }
    }

    fn render_single(&self) -> String {
        let range = StreamRangeTag(self.stream.name(), self.first, self.last);
        let mut block = format!("{} {} {range}", self.kind, self.name);
        self.append_excerpt(&mut block);
        block
    }

    fn normalized_key(&self) -> String {
        let diff_lines = self.diff.render_diff_lines();
        let proptest_lines = self.proptest.render_lines();
        if self.excerpt.is_empty()
            && self.panic_loc.is_none()
            && diff_lines.is_empty()
            && proptest_lines.is_empty()
            && self.diff.left_lines.is_empty()
            && self.diff.right_lines.is_empty()
        {
            return String::new();
        }
        let mut parts: Vec<String> = self
            .excerpt
            .iter()
            .enumerate()
            .map(|(idx, line)| {
                if idx == 0 {
                    THREAD_PANIC_PREFIX
                        .replace(line, "panicked at ")
                        .into_owned()
                } else {
                    line.clone()
                }
            })
            .collect();
        parts.extend(self.diff.single_line_sides().map(str::to_owned));
        parts.extend(diff_lines);
        parts.extend(proptest_lines);
        let mut joined = parts.join("\n");
        if let Some(loc) = &self.panic_loc
            && !joined.contains(loc.as_str())
        {
            if !joined.is_empty() {
                joined.push('\n');
            }
            joined.push_str("at ");
            joined.push_str(loc);
        }
        format!("{}\n{}", self.kind, normalize_root_cause(&joined))
    }
}

#[derive(Default)]
struct Nextest {
    enabled: bool,
    summary: Option<String>,
    progress: [LineRange; 2],
    failures: Vec<NextestFailure>,
    in_output: bool,
    output_is_stdout: bool,
    current: Option<(usize, Stream)>,
    /// Tests with a `PASS` line, whose output `--success-output` may show.
    passed: HashSet<String>,
    /// Whether the open output section is a passing test's.
    passing_output: bool,
}

#[derive(Default)]
pub struct Scan {
    /// Each binary's name and, for `unittests src/lib.rs`, its crate.
    names: Vec<(String, Option<String>)>,
    blocks: Vec<Block>,
    broken: bool,
    /// Inside a block's `failures:` or `successes:` section, which holds captured
    /// test output, until the block's result.
    section: bool,
    in_failures: bool,
    cargo_failures: Vec<CargoFailure>,
    current_failure: Option<usize>,
    panic_lines: usize,
    status: [LineRange; 2],
    other: [OtherLines; 2],
    other_non_diag: [OtherLines; 2],
    diag: [CompilerDiag; 2],
    nextest: Nextest,
}

impl Scan {
    /// Scanner for `cargo nextest run`, which writes `PASS`/`FAIL`/`Summary` to stderr.
    pub fn nextest() -> Self {
        Self {
            nextest: Nextest {
                enabled: true,
                ..Nextest::default()
            },
            ..Self::default()
        }
    }

    fn observe_other_or_diag(&mut self, line: &str, n: usize, stream: Stream) {
        let index = stream as usize;
        observe_other(&mut self.other[index], line, n);
        if !self.diag[index].observe(line, n) {
            observe_other(&mut self.other_non_diag[index], line, n);
        }
    }

    fn observe_failure_line(&mut self, line: &str, n: usize, stream: Stream) {
        if !self.in_failures {
            return;
        }
        let trimmed = line.trim();
        if trimmed == "failures:" {
            self.current_failure = None;
            self.panic_lines = 0;
            return;
        }
        if let Some(name) = trimmed
            .strip_prefix("---- ")
            .and_then(|s| {
                s.strip_suffix(" stdout ----")
                    .or_else(|| s.strip_suffix(" stderr ----"))
            })
            .filter(|s| !s.is_empty())
        {
            let block = self.blocks.len().saturating_sub(1);
            let name_short = short(name, 240);
            let pos = self
                .cargo_failures
                .iter()
                .rposition(|f| {
                    f.block == block
                        && (f.name == name_short
                            || f.name.strip_suffix(" - compile") == Some(name_short.as_str()))
                })
                .unwrap_or_else(|| {
                    self.cargo_failures.push(CargoFailure {
                        block,
                        name: name_short,
                        stream,
                        first: n,
                        last: n,
                        detail_lines: Vec::new(),
                        diff: PanicDiff::default(),
                        proptest: ProptestBlock::default(),
                        panic_loc: None,
                        has_workspace_loc: false,
                        in_backtrace: false,
                        saw_panic: false,
                        rich_detail: false,
                    });
                    self.cargo_failures.len() - 1
                });
            self.current_failure = Some(pos);
            self.panic_lines = 0;
            return;
        }
        let Some(pos) = self.current_failure else {
            return;
        };
        let failure = &mut self.cargo_failures[pos];
        let is_doctest = failure.name.contains(" (line ");
        if let Some((_, location)) = trimmed.split_once(" panicked at ") {
            let keep_pre_diff =
                failure.diff.is_rich_diff() && failure.diff.pre_panic_first.is_some();
            failure.first = if keep_pre_diff {
                failure.diff.pre_panic_first.unwrap_or(n)
            } else {
                n
            };
            failure.last = n;
            failure.saw_panic = true;
            failure.in_backtrace = false;
            failure.detail_lines.clear();
            failure.proptest.reset();
            if keep_pre_diff {
                failure.diff.mode = DiffMode::None;
                failure.diff.pre_panic_first = None;
            } else {
                failure.diff.reset();
            }
            if is_doctest {
                failure.rich_detail = true;
            }
            let loc = extract_rust_location(location);
            if let Some(l) = loc {
                record_rust_loc(&mut failure.panic_loc, &mut failure.has_workspace_loc, l);
            }
            failure
                .detail_lines
                .push(short_preserving_loc(location, 200, loc));
            self.panic_lines = if location.ends_with(':')
                || (location.starts_with('\'') && !location.contains("', "))
            {
                MAX_PANIC_LINES
            } else {
                0
            };
            return;
        }
        if trimmed.starts_with("stack backtrace:") {
            self.panic_lines = 0;
            failure.diff.mode = DiffMode::None;
            failure.proptest.stop();
            failure.in_backtrace = true;
            return;
        }
        if failure.in_backtrace {
            // Scan `RUST_BACKTRACE=1` frames only to recover the first workspace `src/...:line:col`
            // location when the panic itself occurred in std/core/alloc.
            if !failure.has_workspace_loc
                && trimmed.starts_with("at ")
                && let Some(loc) = extract_rust_location(trimmed)
                && is_workspace_rust_loc(loc)
            {
                record_rust_loc(&mut failure.panic_loc, &mut failure.has_workspace_loc, loc);
            }
            return;
        }
        if failure.saw_panic {
            if trimmed.starts_with("note: run with ") || trimmed.starts_with("note:") {
                self.panic_lines = 0;
                failure.diff.mode = DiffMode::None;
                failure.proptest.stop();
                return;
            }
            if failure.proptest.observe(
                line,
                trimmed,
                &mut failure.panic_loc,
                &mut failure.has_workspace_loc,
            ) {
                self.panic_lines = 0;
                failure.last = n;
                return;
            }
            if let DiffAction::Consumed { extend_last } = failure.diff.observe(
                line,
                trimmed,
                &mut failure.panic_loc,
                &mut failure.has_workspace_loc,
            ) {
                self.panic_lines = 0;
                if extend_last {
                    failure.last = n;
                }
                return;
            }
            if self.panic_lines > 0 {
                let loc = extract_rust_location(trimmed);
                if let Some(l) = loc {
                    record_rust_loc(&mut failure.panic_loc, &mut failure.has_workspace_loc, l);
                }
                failure
                    .detail_lines
                    .push(short_preserving_loc(trimmed, 200, loc));
                failure.last = n;
                self.panic_lines -= 1;
            } else if trimmed.starts_with("assertion ") && n.saturating_sub(failure.last) <= 2 {
                failure.detail_lines.push(short(trimmed, 200));
                failure.last = n;
            }
            return;
        }
        if let DiffAction::Consumed { extend_last } = failure.diff.observe_pre_panic(
            line,
            trimmed,
            n,
            &mut failure.panic_loc,
            &mut failure.has_workspace_loc,
        ) {
            if extend_last {
                failure.last = n;
            }
            return;
        }
        if failure.detail_lines.len() < 3 {
            let is_compile_err = RUST_DIAG_HEADER.is_match(trimmed)
                && trimmed.starts_with("error")
                && !trimmed
                    .strip_prefix("error:")
                    .is_some_and(|rest| closes_run(rest.trim()));
            let is_doctest_outcome = trimmed
                .starts_with("Test executable succeeded, but it was expected to panic")
                || trimmed.starts_with("Test compiled successfully, but it was expected to fail");
            if trimmed.starts_with("Error: ")
                || trimmed.starts_with("note: test did not panic")
                || is_compile_err
                || is_doctest_outcome
            {
                if failure.detail_lines.is_empty() {
                    failure.first = n;
                }
                failure.last = n;
                if is_doctest || is_compile_err || is_doctest_outcome {
                    failure.rich_detail = true;
                }
                let loc = extract_rust_location(trimmed);
                if let Some(l) = loc {
                    record_rust_loc(&mut failure.panic_loc, &mut failure.has_workspace_loc, l);
                }
                failure
                    .detail_lines
                    .push(short_preserving_loc(trimmed, 200, loc));
            } else if !failure.detail_lines.is_empty()
                && let Some(cap) = RUST_ARROW.captures(trimmed)
            {
                let loc = match cap.get(3) {
                    Some(col) => format!("{}:{}:{}", &cap[1], &cap[2], col.as_str()),
                    None => format!("{}:{}", &cap[1], &cap[2]),
                };
                record_rust_loc(&mut failure.panic_loc, &mut failure.has_workspace_loc, &loc);
                failure.last = n;
            }
        }
    }

    /// Read one line, without its line break, of `stream`.
    pub fn observe(&mut self, line: &str, n: usize, stream: Stream) {
        let clean = strip_ansi_cow(line.trim_end_matches(['\n', '\r']));
        let line = clean.as_ref();
        if self.nextest.enabled {
            self.observe_nextest(line, n, stream);
            return;
        }
        if self.broken {
            return;
        }
        let index = stream as usize;
        if line.trim().is_empty() {
            self.diag[index].observe_blank();
            if self.section && stream == Stream::Stdout {
                self.panic_lines = 0;
                if let Some(pos) = self.current_failure {
                    self.cargo_failures[pos].diff.observe_blank();
                    self.cargo_failures[pos].proptest.observe_blank();
                }
            }
            return;
        }
        if let Some(rest) = line.strip_prefix("test result:") {
            self.diag[index].close();
            self.section = false;
            self.in_failures = false;
            self.current_failure = None;
            self.panic_lines = 0;
            match self.blocks.last_mut() {
                Some(block) if block.result.is_none() => {
                    let count = |word| count_before(rest, word).unwrap_or(0);
                    let binary = Binary {
                        name: String::new(),
                        passed: count("passed"),
                        failed: count("failed"),
                        ignored: count("ignored"),
                        measured: count("measured"),
                        filtered: count("filtered"),
                        first: block.first,
                        last: n,
                    };
                    self.broken |= binary.ran() != block.declared;
                    block.result = Some(binary);
                }
                _ => self.broken = true,
            }
            return;
        }
        if self.section && stream == Stream::Stdout {
            self.observe_failure_line(line, n, stream);
            return;
        }
        if let Some(found) = RUNNING.captures(line) {
            self.diag[index].close();
            if self
                .blocks
                .last()
                .is_some_and(|block| block.result.is_none())
            {
                self.broken = true;
                return;
            }
            self.blocks.push(Block {
                declared: found[1].parse().unwrap_or(usize::MAX),
                first: n,
                result: None,
            });
            return;
        }
        if line == "failures:"
            || line == "successes:"
            || line.starts_with("---- ") && line.ends_with(" stdout ----")
        {
            self.diag[index].close();
            self.section = true;
            if line == "failures:" {
                self.in_failures = true;
                self.current_failure = None;
                self.panic_lines = 0;
            } else if line == "successes:" {
                self.in_failures = false;
                self.current_failure = None;
                self.panic_lines = 0;
            } else {
                let block = self.blocks.len().saturating_sub(1);
                let name = line
                    .strip_prefix("---- ")
                    .and_then(|s| s.strip_suffix(" stdout ----"))
                    .unwrap_or("");
                let name_short = short(name, 240);
                if let Some(pos) = self
                    .cargo_failures
                    .iter()
                    .rposition(|f| f.block == block && f.name == name_short)
                {
                    self.in_failures = true;
                    self.current_failure = Some(pos);
                    self.panic_lines = 0;
                } else {
                    self.in_failures = false;
                }
            }
            return;
        }
        // A test's outcome, the note on a slow one, and quiet output's dots.
        if line.starts_with("test ")
            && (line.contains(" ... ") || line.ends_with(" has been running for over 60 seconds"))
            || QUIET.is_match(line)
        {
            self.diag[index].close();
            if let Some(name) = line
                .strip_prefix("test ")
                .and_then(|s| s.strip_suffix(" ... FAILED"))
            {
                let block = self.blocks.len().saturating_sub(1);
                let name_short = short(name, 240);
                if !self
                    .cargo_failures
                    .iter()
                    .any(|f| f.block == block && f.name == name_short)
                {
                    self.cargo_failures.push(CargoFailure {
                        block,
                        name: name_short,
                        stream,
                        first: n,
                        last: n,
                        detail_lines: Vec::new(),
                        diff: PanicDiff::default(),
                        proptest: ProptestBlock::default(),
                        panic_loc: None,
                        has_workspace_loc: false,
                        in_backtrace: false,
                        saw_panic: false,
                        rich_detail: false,
                    });
                }
            }
            return;
        }
        if let Some(found) = DOC_TESTS.captures(line) {
            self.diag[index].close();
            self.names.push((format!("doc-tests {}", &found[1]), None));
            self.status[index].add(n);
            return;
        }
        if crate::lint::CARGO_STATUS.is_match(line) {
            self.diag[index].close();
            if let Some(rest) = line.trim_start().strip_prefix("Running ") {
                // `Running tests/cli.rs (target/debug/deps/cli-c83678cfeb5efe08)`
                let (name, path) = rest.rsplit_once(" (").unwrap_or((rest, ""));
                let file = path.trim_end_matches(')').rsplit(['/', '\\']).next();
                let krate = file
                    .and_then(|file| file.rsplit_once('-'))
                    .map(|(krate, _)| krate.to_owned())
                    .filter(|_| name.starts_with("unittests "));
                self.names.push((short(name, 160), krate));
            }
            self.status[index].add(n);
            return;
        }
        self.observe_other_or_diag(line, n, stream);
    }

    fn observe_nextest(&mut self, line: &str, n: usize, stream: Stream) {
        let trimmed = line.trim();
        let index = stream as usize;
        if trimmed.is_empty() {
            self.diag[index].observe_blank();
            if self.nextest.in_output
                && let Some((pos, cur_stream)) = self.nextest.current
                && cur_stream == stream
            {
                self.nextest.failures[pos].diff.observe_blank();
                self.nextest.failures[pos].proptest.observe_blank();
            }
            return;
        }
        if crate::lint::CARGO_STATUS.is_match(line) {
            self.diag[index].close();
            self.nextest.in_output = false;
            self.nextest.current = None;
            self.status[index].add(n);
            return;
        }
        if trimmed.starts_with("Summary [")
            && (trimmed.contains(" tests run:") || trimmed.contains(" test run:"))
        {
            self.diag[index].close();
            self.nextest.in_output = false;
            self.nextest.current = None;
            self.nextest.summary = Some(short(trimmed, 220));
            return;
        }
        if let Some((is_stdout, name)) = trimmed
            .strip_prefix("--- STDOUT:")
            .map(|s| (true, s))
            .or_else(|| trimmed.strip_prefix("--- STDERR:").map(|s| (false, s)))
            .and_then(|(is_out, s)| s.strip_suffix(" ---").map(|n| (is_out, n.trim())))
            .filter(|(_, s)| !s.is_empty())
        {
            self.diag[index].close();
            let failed = self.nextest.failures.iter().position(|f| f.name == name);
            // `--success-output` shows a passing test's output under the same headers.
            self.nextest.passing_output = failed.is_none() && self.nextest.passed.contains(name);
            if self.nextest.passing_output {
                self.nextest.in_output = true;
                self.nextest.output_is_stdout = is_stdout;
                self.nextest.current = None;
                self.nextest.progress[index].add(n);
                return;
            }
            let pos = failed.unwrap_or_else(|| {
                self.nextest.failures.push(NextestFailure {
                    kind: "FAIL".to_owned(),
                    name: short(name, 200),
                    stream,
                    first: n,
                    last: n,
                    excerpt: Vec::new(),
                    diff: PanicDiff::default(),
                    proptest: ProptestBlock::default(),
                    panic_loc: None,
                    has_workspace_loc: false,
                    in_backtrace: false,
                    saw_panic: false,
                    stopped: false,
                });
                self.nextest.failures.len() - 1
            });
            // A `note:` inside STDOUT must never block capturing the actual panic in STDERR.
            if !self.nextest.failures[pos].saw_panic {
                self.nextest.failures[pos].stopped = false;
                self.nextest.failures[pos].in_backtrace = false;
            }
            self.nextest.in_output = true;
            self.nextest.output_is_stdout = is_stdout;
            self.nextest.current = Some((pos, stream));
            return;
        }
        if let Some(outcome) = nextest_status(trimmed) {
            self.diag[index].close();
            self.nextest.in_output = false;
            self.nextest.current = None;
            let name = outcome.target;
            if !outcome.failed {
                self.nextest.progress[index].add(n);
                // A retry that passed makes the earlier failed attempts flaky.
                self.nextest.failures.retain(|f| f.name != name);
                if !outcome.skipped {
                    self.nextest.passed.insert(name.to_owned());
                }
                return;
            }
            if let Some(existing) = self.nextest.failures.iter_mut().find(|f| f.name == name) {
                if self.nextest.summary.is_none() {
                    // A later failed attempt (e.g. `TRY 1 FAIL` -> `SIGABRT` / `TIMEOUT`)
                    // owns the final non-PASS status.
                    existing.kind = outcome.status.to_owned();
                    if !existing.saw_panic && existing.excerpt.is_empty() {
                        existing.stream = stream;
                        existing.first = n;
                        existing.last = n;
                    } else if existing.stream == stream {
                        existing.last = existing.last.max(n);
                    }
                } else if existing.kind == "FAIL" && outcome.status != "FAIL" {
                    existing.kind = outcome.status.to_owned();
                }
            } else {
                self.nextest.failures.push(NextestFailure {
                    kind: outcome.status.to_owned(),
                    name: short(name, 200),
                    stream,
                    first: n,
                    last: n,
                    excerpt: Vec::new(),
                    diff: PanicDiff::default(),
                    proptest: ProptestBlock::default(),
                    panic_loc: None,
                    has_workspace_loc: false,
                    in_backtrace: false,
                    saw_panic: false,
                    stopped: false,
                });
            }
            return;
        }
        if trimmed.starts_with("SLOW [")
            || trimmed.starts_with("TERMINATING [")
            || trimmed.starts_with("RETRY ")
            || trimmed.starts_with("Starting ")
            || trimmed.starts_with("Cancelling ")
            || trimmed.starts_with("Nextest run ID ")
            || (trimmed.len() >= 6 && trimmed.bytes().all(|b| b == b'-'))
        {
            self.diag[index].close();
            self.nextest.in_output = false;
            self.nextest.current = None;
            self.nextest.progress[index].add(n);
            return;
        }
        if self.nextest.in_output && self.nextest.passing_output {
            self.nextest.progress[index].add(n);
            return;
        }
        if self.nextest.in_output
            && let Some((pos, cur_stream)) = self.nextest.current
            && cur_stream == stream
        {
            let failure = &mut self.nextest.failures[pos];
            if let Some((_, location)) = trimmed.split_once(" panicked at ") {
                let keep_pre_diff = failure.diff.is_rich_diff()
                    && failure.diff.pre_panic_first.is_some()
                    && failure.stream == stream;
                failure.saw_panic = true;
                failure.stopped = false;
                failure.in_backtrace = false;
                failure.stream = stream;
                failure.first = if keep_pre_diff {
                    failure.diff.pre_panic_first.unwrap_or(n)
                } else {
                    n
                };
                failure.last = n;
                failure.excerpt.clear();
                failure.proptest.reset();
                if keep_pre_diff {
                    failure.diff.mode = DiffMode::None;
                    failure.diff.pre_panic_first = None;
                } else {
                    failure.diff.reset();
                }
                let loc = extract_rust_location(location);
                if let Some(l) = loc {
                    record_rust_loc(&mut failure.panic_loc, &mut failure.has_workspace_loc, l);
                }
                failure
                    .excerpt
                    .push(short_preserving_loc(trimmed, 200, loc));
            } else if failure.in_backtrace {
                // Recover first workspace `src/...:line:col` frame from `RUST_BACKTRACE=1`
                // without dumping backtrace noise into the excerpt.
                if !failure.has_workspace_loc
                    && trimmed.starts_with("at ")
                    && let Some(loc) = extract_rust_location(trimmed)
                    && is_workspace_rust_loc(loc)
                {
                    record_rust_loc(&mut failure.panic_loc, &mut failure.has_workspace_loc, loc);
                }
            } else if !failure.stopped {
                if trimmed.starts_with("stack backtrace:") {
                    failure.stopped = true;
                    failure.diff.mode = DiffMode::None;
                    failure.proptest.stop();
                    failure.in_backtrace = true;
                } else if trimmed.starts_with("note: run with ")
                    || (failure.saw_panic && trimmed.starts_with("note:"))
                {
                    failure.stopped = true;
                    failure.diff.mode = DiffMode::None;
                    failure.proptest.stop();
                } else if failure.saw_panic
                    && failure.proptest.observe(
                        line,
                        trimmed,
                        &mut failure.panic_loc,
                        &mut failure.has_workspace_loc,
                    )
                {
                    if failure.stream == stream {
                        failure.last = failure.last.max(n);
                    }
                } else if failure.saw_panic
                    && let DiffAction::Consumed { extend_last } = failure.diff.observe(
                        line,
                        trimmed,
                        &mut failure.panic_loc,
                        &mut failure.has_workspace_loc,
                    )
                {
                    if extend_last && failure.stream == stream {
                        failure.last = failure.last.max(n);
                    }
                } else if !failure.saw_panic
                    && let DiffAction::Consumed { extend_last } = failure.diff.observe_pre_panic(
                        line,
                        trimmed,
                        n,
                        &mut failure.panic_loc,
                        &mut failure.has_workspace_loc,
                    )
                {
                    if failure.stream != stream && failure.excerpt.is_empty() {
                        failure.stream = stream;
                        failure.first = failure.diff.pre_panic_first.unwrap_or(n);
                        failure.last = n;
                    } else if extend_last && failure.stream == stream {
                        failure.last = failure.last.max(n);
                    }
                } else if !failure.saw_panic
                    && self.nextest.output_is_stdout
                    && is_nextest_stdout_boilerplate(trimmed)
                {
                    // Skip libtest wrapper lines inside `--- STDOUT:` so real diagnostics
                    // in `--- STDERR:` (for TIMEOUT/SIGSEGV/ABORT/LEAK-FAIL) are never crowded out.
                } else if failure.excerpt.len() < 6
                    && (failure.saw_panic || failure.excerpt.len() < 3)
                {
                    let loc = extract_rust_location(trimmed);
                    if let Some(l) = loc {
                        record_rust_loc(&mut failure.panic_loc, &mut failure.has_workspace_loc, l);
                    }
                    if failure.stream != stream && failure.excerpt.is_empty() {
                        failure.stream = stream;
                        failure.first = n;
                        failure.last = n;
                    } else if failure.stream == stream {
                        failure.last = failure.last.max(n);
                    }
                    failure
                        .excerpt
                        .push(short_preserving_loc(trimmed, 200, loc));
                }
            }
            return;
        }
        self.observe_other_or_diag(line, n, stream);
    }

    fn stderr_covered(&self) -> bool {
        let idx = Stream::Stderr as usize;
        if self.diag[idx].has_grouped_warnings() {
            self.other_non_diag[idx].all_shown()
        } else {
            self.other[idx].all_shown()
        }
    }

    fn push_stream_notes(
        &self,
        stream: Stream,
        include_nextest: bool,
        all_passed: bool,
        notes: &mut Vec<String>,
    ) {
        let idx = stream as usize;
        let name = stream.name();
        let grouped_diag = self.diag[idx].has_grouped_warnings();
        if grouped_diag {
            self.diag[idx].push_notes(stream, notes);
        }
        let status = &self.status[idx];
        if status.count > 0 {
            notes.push(format!(
                "{name}: {} cargo status line(s) [{name}:{}-{}]",
                status.count, status.first, status.last
            ));
        }
        if include_nextest {
            let progress = &self.nextest.progress[idx];
            if progress.count > 0 {
                notes.push(format!(
                    "{name}: {} nextest pass/status line(s) [{name}:{}-{}]",
                    progress.count, progress.first, progress.last
                ));
            }
        }
        let other = if grouped_diag {
            &self.other_non_diag[idx]
        } else {
            &self.other[idx]
        };
        // On an all-green run whose stderr was NOT merged into stdout, bulky test-case
        // stdout (often fixture strings containing fake errors) collapses to its line-range
        // pointer so the passing summary stays clean and scannable.
        let compact =
            all_passed && stream == Stream::Stdout && status.count == 0 && other.range.count > 20;
        other.push_notes(stream, notes, compact, true);
    }

    fn finish_nextest(mut self) -> Option<Totals> {
        for diag in &mut self.diag {
            diag.close();
        }
        let summary = self.nextest.summary.clone()?;
        let all_passed = self.nextest.failures.is_empty()
            && !summary.contains("failed")
            && !summary.contains("timed out");
        let mut notes = Vec::new();
        let stderr = self.stderr_covered();
        for stream in Stream::BOTH {
            if stream == Stream::Stderr && !stderr {
                continue;
            }
            self.push_stream_notes(stream, true, all_passed, &mut notes);
        }
        let nextest_failures: Vec<String> = self
            .nextest
            .failures
            .iter()
            .map(NextestFailure::render_single)
            .collect();
        let grouped_failures = group_nextest_failures(&self.nextest.failures);
        Some(Totals {
            binaries: Vec::new(),
            notes,
            stderr,
            nextest_summary: Some(summary),
            nextest_failures,
            grouped_failures,
            failure_count: 0,
        })
    }

    pub fn finish(mut self) -> Option<Totals> {
        if self.nextest.enabled {
            return self.finish_nextest();
        }
        for diag in &mut self.diag {
            diag.close();
        }
        if self.broken || self.blocks.is_empty() || self.names.len() != self.blocks.len() {
            return None;
        }
        // Each package of a workspace has its `unittests src/lib.rs`, so a name
        // that repeats also names the crate.
        let repeats = |name: &str| self.names.iter().filter(|(n, _)| n == name).count() > 1;
        let names: Vec<String> = self
            .names
            .iter()
            .map(|(name, krate)| match krate {
                Some(krate) if repeats(name) => format!("{name} ({krate})"),
                _ => name.clone(),
            })
            .collect();
        let mut binaries = Vec::new();
        for (block, name) in std::mem::take(&mut self.blocks).into_iter().zip(names) {
            let mut binary = block.result?;
            binary.name = name;
            binaries.push(binary);
        }
        let all_passed = binaries.iter().all(|b| b.failed == 0) && self.cargo_failures.is_empty();
        let mut notes = Vec::new();
        let stderr = self.stderr_covered();
        for stream in Stream::BOTH {
            if stream == Stream::Stderr && !stderr {
                continue;
            }
            self.push_stream_notes(stream, false, all_passed, &mut notes);
        }
        let (grouped_failures, failure_count, nextest_summary) =
            match group_cargo_failures(&self.cargo_failures) {
                Some(groups) => (groups, self.cargo_failures.len(), Some(String::new())),
                None => (Vec::new(), 0, None),
            };
        Some(Totals {
            binaries,
            notes,
            stderr,
            nextest_summary,
            nextest_failures: Vec::new(),
            grouped_failures,
            failure_count,
        })
    }
}

fn extract_rust_location(text: &str) -> Option<&str> {
    RUST_LOC
        .captures(text)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str())
}

fn is_workspace_rust_loc(loc: &str) -> bool {
    !(loc.starts_with("/rustc/")
        || loc.contains("/.cargo/registry/")
        || loc.contains("\\.cargo\\registry\\")
        || loc.contains("/.rustup/")
        || loc.starts_with("library/core/")
        || loc.starts_with("library/std/")
        || loc.starts_with("library/alloc/")
        || loc.contains("/library/core/src/")
        || loc.contains("/library/std/src/")
        || loc.contains("/library/alloc/src/"))
}

fn record_rust_loc(slot: &mut Option<String>, has_workspace: &mut bool, loc: &str) {
    let ws = is_workspace_rust_loc(loc);
    if !*has_workspace && (ws || slot.is_none()) {
        *slot = Some(loc.to_owned());
        if ws {
            *has_workspace = true;
        }
    }
}

/// Truncate `text` to at most `limit` UTF-8 bytes while pinning `loc` (`src/...:line:col`)
/// so panic locations are never lost even under tight per-line or per-failure budgets.
fn short_preserving_loc(text: &str, limit: usize, loc: Option<&str>) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    let Some(loc) = loc.filter(|l| !l.is_empty()) else {
        return short(text, limit);
    };
    let truncated = short(text, limit);
    if truncated.contains(loc) {
        return truncated;
    }
    if loc.len() >= limit {
        return short(loc, limit);
    }
    let sep = " … ";
    let head_budget = limit.saturating_sub(loc.len() + sep.len());
    if head_budget < 8 {
        return loc.to_owned();
    }
    let head = short_slice(text, head_budget).trim_end();
    format!("{head}{sep}{loc}")
}

fn is_diag_continuation(line: &str, saw_blank: bool) -> bool {
    let trimmed = line.trim_start();
    if trimmed.starts_with("note:")
        || trimmed.starts_with("help:")
        || line.starts_with("For more information about ")
        || line.starts_with("Some errors have detailed explanations:")
    {
        return true;
    }
    if saw_blank {
        return false;
    }
    RUST_ARROW.is_match(line)
        || RUST_SNIPPET.is_match(line)
        || trimmed.starts_with("= note:")
        || trimmed.starts_with("= help:")
        || line.starts_with("  ")
}

fn lint_attribute(line: &str) -> Option<String> {
    let cap = RUST_LINT_ATTR.captures(line)?;
    cap.get(1)
        .or_else(|| cap.get(2))
        .or_else(|| cap.get(3))
        .map(|m| m.as_str().to_owned())
}

fn normalize_warning_msg(message: &str) -> String {
    QUOTED.replace_all(message.trim(), "`_`").into_owned()
}

/// Normalize ephemeral tempdir paths and long hex pointer addresses ONLY for
/// root-cause grouping keys. Representative messages stay verbatim.
fn normalize_root_cause(text: &str) -> String {
    let paths = EPHEMERAL_PATH.replace_all(text, "<tmp>");
    HEX_ADDR.replace_all(&paths, "0x<addr>").into_owned()
}

fn is_nextest_stdout_boilerplate(trimmed: &str) -> bool {
    RUNNING.is_match(trimmed)
        || trimmed.starts_with("test result:")
        || trimmed == "failures:"
        || (trimmed.starts_with("test ")
            && (trimmed.ends_with(" ... FAILED")
                || trimmed.ends_with(" ... ok")
                || trimmed.ends_with(" ... ignored")))
        || (trimmed.starts_with("---- ") && trimmed.ends_with(" stdout ----"))
}

/// Group `cargo test` failures by normalized root cause. Returns `Some(blocks)`
/// when normalization collapses failures into strictly fewer groups than exact
/// unnormalized details, or when any failure carries rich multi-line diff or
/// doc-test detail that the generic test parser would truncate.
fn group_cargo_failures(failures: &[CargoFailure]) -> Option<Vec<String>> {
    let has_rich = failures.iter().any(CargoFailure::has_rich_detail);
    if failures.is_empty() || (!has_rich && failures.len() < 2) {
        return None;
    }
    let mut raw_keys = HashSet::new();
    let mut groups: Vec<(String, Vec<&CargoFailure>)> = Vec::new();
    for failure in failures {
        let mut raw = failure.detail();
        for line in failure.diff.render_diff_lines() {
            raw.push('\n');
            raw.push_str(&line);
        }
        for line in failure.proptest.render_lines() {
            raw.push('\n');
            raw.push_str(&line);
        }
        raw_keys.insert(if raw.is_empty() {
            format!("\0{}", failure.name)
        } else {
            raw
        });
        let key = failure.normalized_key();
        if !key.is_empty()
            && let Some((_, existing)) = groups.iter_mut().find(|(k, _)| *k == key)
        {
            existing.push(failure);
            continue;
        }
        groups.push((key, vec![failure]));
    }
    if !has_rich && groups.len() >= raw_keys.len() {
        return None;
    }
    let mut rendered = Vec::with_capacity(groups.len());
    for (_, items) in groups {
        let rep = items[0];
        let rep_detail = rep.detail();
        let rep_range = StreamRangeTag(rep.stream.name(), rep.first, rep.last);
        if rep_detail.is_empty() && !rep.diff.is_rich_diff() && rep.proptest.is_empty() {
            for item in items {
                let range = StreamRangeTag(item.stream.name(), item.first, item.last);
                rendered.push(format!("{}  {range}", item.name));
            }
            continue;
        }
        let mut block = if rep_detail.is_empty() {
            format!("{} test(s): {} {rep_range}", items.len(), rep.name)
        } else {
            format!(
                "{} test(s): {} {rep_detail} {rep_range}",
                items.len(),
                rep.name
            )
        };
        rep.append_diff(&mut block);
        for item in &items[1..] {
            let range = StreamRangeTag(item.stream.name(), item.first, item.last);
            block.push_str(&format!("\n  {} {range}", item.name));
        }
        rendered.push(block);
    }
    Some(rendered)
}

/// Group `cargo nextest` failures by normalized root cause when at least two
/// failures share a root cause. Singleton groups keep the exact single-failure shape.
fn group_nextest_failures(failures: &[NextestFailure]) -> Vec<String> {
    if failures.len() < 2 {
        return Vec::new();
    }
    let mut groups: Vec<(String, Vec<&NextestFailure>)> = Vec::new();
    for failure in failures {
        let key = failure.normalized_key();
        if !key.is_empty()
            && let Some((_, existing)) = groups.iter_mut().find(|(k, _)| *k == key)
        {
            existing.push(failure);
            continue;
        }
        groups.push((key, vec![failure]));
    }
    if !groups.iter().any(|(_, items)| items.len() > 1) {
        return Vec::new();
    }
    let mut rendered = Vec::with_capacity(groups.len());
    for (_, items) in groups {
        if items.len() == 1 {
            rendered.push(items[0].render_single());
            continue;
        }
        let rep = items[0];
        let rep_range = StreamRangeTag(rep.stream.name(), rep.first, rep.last);
        let mut block = format!(
            "{} test(s): {} {} {rep_range}",
            items.len(),
            rep.kind,
            rep.name
        );
        rep.append_excerpt(&mut block);
        for item in &items[1..] {
            let range = StreamRangeTag(item.stream.name(), item.first, item.last);
            block.push_str(&format!("\n  {} {range}", item.name));
        }
        rendered.push(block);
    }
    rendered
}

/// One per-test status line of cargo-nextest, such as `FAIL [   0.005s] crate test`,
/// `TRY 2 PASS [   0.002s] crate test`, `SIGSEGV [   0.010s] crate test`,
/// `LEAK-FAIL [   0.104s] crate test` or `FLAKY 2/3 [   0.002s] crate test`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NextestStatus<'a> {
    /// The status as printed, without a retry's `TRY N` prefix.
    pub status: &'a str,
    /// Whether this attempt failed: `FAIL`, `TIMEOUT`, `LEAK-FAIL`, a signal such
    /// as `SIGSEGV`, or `ABORT` on Windows. A retried test's last attempt decides it.
    pub failed: bool,
    /// Whether the test was skipped.
    pub skipped: bool,
    /// The binary and test name, without an `(attempt/total)` prefix.
    pub target: &'a str,
}

pub fn nextest_status(trimmed: &str) -> Option<NextestStatus<'_>> {
    let (head, tail) = trimmed.split_once(" [")?;
    let (bracket, target) = tail.split_once("] ")?;
    // A duration, `> 60.000s` for a slow test, `retry N/M`, or blank for a skipped
    // test, so a log line such as `SIGHUP [server] reloading` is not a test.
    let bracket = bracket.trim();
    let is_retry_bracket = bracket
        .strip_prefix("retry ")
        .is_some_and(|tries| attempts(tries.trim()));
    if !is_retry_bracket && !is_nextest_duration(bracket) {
        return None;
    }
    let (retried, status) = match head.strip_prefix("TRY ") {
        Some(rest) => {
            let (attempt, status) = rest.split_once(' ')?;
            if attempt.is_empty() || !attempt.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            (true, status)
        }
        None => (is_retry_bracket, head),
    };
    let failed = match status {
        // `XFAIL` / `EXECFAIL` / `STARTFAIL` are tests that could not start or execute;
        // `TMT`, `FL+LK` and `LKFAIL` are the short forms a retried attempt prints.
        "FAIL" | "TIMEOUT" | "LEAK-FAIL" | "FAIL + LEAK" | "ABORT" | "XFAIL" | "EXECFAIL"
        | "STARTFAIL" | "TMT" | "FL+LK" | "LKFAIL" => true,
        "PASS" | "LEAK" | "TMPASS" | "SKIP" => false,
        _ if status
            .strip_prefix("ABORT SIG ")
            .is_some_and(|code| !code.is_empty() && code.bytes().all(|b| b.is_ascii_digit())) =>
        {
            true
        }
        _ if status
            .strip_prefix("SIG")
            .is_some_and(|name| SIGNALS.contains(&name)) =>
        {
            true
        }
        // A retried attempt names the signal without `SIG`, such as `TRY 2 SEGV`.
        _ if retried && SIGNALS.contains(&status) => true,
        _ if status
            .strip_prefix("FLAKY")
            .is_some_and(|rest| rest.is_empty() || attempts(rest.trim_start())) =>
        {
            false
        }
        _ => return None,
    };
    let mut target = target.trim_start();
    // Strip optional `(attempt/total)`, `(retry attempt/total)`, `[retry attempt/total]`,
    // or a trailing `[duration]` bracket before the crate/test name.
    loop {
        if let Some((inside, rest)) = target.strip_prefix('(').and_then(|s| s.split_once(") ")) {
            let tries = inside
                .trim()
                .strip_prefix("retry ")
                .map_or(inside.trim(), str::trim);
            if attempts(tries) {
                target = rest.trim_start();
                continue;
            }
        }
        if let Some((inside, rest)) = target.strip_prefix('[').and_then(|s| s.split_once("] ")) {
            let inside = inside.trim();
            if inside
                .strip_prefix("retry ")
                .is_some_and(|tries| attempts(tries.trim()))
                || (!inside.is_empty() && is_nextest_duration(inside))
            {
                target = rest.trim_start();
                continue;
            }
        }
        break;
    }
    (!target.is_empty()).then_some(NextestStatus {
        status,
        failed,
        skipped: status == "SKIP",
        target,
    })
}

fn is_nextest_duration(bracket: &str) -> bool {
    let duration = bracket.strip_prefix('>').map_or(bracket, str::trim_start);
    duration.is_empty()
        || duration.strip_suffix('s').is_some_and(|seconds| {
            !seconds.is_empty() && seconds.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        })
}

/// The Unix signals that end a process, named as nextest names them after `SIG`.
const SIGNALS: &[&str] = &[
    "HUP", "INT", "QUIT", "ILL", "TRAP", "ABRT", "BUS", "FPE", "KILL", "USR1", "SEGV", "USR2",
    "PIPE", "ALRM", "TERM", "STKFLT", "XCPU", "XFSZ", "VTALRM", "PROF", "SYS", "EMT", "IOT",
];

/// Whether `text` is nextest's `attempt/total`, such as `2/3`.
fn attempts(text: &str) -> bool {
    text.split_once('/').is_some_and(|(a, b)| {
        !a.is_empty()
            && !b.is_empty()
            && a.bytes().all(|c| c.is_ascii_digit())
            && b.bytes().all(|c| c.is_ascii_digit())
    })
}

/// The status and target of a nextest line that reports a failed attempt.
pub fn nextest_failure(trimmed: &str) -> Option<(&str, &str)> {
    nextest_status(trimmed)
        .filter(|outcome| outcome.failed)
        .map(|outcome| (outcome.status, outcome.target))
}

impl Totals {
    /// The total line, one line per binary that ran tests, one for the binaries
    /// that ran none, and the notes.
    pub fn render(&self) -> String {
        if self.binaries.is_empty()
            && let Some(summary) = &self.nextest_summary
        {
            let mut report = String::new();
            if !self.nextest_failures.is_empty() {
                report.push_str(&format!(
                    "{} reported failing test(s)\n",
                    self.nextest_failures.len()
                ));
                let list = if self.grouped_failures.is_empty() {
                    &self.nextest_failures
                } else {
                    &self.grouped_failures
                };
                for failure in list {
                    report.push_str(failure);
                    report.push('\n');
                }
            }
            report.push_str(summary);
            report.push('\n');
            for note in &self.notes {
                report.push_str(note);
                report.push('\n');
            }
            return report;
        }
        let mut report = String::new();
        if !self.grouped_failures.is_empty() {
            report.push_str(&format!(
                "{} reported failing test(s)\n",
                self.failure_count
            ));
            for group in &self.grouped_failures {
                report.push_str(group);
                report.push('\n');
            }
        }
        self.push_cargo_totals(&mut report);
        report
    }

    fn push_cargo_totals(&self, report: &mut String) {
        let sum = |count: fn(&Binary) -> usize| self.binaries.iter().map(count).sum::<usize>();
        let failed = sum(|b| b.failed);
        report.push_str(&format!(
            "test result: {}. {} passed; {failed} failed; {} ignored",
            if failed > 0 { "FAILED" } else { "ok" },
            sum(|b| b.passed),
            sum(|b| b.ignored),
        ));
        for (count, word) in [
            (sum(|b| b.measured), "measured"),
            (sum(|b| b.filtered), "filtered out"),
        ] {
            if count > 0 {
                report.push_str(&format!("; {count} {word}"));
            }
        }
        report.push_str(&format!(" · {} test binaries\n", self.binaries.len()));
        let mut idle = Vec::new();
        for binary in &self.binaries {
            if binary.ran() == 0 {
                idle.push(binary);
                continue;
            }
            let mut counts = format!("{} passed", binary.passed);
            for (count, word) in [
                (binary.failed, "failed"),
                (binary.ignored, "ignored"),
                (binary.measured, "measured"),
            ] {
                if count > 0 {
                    counts.push_str(&format!(", {count} {word}"));
                }
            }
            report.push_str(&format!(
                "  {counts}  {} [stdout:{}-{}]\n",
                binary.name, binary.first, binary.last
            ));
        }
        if !idle.is_empty() {
            if idle.len() <= NAMED_IDLE {
                let names = idle
                    .iter()
                    .map(|binary| binary.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                report.push_str(&format!("  {} ran no tests: {names}\n", idle.len()));
            } else {
                let first = idle.iter().map(|b| b.first).min().unwrap_or(0);
                let last = idle.iter().map(|b| b.last).max().unwrap_or(0);
                report.push_str(&format!(
                    "  {} empty target(s) omitted [stdout:{first}-{last}]\n",
                    idle.len()
                ));
            }
        }
        for note in &self.notes {
            report.push_str(note);
            report.push('\n');
        }
    }

    /// Nextest summary line + status/pass range notes without the failure list
    /// (for merged reruns whose `Compared with` section already listed changes),
    /// or `cargo test` totals without the failure list on reruns.
    pub fn render_nextest_summary(&self) -> String {
        let mut report = String::new();
        if !self.binaries.is_empty() {
            self.push_cargo_totals(&mut report);
            return report;
        }
        if let Some(summary) = &self.nextest_summary {
            report.push_str(summary);
            report.push('\n');
        }
        for note in &self.notes {
            report.push_str(note);
            report.push('\n');
        }
        report
    }
}

/// The number before `word` in `passed; 2 failed; 1 ignored` (zero-alloc scan).
fn count_before(line: &str, word: &str) -> Option<usize> {
    let mut prev: Option<&str> = None;
    for tok in line.split_whitespace() {
        if tok.trim_end_matches([',', ';']) == word {
            return prev.and_then(|p| p.parse().ok());
        }
        prev = Some(tok);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Real `cargo test` output of `fixtures/affected`, a three-package workspace.
    const OUT: &str = include_str!("../../../fixtures/cargo/test_workspace.out");
    const ERR: &str = include_str!("../../../fixtures/cargo/test_workspace.err");
    /// Real `cargo test` output of `fixtures/failing`, its trace lines cut short.
    const FAILING: &str = include_str!("../../../fixtures/cargo/test_failing.out");
    const FAILING_ERR: &str = include_str!("../../../fixtures/cargo/test_failing.err");

    fn totals(streams: &[(&str, Stream)]) -> Option<Totals> {
        let mut scan = Scan::default();
        for (text, stream) in streams {
            for (index, line) in text.lines().enumerate() {
                scan.observe(line, index + 1, *stream);
            }
        }
        scan.finish()
    }

    fn nextest_totals(streams: &[(&str, Stream)]) -> Option<Totals> {
        let mut scan = Scan::nextest();
        for (text, stream) in streams {
            for (index, line) in text.lines().enumerate() {
                scan.observe(line, index + 1, *stream);
            }
        }
        scan.finish()
    }

    /// The two streams as `2>&1` joins them: each binary's status lines before
    /// its block.
    fn merged(out: &str, err: &str) -> String {
        let mut groups = vec![String::new()];
        for line in err.split_inclusive('\n') {
            groups.last_mut().unwrap().push_str(line);
            if line.contains(" Running ") || line.contains(" Doc-tests ") {
                groups.push(String::new());
            }
        }
        let rest = groups.pop().unwrap();
        let mut groups = groups.into_iter();
        let mut text = String::new();
        for line in out.split_inclusive('\n') {
            if line.starts_with("running ") {
                text.extend(groups.next());
            }
            text.push_str(line);
        }
        text + &rest
    }

    #[test]
    fn compiler_error_notes_keep_a_byte_budget_of_lines_and_count_the_rest() {
        let mut diag = CompilerDiag::default();
        let mut n = 0;
        let mut feed = |diag: &mut CompilerDiag, line: &str| {
            n += 1;
            diag.observe(line, n);
        };
        for name in ["a", "b"] {
            feed(&mut diag, &format!("warning: unused variable: `{name}`"));
            feed(&mut diag, " --> src/main.rs:1:9");
            feed(&mut diag, "");
        }
        // Each error holds 1 + 60 lines of about 100 bytes, so the budget runs out
        // partway through the 11th.
        let errors = 40;
        for i in 0..errors {
            feed(
                &mut diag,
                &format!("error[E0277]: `Rc<u8>` cannot be sent between threads safely {i}"),
            );
            for line in 0..60 {
                feed(
                    &mut diag,
                    &format!("   = note: required because it appears within `L{line:<52}`"),
                );
            }
            feed(&mut diag, "");
        }
        feed(
            &mut diag,
            &format!("error: aborting due to {errors} previous errors"),
        );
        diag.close();
        let mut notes = Vec::new();
        diag.push_notes(Stream::Stderr, &mut notes);
        // A long error is kept whole while the budget lasts.
        let first = notes
            .iter()
            .position(|note| note.contains("safely 0"))
            .unwrap();
        assert!(
            notes[first + 60].contains("`L59"),
            "{:#?}",
            &notes[first..first + 62]
        );
        // The error that crosses the budget names the range of the lines it leaves out.
        let cut: Vec<&String> = notes
            .iter()
            .filter(|note| note.starts_with("  … "))
            .collect();
        assert_eq!(cut.len(), 1, "{cut:#?}");
        assert!(cut[0].contains(" more line(s) [stderr:"), "{}", cut[0]);
        let kept = notes
            .iter()
            .filter(|note| note.starts_with("  error[E0277]"))
            .count();
        let rest = notes.iter().find(|note| note.starts_with("  +")).unwrap();
        assert_eq!(
            rest,
            &format!(
                "  +{} more error(s) {}",
                errors - kept,
                rest.rsplit_once(' ').unwrap().1
            )
        );
        // The closing summary stays, after the count of the errors left out.
        let plus = notes
            .iter()
            .position(|note| note.starts_with("  +"))
            .unwrap();
        let closing = format!("  error: aborting due to {errors} previous errors");
        assert_eq!(
            notes.iter().position(|note| *note == closing),
            Some(plus + 2),
            "{:#?}",
            &notes[plus..]
        );
        let bytes: usize = notes.iter().map(|note| note.len() + 1).sum();
        assert!(bytes < NOTED_ERROR_BYTES + 8 * 1024, "{bytes}");
    }

    #[test]
    fn closing_lines_are_kept_but_not_counted_as_errors() {
        let mut diag = CompilerDiag::default();
        let mut n = 0;
        let mut feed = |diag: &mut CompilerDiag, line: &str| {
            n += 1;
            diag.observe(line, n);
        };
        for i in 1..=3 {
            feed(
                &mut diag,
                &format!("error[E0425]: cannot find value `x{i}` in this scope"),
            );
            feed(&mut diag, &format!(" --> src/lib.rs:{i}:5"));
            feed(&mut diag, "");
        }
        feed(&mut diag, "error: aborting due to 3 previous errors");
        feed(
            &mut diag,
            "error: could not compile `demo` (lib test) due to 3 previous errors",
        );
        feed(&mut diag, "error: 1 target failed:");
        diag.close();
        let mut notes = Vec::new();
        diag.push_notes(Stream::Stderr, &mut notes);
        assert!(
            notes[0].starts_with("stderr: 3 error(s) [stderr:1-"),
            "{notes:#?}"
        );
        for closing in [
            "  error: aborting due to 3 previous errors",
            "  error: could not compile `demo` (lib test) due to 3 previous errors",
            "  error: 1 target failed:",
        ] {
            assert!(notes.iter().any(|note| note == closing), "{notes:#?}");
        }

        // A test run that failed closes with Cargo's line alone, which is no
        // compiler error.
        let mut diag = CompilerDiag::default();
        diag.observe("error: test failed, to rerun pass `--lib`", 7);
        diag.close();
        let mut notes = Vec::new();
        diag.push_notes(Stream::Stderr, &mut notes);
        assert_eq!(notes[0], "stderr: 1 closing line(s) [stderr:7]");
    }

    #[test]
    fn totals_name_each_binary_whether_or_not_the_streams_were_joined() {
        let split = totals(&[(OUT, Stream::Stdout), (ERR, Stream::Stderr)]).unwrap();
        assert_eq!(
            split.render(),
            "test result: ok. 21 passed; 0 failed; 0 ignored · 11 test binaries\n  \
             2 passed  unittests src/lib.rs (api) [stdout:2-6]\n  \
             1 passed  tests/cli.rs [stdout:14-17]\n  \
             5 passed  unittests src/lib.rs (ledger_core) [stdout:20-27]\n  \
             1 passed  tests/data.rs [stdout:30-33]\n  \
             2 passed  tests/totals.rs [stdout:36-40]\n  \
             8 passed  unittests src/lib.rs (reports) [stdout:43-53]\n  \
             1 passed  tests/summary.rs [stdout:56-59]\n  \
             1 passed  doc-tests ledger_core [stdout:67-70]\n  \
             3 ran no tests: unittests src/main.rs, doc-tests api, doc-tests reports\n\
             stderr: 15 cargo status line(s) [stderr:1-15]\n"
        );
        let joined = totals(&[(&merged(OUT, ERR), Stream::Stdout)]).unwrap();
        let names = |totals: &Totals| -> Vec<String> {
            totals.binaries.iter().map(|b| b.name.clone()).collect()
        };
        assert_eq!(names(&joined), names(&split));
        assert_eq!(
            joined.notes,
            ["stdout: 15 cargo status line(s) [stdout:2-87]"]
        );
    }

    #[test]
    fn totals_that_do_not_add_up_are_left_out() {
        let failing = totals(&[(FAILING, Stream::Stdout), (FAILING_ERR, Stream::Stderr)]).unwrap();
        assert!(failing.render().starts_with(
            "test result: FAILED. 0 passed; 1 failed; 0 ignored · 2 test binaries\n  \
             0 passed, 1 failed  tests/checkout.rs [stdout:7-30]\n"
        ));
        for (out, err) in [
            // A block whose result counts another number of tests.
            (
                OUT.replacen("running 2 tests", "running 3 tests", 1),
                ERR.to_owned(),
            ),
            // A result with no block.
            (OUT.replacen("running 2 tests\n", "", 1), ERR.to_owned()),
            // A binary that no `Running` line named, as `cargo test -q` prints.
            (
                OUT.to_owned(),
                ERR.replacen("     Running tests/cli.rs", "", 1),
            ),
            (OUT.to_owned(), String::new()),
            // Captured output that looks like a result ends the failure section
            // early, and the real result then has no block.
            (
                FAILING.replacen(
                    "billing-trace step=000",
                    "test result: ok. 1 passed; 0 failed\nbilling-trace step=000",
                    1,
                ),
                FAILING_ERR.to_owned(),
            ),
        ] {
            assert!(
                totals(&[(&out, Stream::Stdout), (&err, Stream::Stderr)]).is_none(),
                "{out}{err}"
            );
        }
    }

    #[test]
    fn other_lines_keep_their_diagnostics_and_mark_what_they_left_out() {
        let noise: String = (0..10).map(|i| format!("trace {i}\n")).collect();
        let warning = "warning: unused import: `Path`\n --> src/lib.rs:1:5\n  |\n";
        let tail = format!("{noise}{warning}trace end\n");
        let joined = merged(OUT, ERR) + &tail;
        let notes = totals(&[(&joined, Stream::Stdout)]).unwrap().notes;
        assert_eq!(
            notes,
            [
                "stdout: 15 cargo status line(s) [stdout:2-87]",
                "stdout: 14 other line(s) [stdout:92-105]",
                "  trace 0",
                "  trace 1",
                "  …",
                "  warning: unused import: `Path`",
                "   --> src/lib.rs:1:5",
                "  …",
                "  trace end",
            ]
        );
        // Apart, stderr whose other lines do not all show keeps its own preview,
        // and three or fewer show whole.
        for (err, whole) in [
            (format!("{ERR}{tail}"), false),
            (format!("{ERR}a\nb\nc\n"), true),
        ] {
            let totals = totals(&[(OUT, Stream::Stdout), (&err, Stream::Stderr)]).unwrap();
            assert_eq!(totals.stderr, whole);
            assert_eq!(
                totals.notes.len(),
                if whole { 5 } else { 0 },
                "{:?}",
                totals.notes
            );
        }
    }

    #[test]
    fn workspace_with_25_crates_collapses_empty_targets_and_doctests_accurately() {
        // 25-crate workspace: 7 active targets (including 1 active doc-test) + 18 empty targets
        // (10 empty unit/bin targets + 8 empty doc-tests), plus ignored and filtered counts.
        let mut out = String::new();
        let mut err = String::new();
        for i in 1..=25 {
            err.push_str(&format!(
                "   Compiling svc_{i:02} v0.1.0 (/work/ws/crates/svc_{i:02})\n"
            ));
        }
        err.push_str("    Finished `test` profile [unoptimized + debuginfo] target(s) in 1.42s\n");

        let mut expected_passed = 0;
        let mut expected_ignored = 0;
        let mut expected_filtered = 0;

        // 6 active unit targets.
        for i in 1..=6 {
            err.push_str(&format!(
                "     Running unittests src/lib.rs (/work/ws/target/debug/deps/svc_{i:02}-aaaa{i:04})\n"
            ));
            let pass_n = i + 2;
            let ign_n = usize::from(i == 6);
            let filt_n = 2;
            expected_passed += pass_n;
            expected_ignored += ign_n;
            expected_filtered += filt_n;
            out.push_str(&format!("\nrunning {} tests\n", pass_n + ign_n));
            for t in 1..=pass_n {
                out.push_str(&format!("test svc_{i:02}::tests::case_{t:02} ... ok\n"));
            }
            if ign_n > 0 {
                out.push_str("test svc_06::tests::slow_case ... ignored\n");
            }
            out.push_str(&format!(
                "\ntest result: ok. {pass_n} passed; 0 failed; {ign_n} ignored; 0 measured; {filt_n} filtered out; finished in 0.01s\n\n"
            ));
        }

        // 10 empty unit/bin targets.
        for i in 7..=16 {
            err.push_str(&format!(
                "     Running unittests src/main.rs (/work/ws/target/debug/deps/svc_{i:02}-bbbb{i:04})\n"
            ));
            expected_filtered += 1;
            out.push_str(
                "\nrunning 0 tests\n\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 0.00s\n\n",
            );
        }

        // 1 active doc-test target.
        err.push_str("   Doc-tests svc_01\n");
        expected_passed += 2;
        out.push_str(concat!(
            "\nrunning 2 tests\n",
            "test crates/svc_01/src/lib.rs - init (line 5) ... ok\n",
            "test crates/svc_01/src/lib.rs - run (line 18) ... ok\n",
            "\ntest result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.34s\n\n",
        ));

        // 8 empty doc-test targets.
        for i in 17..=24 {
            err.push_str(&format!("   Doc-tests svc_{i:02}\n"));
            out.push_str(
                "\nrunning 0 tests\n\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n\n",
            );
        }

        let raw_bytes = out.len() + err.len();
        let result = totals(&[(&out, Stream::Stdout), (&err, Stream::Stderr)]).unwrap();
        assert!(result.stderr, "all stderr status lines must be covered");
        let rendered = result.render();

        assert!(
            rendered.starts_with(&format!(
                "test result: ok. {expected_passed} passed; 0 failed; {expected_ignored} ignored; {expected_filtered} filtered out · 25 test binaries\n"
            )),
            "{rendered}"
        );
        assert!(
            rendered.contains("  18 empty target(s) omitted [stdout:"),
            "{rendered}"
        );
        assert!(
            rendered.contains("  2 passed  doc-tests svc_01 [stdout:"),
            "{rendered}"
        );
        // Active targets stay named; empty targets are collapsed without repeating boilerplate.
        assert!(
            rendered.contains("unittests src/lib.rs (svc_01)"),
            "{rendered}"
        );
        assert!(
            rendered.contains("unittests src/lib.rs (svc_06)"),
            "{rendered}"
        );
        assert!(!rendered.contains("svc_17"), "{rendered}");
        assert!(!rendered.contains("ran no tests"), "{rendered}");
        // Substantial byte reduction vs raw output.
        assert!(
            rendered.len() * 6 < raw_bytes,
            "expected >83% byte reduction (raw={raw_bytes}, compact={}):\n{rendered}",
            rendered.len()
        );
    }

    #[test]
    fn repeated_stderr_compiler_warnings_group_while_keeping_errors_and_failing_test_clear() {
        let mut err = String::from("   Compiling billing v0.1.0 (/work/billing)\n");
        // 25 dead_code warnings (only first emits `= note: #[warn(dead_code)]`, like real rustc).
        for i in 0..25 {
            let line_no = 10 + i * 5;
            let file = if i % 2 == 0 {
                "src/engine.rs"
            } else {
                "src/ledger.rs"
            };
            err.push_str(&format!(
                "warning: function `unused_fn_{i:02}` is never used\n \
                  --> {file}:{line_no}:4\n  \
                   |\n\
                 {line_no} | fn unused_fn_{i:02}() {{}}\n  \
                   |    ^^^^^^^^^^^^\n"
            ));
            if i == 0 {
                err.push_str("  |\n  = note: `#[warn(dead_code)]` on by default\n");
            }
            err.push('\n');
        }
        // 15 unused_variables warnings (only first emits `= note: #[warn(unused_variables)]`).
        for i in 0..15 {
            let line_no = 20 + i * 4;
            err.push_str(&format!(
                "warning: unused variable: `tmp_{i:02}`\n \
                  --> src/calc.rs:{line_no}:9\n  \
                   |\n\
                 {line_no} |     let tmp_{i:02} = compute();\n  \
                   |         ^^^^^^ help: if this is intentional, prefix it with an underscore: `_tmp_{i:02}`\n"
            ));
            if i == 0 {
                err.push_str("  |\n  = note: `#[warn(unused_variables)]` on by default\n");
            }
            err.push('\n');
        }
        err.push_str(concat!(
            "warning: `billing` (lib test) generated 40 warnings (run `cargo fix --lib -p billing --tests` to apply 15 suggestions)\n",
            "    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.85s\n",
            "     Running unittests src/lib.rs (/work/target/debug/deps/billing-11223344)\n",
            "     Running tests/checkout.rs (/work/target/debug/deps/checkout-55667788)\n",
            "error: test failed, to rerun pass `--test checkout`\n",
        ));

        let raw_bytes = FAILING.len() + err.len();

        // Full pipeline via `summary::Parser` verifies stderr coverage + crystal-clear failure.
        let mut parser = crate::summary::Parser::new("cargo test", None);
        for (i, line) in FAILING.split_inclusive('\n').enumerate() {
            parser.observe(line, i + 1);
        }
        for (i, line) in err.split_inclusive('\n').enumerate() {
            parser.observe_stderr(line, i + 1);
        }
        let summary = parser.finish();
        let cargo = summary.cargo.as_ref().expect("cargo totals");
        assert!(
            cargo.stderr,
            "grouped warnings + verbatim error must cover stderr so raw warnings are suppressed"
        );
        let rendered = summary.render(None, 101).expect("rendered report");

        // Failing test + assertion diff stay crystal clear at the top.
        assert!(
            rendered.starts_with(
                "1 reported failing test(s)\n1 test(s): total_includes_fee tests/checkout.rs:11:5: \
                 assertion `left == right` failed left: 106 right: 105 [stdout:20-23]\n"
            ),
            "{rendered}"
        );
        // Repetitive warnings collapse into 2 grouped lines with file:line lists & [stderr:A-B].
        assert!(
            rendered.contains("stderr: 40 compiler warning(s) in 2 group(s) [stderr:"),
            "{rendered}"
        );
        assert!(
            rendered.contains(
                "  warning dead_code ×25: src/engine.rs:10, src/ledger.rs:15, src/engine.rs:20, src/ledger.rs:25 (+21 more) [stderr:"
            ),
            "{rendered}"
        );
        assert!(
            rendered.contains(
                "  warning unused_variables ×15: src/calc.rs:20, src/calc.rs:24, src/calc.rs:28, src/calc.rs:32 (+11 more) [stderr:"
            ),
            "{rendered}"
        );
        // Cargo error stays verbatim.
        assert!(
            rendered.contains("  error: test failed, to rerun pass `--test checkout`\n"),
            "{rendered}"
        );
        // Massive byte savings over raw stderr warning flood + stdout.
        assert!(
            rendered.len() * 8 < raw_bytes,
            "expected >87% byte reduction (raw={raw_bytes}, compact={}):\n{rendered}",
            rendered.len()
        );

        // Also verify real `error[E0308]:` compiler errors mixed with warnings stay 100% verbatim.
        let mut err_with_compile_error = err.clone();
        err_with_compile_error.push_str(concat!(
            "error[E0308]: mismatched types\n",
            "  --> src/tax.rs:42:18\n",
            "   |\n",
            "42 |     let rate: u32 = \"0.20\";\n",
            "   |               ---   ^^^^^^ expected `u32`, found `&str`\n",
            "   |               |\n",
            "   |               expected due to this\n",
            "\n",
            "error: could not compile `billing` (bin \"demo\") due to 1 previous error\n",
        ));
        let with_err = totals(&[
            (FAILING, Stream::Stdout),
            (&err_with_compile_error, Stream::Stderr),
        ])
        .unwrap();
        assert!(with_err.stderr);
        let rendered_err = with_err.render();
        for expected in [
            "error[E0308]: mismatched types",
            "  --> src/tax.rs:42:18",
            "42 |     let rate: u32 = \"0.20\";",
            "expected `u32`, found `&str`",
            "expected due to this",
            "error: could not compile `billing` (bin \"demo\") due to 1 previous error",
            "warning dead_code ×25:",
            "warning unused_variables ×15:",
        ] {
            assert!(
                rendered_err.contains(expected),
                "missing `{expected}` in:\n{rendered_err}"
            );
        }
    }

    #[test]
    fn twelve_tempdir_and_hex_failures_collapse_into_one_root_cause_preserving_real_message() {
        let tempdir_paths = [
            "/tmp/.tmpAb12Cd/workspace/config.toml",
            "/tmp/.tmpEf34Gh/workspace/config.toml",
            "/tmp/.tmpIj56Kl/workspace/config.toml",
            "/tmp/.tmpMn78Op/workspace/config.toml",
            "/var/tmp/ci-runner/tmp112233/workspace/config.toml",
            "/var/tmp/ci-runner/tmp445566/workspace/config.toml",
            "/var/tmp/justless-suite/.tmpQr90St/workspace/config.toml",
            "/var/tmp/.tmpUv12Wx/workspace/config.toml",
            "/private/var/folders/2z/9k12ab34_56/T/.tmpYz34Ab/workspace/config.toml",
            "/private/var/folders/ab/cdef987654/T/.tmpCd56Ef/workspace/config.toml",
            "/var/folders/ab/cdef987654/T/tmp778899/workspace/config.toml",
            "/tmp/.tmpGh78Ij/workspace/config.toml",
        ];
        let hex_addrs = [
            "0x7f8a12345678",
            "0x7f8a12349999",
            "0x7f8a88776655",
            "0x00007ffd5e8a1c00",
            "0x55aabbccdd00",
            "0x55aabbccdd10",
            "0x7fff00112233",
            "0x7fff44556677",
            "0x104a8c000",
            "0x104a8c040",
            "0xdeadbeef0001",
            "0xdeadbeef0002",
        ];

        let mut out = String::from("\nrunning 12 tests\n");
        for i in 1..=12 {
            out.push_str(&format!("test sync_case_{i:02} ... FAILED\n"));
        }
        out.push_str("\nfailures:\n\n");
        for i in 0..12 {
            let n = i + 1;
            out.push_str(&format!(
                "---- sync_case_{n:02} stdout ----\n\
                 thread 'sync_case_{n:02}' ({tid}) panicked at tests/integration.rs:42:5:\n\
                 assertion `left == right` failed: handle {addr} mismatch\n  \
                   left: \"{path}\"\n \
                  right: \"expected/config.toml\"\n\
                 note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace\n\n",
                tid = 10000 + n,
                addr = hex_addrs[i],
                path = tempdir_paths[i],
            ));
        }
        out.push_str("\nfailures:\n");
        for i in 1..=12 {
            out.push_str(&format!("    sync_case_{i:02}\n"));
        }
        out.push_str(
            "\ntest result: FAILED. 0 passed; 12 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.24s\n",
        );

        let err = concat!(
            "   Compiling app v0.1.0 (/work/app)\n",
            "    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.40s\n",
            "     Running tests/integration.rs (/work/target/debug/deps/integration-aabbccdd)\n",
            "error: test failed, to rerun pass `--test integration`\n",
        );

        let raw_bytes = out.len() + err.len();

        // Exercise the full `summary::Parser` -> `Summary::render` path!
        let mut parser = crate::summary::Parser::new("cargo test", None);
        for (i, line) in out.split_inclusive('\n').enumerate() {
            parser.observe(line, i + 1);
        }
        for (i, line) in err.split_inclusive('\n').enumerate() {
            parser.observe_stderr(line, i + 1);
        }
        let summary = parser.finish();
        let rendered = summary.render(None, 101).expect("rendered report");

        // All 12 failures collapse into ONE grouped root cause (`12 test(s): ...`).
        assert!(
            rendered.starts_with("12 reported failing test(s)\n"),
            "{rendered}"
        );
        assert!(
            rendered.contains(
                "12 test(s): sync_case_01 tests/integration.rs:42:5: \
                 assertion `left == right` failed: handle 0x7f8a12345678 mismatch \
                 left: \"/tmp/.tmpAb12Cd/workspace/config.toml\" \
                 right: \"expected/config.toml\" [stdout:"
            ),
            "{rendered}"
        );
        // Representative message is kept verbatim — placeholder tokens never leak into output.
        assert!(!rendered.contains("<tmp>"), "{rendered}");
        assert!(!rendered.contains("0x<addr>"), "{rendered}");
        // Only 1 grouped assertion block (not 12!).
        assert_eq!(
            rendered.matches("assertion `left == right` failed").count(),
            1,
            "{rendered}"
        );
        // All 12 failing test names and their `[stdout:A-B]` pointers are preserved.
        for i in 1..=12 {
            let name = format!("sync_case_{i:02}");
            assert!(rendered.contains(&name), "missing {name} in:\n{rendered}");
            if i > 1 {
                assert!(
                    rendered.contains(&format!("  {name} [stdout:")),
                    "missing pointer for {name} in:\n{rendered}"
                );
            }
        }
        assert!(
            rendered.contains(
                "test result: FAILED. 0 passed; 12 failed; 0 ignored · 1 test binaries\n"
            ),
            "{rendered}"
        );
        // Strong byte reduction vs raw output.
        assert!(
            rendered.len() * 3 < raw_bytes,
            "expected >66% byte reduction (raw={raw_bytes}, compact={}):\n{rendered}",
            rendered.len()
        );

        // Rerun diffing via `Summary::render(Some(...))` stays intact and omits duplicate failure blocks.
        let mut rerun_parser = crate::summary::Parser::new("cargo test", None);
        for (i, line) in out.split_inclusive('\n').enumerate() {
            rerun_parser.observe(line, i + 1);
        }
        for (i, line) in err.split_inclusive('\n').enumerate() {
            rerun_parser.observe_stderr(line, i + 1);
        }
        let rerun = rerun_parser.finish();
        let delta = rerun.render(Some(("run-1", &summary)), 101).expect("rerun");
        assert!(
            delta.contains("Compared with run-1:\nIndexed items unchanged"),
            "{delta}"
        );
        assert!(
            delta.contains(
                "test result: FAILED. 0 passed; 12 failed; 0 ignored · 1 test binaries\n"
            ),
            "{delta}"
        );
        assert!(!delta.contains("12 test(s):"), "{delta}");

        // Nextest also groups repeated TempDir/hex failures and preserves verbatim representative output
        // plus exact failing count in `Summary::headline()`.
        let mut nx = String::from("    Starting 12 tests across 1 binary\n");
        for i in 0..12 {
            let n = i + 1;
            nx.push_str(&format!(
                "        FAIL [   0.012s] app::integration sync_case_{n:02}\n\
                 --- STDERR:              app::integration sync_case_{n:02} ---\n\
                 thread 'sync_case_{n:02}' ({tid}) panicked at tests/integration.rs:42:5:\n\
                 assertion `left == right` failed: handle {addr} mismatch\n  \
                   left: \"{path}\"\n \
                  right: \"expected/config.toml\"\n\
                 note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace\n",
                tid = 20000 + n,
                addr = hex_addrs[i],
                path = tempdir_paths[i],
            ));
        }
        nx.push_str(
            "------------\n     Summary [   0.350s] 12 tests run: 0 passed, 12 failed, 0 skipped\n",
        );
        let nx_totals = nextest_totals(&[(&nx, Stream::Stderr)]).unwrap();
        assert_eq!(nx_totals.nextest_failures.len(), 12);
        let nx_rendered = nx_totals.render();
        assert!(
            nx_rendered.starts_with("12 reported failing test(s)\n"),
            "{nx_rendered}"
        );
        assert!(
            nx_rendered.contains("12 test(s): FAIL app::integration sync_case_01 [stderr:"),
            "{nx_rendered}"
        );
        assert!(
            nx_rendered.contains("left: \"/tmp/.tmpAb12Cd/workspace/config.toml\""),
            "{nx_rendered}"
        );
        assert_eq!(
            nx_rendered
                .matches("assertion `left == right` failed")
                .count(),
            1,
            "{nx_rendered}"
        );
        assert!(!nx_rendered.contains("<tmp>"), "{nx_rendered}");
        assert!(
            nx_rendered.len() * 3 < nx.len(),
            "expected >66% nextest byte reduction (raw={}, compact={}):\n{nx_rendered}",
            nx.len(),
            nx_rendered.len()
        );
    }

    #[test]
    fn distinct_files_and_short_hex_constants_do_not_falsely_merge() {
        assert_eq!(
            normalize_root_cause("missing /tmp/.tmpAb12Cd/alpha.txt at 0x7f8a12345678"),
            "missing <tmp>/alpha.txt at 0x<addr>"
        );
        assert_ne!(
            normalize_root_cause("missing /tmp/.tmpAb12Cd/alpha.txt"),
            normalize_root_cause("missing /tmp/.tmpEf34Gh/beta.txt")
        );
        assert_ne!(
            normalize_root_cause("expected 0x01 got 0x02"),
            normalize_root_cause("expected 0x01 got 0x03")
        );
        assert_ne!(
            normalize_root_cause("failed at /tmp/fixed_a/out.txt"),
            normalize_root_cause("failed at /tmp/fixed_b/out.txt")
        );
    }

    #[test]
    fn nextest_doctest_and_backtrace_panics_pin_source_location_with_ansi_parity() {
        use std::borrow::Cow;
        // Zero-alloc ANSI fast path check.
        assert!(matches!(
            strip_ansi_cow("running 3 tests"),
            Cow::Borrowed(_)
        ));
        assert!(matches!(
            strip_ansi_cow("\x1b[31mFAILED\x1b[0m"),
            Cow::Owned(ref s) if s == "FAILED"
        ));

        // Tight-budget location pinning never truncates away `src/...:line:col`.
        let long_single_line = format!(
            "'{}', src/config/loader.rs:88:17",
            "expected valid schema field ".repeat(12)
        );
        let pinned = short_preserving_loc(
            &long_single_line,
            120,
            extract_rust_location(&long_single_line),
        );
        assert!(pinned.len() <= 120, "len={}: {pinned}", pinned.len());
        assert!(
            pinned.contains("src/config/loader.rs:88:17"),
            "panic location must survive tight cap: {pinned}"
        );

        // 1. `cargo nextest run` with ANSI colors, `note:` in STDOUT before STDERR panic,
        //    `RUST_BACKTRACE=1` where panic site is in `library/core` and workspace site is in backtrace,
        //    plus a second failure with an oversized single-line panic message.
        let build_nx = |colored: bool| -> String {
            let (red, bold, reset) = if colored {
                ("\x1b[31m", "\x1b[1m", "\x1b[0m")
            } else {
                ("", "", "")
            };
            format!(
                "    Starting 4 tests across 1 binary\n\
                 {red}        FAIL{reset} [   0.025s] billing::engine calculates_tax\n\
                 --- STDOUT:              billing::engine calculates_tax ---\n\
                 note: using synthetic fixture catalog\n\
                 --- STDERR:              billing::engine calculates_tax ---\n\
                 {bold}thread 'engine::calculates_tax' panicked at /rustc/abcdef/library/core/src/panicking.rs:220:5:{reset}\n\
                 index out of bounds: the len is 2 but the index is 5\n\
                 stack backtrace:\n\
                    0: rust_begin_unwind\n\
                              at /rustc/abcdef/library/std/src/panicking.rs:665:5\n\
                    1: core::panicking::panic_bounds_check\n\
                              at /rustc/abcdef/library/core/src/panicking.rs:280:5\n\
                    2: billing::engine::tax_bracket\n\
                              at ./src/engine/billing.rs:142:9\n\
                    3: billing::engine::tests::calculates_tax\n\
                              at ./src/engine/billing.rs:310:14\n\
                 {red}        FAIL{reset} [   0.019s] billing::config loads_schema\n\
                 --- STDERR:              billing::config loads_schema ---\n\
                 thread 'workspace::deeply::nested::billing_service::config_loader::loads_schema' panicked at {long_single_line}\n\
                 stack backtrace:\n\
                    0: rust_begin_unwind\n\
                              at /rustc/abcdef/library/std/src/panicking.rs:665:5\n\
                 ------------\n\
                      Summary [   0.090s] 4 tests run: 2 passed, 2 failed, 0 skipped\n"
            )
        };

        let nx_plain = nextest_totals(&[(&build_nx(false), Stream::Stderr)])
            .expect("plain nextest totals")
            .render();
        let nx_ansi = nextest_totals(&[(&build_nx(true), Stream::Stderr)])
            .expect("ansi nextest totals")
            .render();
        assert_eq!(nx_plain, nx_ansi);
        assert!(
            nx_plain.contains("src/engine/billing.rs:142:9"),
            "workspace frame from RUST_BACKTRACE=1 must be pinned:\n{nx_plain}"
        );
        assert!(
            nx_plain.contains("src/config/loader.rs:88:17"),
            "long single-line panic location must stay pinned:\n{nx_plain}"
        );
        assert!(
            !nx_plain.contains("rust_begin_unwind"),
            "backtrace noise must not bloat report:\n{nx_plain}"
        );

        // 2. Workspace doc-test failures with `RUST_BACKTRACE=1` (two failing doc-tests sharing
        //    the same root cause with tempdir variance -> grouped with pinned `crates/core/src/lib.rs:30:9`).
        let doc_out = "\
\nrunning 2 tests\n\
test crates/core/src/lib.rs - parse_a (line 20) ... FAILED\n\
test crates/core/src/lib.rs - parse_b (line 45) ... FAILED\n\
\nfailures:\n\n\
---- crates/core/src/lib.rs - parse_a (line 20) stdout ----\n\
Test executable failed (exit status: 101).\n\n\
stderr:\n\
thread 'main' panicked at crates/core/src/lib.rs:30:9:\n\
failed to load /tmp/.tmpAa11Bb/cfg.toml: invalid header\n\
stack backtrace:\n\
   0: rust_begin_unwind\n\
             at /rustc/abcdef/library/std/src/panicking.rs:665:5\n\
   1: rust_out::main\n\
             at ./crates/core/src/lib.rs:30:9\n\n\
---- crates/core/src/lib.rs - parse_b (line 45) stdout ----\n\
Test executable failed (exit status: 101).\n\n\
stderr:\n\
thread 'main' panicked at crates/core/src/lib.rs:30:9:\n\
failed to load /tmp/.tmpCc22Dd/cfg.toml: invalid header\n\
stack backtrace:\n\
   0: rust_begin_unwind\n\
             at /rustc/abcdef/library/std/src/panicking.rs:665:5\n\
   1: rust_out::main\n\
             at ./crates/core/src/lib.rs:30:9\n\n\
failures:\n\
    crates/core/src/lib.rs - parse_a (line 20)\n\
    crates/core/src/lib.rs - parse_b (line 45)\n\n\
test result: FAILED. 0 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.42s\n";
        let doc_err = "\x1b[1m\x1b[32m   Doc-tests\x1b[0m core\n\
            \x1b[1m\x1b[31merror\x1b[0m: doctest failed, to rerun pass `-p core --doc`\n";

        let doc_totals = totals(&[(doc_out, Stream::Stdout), (doc_err, Stream::Stderr)])
            .expect("workspace doc-test totals");
        let doc_rendered = doc_totals.render();
        assert!(
            doc_rendered.contains("2 test(s): crates/core/src/lib.rs - parse_a (line 20)"),
            "{doc_rendered}"
        );
        assert!(
            doc_rendered.contains("crates/core/src/lib.rs:30:9"),
            "{doc_rendered}"
        );
        assert!(
            doc_rendered.contains("0 passed, 2 failed  doc-tests core [stdout:"),
            "{doc_rendered}"
        );
        assert!(
            !doc_rendered.contains("rust_begin_unwind"),
            "{doc_rendered}"
        );
    }

    #[test]
    fn should_panic_did_not_panic_note_preserved_in_nextest_and_grouped_cargo_test() {
        // 1. `cargo nextest run` with a failing `#[should_panic]` test.
        let nx = "\
    Starting 2 tests across 1 binary
        PASS [   0.002s] billing::tests ok_case
        FAIL [   0.004s] billing::tests rejects_negative_amount
--- STDOUT:              billing::tests rejects_negative_amount ---
note: test did not panic as expected
------------
     Summary [   0.010s] 2 tests run: 1 passed, 1 failed, 0 skipped
";
        let nx_rendered = nextest_totals(&[(nx, Stream::Stderr)])
            .expect("nextest should_panic totals")
            .render();
        assert!(
            nx_rendered.contains("note: test did not panic as expected"),
            "nextest must preserve should_panic failure note:\n{nx_rendered}"
        );

        // 2. Grouped `cargo test` where a shared normalized panic activates grouping alongside
        //    failing `#[should_panic]` tests.
        let out = "\
\nrunning 4 tests
test panics_temp_a ... FAILED
test panics_temp_b ... FAILED
test should_panic_a ... FAILED
test should_panic_b ... FAILED

failures:

---- panics_temp_a stdout ----
thread 'panics_temp_a' panicked at src/lib.rs:12:5:
missing file /tmp/.tmpAa11Bb/config.toml
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace

---- panics_temp_b stdout ----
thread 'panics_temp_b' panicked at src/lib.rs:12:5:
missing file /tmp/.tmpCc22Dd/config.toml
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace

---- should_panic_a stdout ----
note: test did not panic as expected

---- should_panic_b stdout ----
note: test did not panic as expected

failures:
    panics_temp_a
    panics_temp_b
    should_panic_a
    should_panic_b

test result: FAILED. 0 passed; 4 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.05s
";
        let err = "     Running unittests src/lib.rs (target/debug/deps/billing-11223344)\n";
        let grouped = totals(&[(out, Stream::Stdout), (err, Stream::Stderr)])
            .expect("grouped cargo test totals")
            .render();
        assert!(
            grouped.contains("2 test(s): should_panic_a note: test did not panic as expected"),
            "grouped cargo test must preserve should_panic failure reason:\n{grouped}"
        );
        assert!(
            !grouped.contains("RUST_BACKTRACE=1"),
            "backtrace hint must still be excluded:\n{grouped}"
        );
    }

    #[test]
    fn nextest_signals_aborts_leaks_and_retries_are_judged_by_the_last_attempt() {
        assert_eq!(
            nextest_status("TRY 2 PASS [   0.002s] demo tests::flaky"),
            Some(NextestStatus {
                status: "PASS",
                failed: false,
                skipped: false,
                target: "demo tests::flaky"
            })
        );
        assert_eq!(
            nextest_failure("SIGABRT [   0.004s] (2/2) demo tests::broken"),
            Some(("SIGABRT", "demo tests::broken"))
        );
        assert!(
            nextest_status("TRY 2 SEGV [   0.004s] demo tests::crash").is_some_and(|s| s.failed)
        );
        assert!(nextest_status("SKIP [         ] demo tests::ignored").is_some_and(|s| s.skipped));
        for line in [
            "SIGHUP [server] reloading config",
            "ABORT [main] shutting down",
            "SLOW [> 60.000s] demo tests::slow",
            "TERMINATING [>  2.000s] demo tests::slow",
            "Summary [   0.120s] 7 tests run: 3 passed",
            "SIG [   0.1s] demo tests::x",
            "ERROR [main] connection refused",
        ] {
            assert_eq!(nextest_status(line), None, "{line}");
        }
        let err = "    Starting 7 tests across 1 binary
        PASS [   0.003s] demo tests::ok
     SIGSEGV [   0.010s] demo tests::segfault
       ABORT [   0.011s] demo tests::aborts
   LEAK-FAIL [   0.104s] demo tests::leaky
        LEAK [   0.103s] demo tests::leaks_but_passes
  TRY 1 FAIL [   0.003s] demo tests::flaky
  TRY 2 PASS [   0.002s] demo tests::flaky
  TRY 1 FAIL [   0.004s] demo tests::broken
     SIGABRT [   0.004s] (2/2) demo tests::broken
------------
     Summary [   0.120s] 7 tests run: 3 passed (1 flaky, 1 leaky), 4 failed, 0 skipped
     SIGSEGV [   0.010s] demo tests::segfault
       ABORT [   0.011s] demo tests::aborts
   LEAK-FAIL [   0.104s] demo tests::leaky
     SIGABRT [   0.004s] (2/2) demo tests::broken
error: test run failed
";
        let rendered = nextest_totals(&[(err, Stream::Stderr)]).unwrap().render();
        for failed in [
            "tests::segfault",
            "tests::aborts",
            "tests::leaky",
            "tests::broken",
        ] {
            assert!(rendered.contains(failed), "{failed}: {rendered}");
        }
        for passed in ["tests::ok", "tests::flaky", "tests::leaks_but_passes"] {
            assert!(!rendered.contains(passed), "{passed}: {rendered}");
        }
        assert!(rendered.contains("SIGSEGV"), "{rendered}");
    }

    #[test]
    fn nextest_output_of_a_passing_test_is_not_a_failure() {
        // `--success-output immediate` prints a passing test's output after its
        // `PASS` line, under the same headers as a failure's.
        let err = "\
    Starting 2 tests across 1 binary
        PASS [   0.003s] demo tests::ok
--- STDOUT:              demo tests::ok ---

running 1 test
test tests::ok ... ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 0.00s

--- STDERR:              demo tests::ok ---
connecting to fixture db
        FAIL [   0.004s] demo tests::always
--- STDOUT:              demo tests::always ---

running 1 test
test tests::always ... FAILED

--- STDERR:              demo tests::always ---
thread 'tests::always' panicked at src/lib.rs:12:9:
always broken
------------
     Summary [   0.012s] 2 tests run: 1 passed, 1 failed, 0 skipped
        FAIL [   0.004s] demo tests::always
error: test run failed
";
        let rendered = nextest_totals(&[(err, Stream::Stderr)]).unwrap().render();
        assert!(!rendered.contains("tests::ok"), "{rendered}");
        assert!(rendered.contains("tests::always"), "{rendered}");
        assert!(rendered.contains("always broken"), "{rendered}");
    }

    #[test]
    fn passing_cargo_test_collapses_bulky_unmerged_stdout_noise() {
        let mut out = String::from(OUT);
        for i in 0..30 {
            if i == 15 {
                out.push_str("ERROR fixture deadlock simulated\n");
            } else {
                out.push_str(&format!("fixture log line {i}\n"));
            }
        }
        let rendered = totals(&[(&out, Stream::Stdout), (ERR, Stream::Stderr)])
            .unwrap()
            .render();
        assert!(
            rendered.contains("stdout: 30 other line(s) [stdout:"),
            "{rendered}"
        );
        assert!(
            !rendered.contains("ERROR fixture deadlock simulated"),
            "passing test stdout noise should collapse:\n{rendered}"
        );
    }

    #[test]
    fn pretty_assertions_insta_and_multiline_assert_eq_diffs_are_preserved_in_cargo_and_nextest() {
        // 1. `pretty_assertions` with blank line and unchanged context fields before `<` / `>`.
        let pretty_out = "\
\nrunning 1 test
test config::tests::loads_defaults ... FAILED

failures:

---- config::tests::loads_defaults stdout ----
thread 'config::tests::loads_defaults' panicked at src/config.rs:42:5:
assertion failed: `(left == right)`

Diff < left / right > :
 Config {
     host: \"localhost\",
     tls: true,
     retries: 3,
     pool_size: 16,
     region: \"us-east-1\",
<    port: 8080,
>    port: 9090,
     timeout_ms: 5000,
 }

note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace


failures:
    config::tests::loads_defaults

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s
";
        let pretty_err = "     Running unittests src/lib.rs (target/debug/deps/app-11223344)\n";
        let mut parser = crate::summary::Parser::new("cargo test", None);
        for (i, line) in pretty_out.split_inclusive('\n').enumerate() {
            parser.observe(line, i + 1);
        }
        for (i, line) in pretty_err.split_inclusive('\n').enumerate() {
            parser.observe_stderr(line, i + 1);
        }
        let pretty_rendered = parser.finish().render(None, 101).unwrap();
        assert!(
            pretty_rendered.contains("Diff < left / right > :")
                && pretty_rendered.contains("<    port: 8080,")
                && pretty_rendered.contains(">    port: 9090,")
                && pretty_rendered.contains("[stdout:8-19]"),
            "pretty_assertions diff must be pinned with exact line range:\n{pretty_rendered}"
        );

        // 2. `insta` snapshot mismatch printed BEFORE `panicked at` (real insta order!).
        let insta_out = "\
\nrunning 1 test
test invoice::tests::renders_summary ... FAILED

failures:

---- invoice::tests::renders_summary stdout ----
━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
Snapshot Summary:
Snapshot file: src/snapshots/app__invoice_summary.snap
Snapshot: invoice_summary
Source: src/invoice.rs:88
──────────────────────────────────────────────────
Expression: render(&invoice)
──────────────────────────────────────────────────
-old snapshot
+new results
────────────┬─────────────────────────────────────
    0     0 │ Invoice #1001
    1       │-Total: $105.00
          1 │+Total: $106.00
    2     2 │ Status: paid
────────────┴─────────────────────────────────────
To update snapshots run `cargo insta review`
Stopped on the first failure. Run `cargo insta test` to run all snapshots.

thread 'invoice::tests::renders_summary' panicked at src/invoice.rs:88:9:
snapshot assertion for 'invoice_summary' failed in line 88
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace


failures:
    invoice::tests::renders_summary

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.02s
";
        let insta_rendered = totals(&[(insta_out, Stream::Stdout), (pretty_err, Stream::Stderr)])
            .unwrap()
            .render();
        assert!(
            insta_rendered.contains("snapshot assertion for 'invoice_summary' failed in line 88")
                && insta_rendered
                    .contains("Snapshot file: src/snapshots/app__invoice_summary.snap")
                && insta_rendered.contains("1 │-Total: $105.00")
                && insta_rendered.contains("1 │+Total: $106.00")
                && !insta_rendered.contains("━━━━"),
            "insta snapshot diff must pin file and changed lines without box borders:\n{insta_rendered}"
        );

        // 3. Multi-line `assert_eq!` with large pretty-printed struct where field 7 differs.
        let eq_out = "\
\nrunning 1 test
test checkout::tests::order_totals ... FAILED

failures:

---- checkout::tests::order_totals stdout ----
thread 'checkout::tests::order_totals' panicked at tests/checkout.rs:25:5:
assertion `left == right` failed
  left: Order {
    id: 42,
    currency: \"USD\",
    customer: \"acme\",
    region: \"us-east\",
    tax_exempt: false,
    total_cents: 10600,
}
 right: Order {
    id: 42,
    currency: \"USD\",
    customer: \"acme\",
    region: \"us-east\",
    tax_exempt: false,
    total_cents: 10500,
}
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace


failures:
    checkout::tests::order_totals

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s
";
        let eq_rendered = totals(&[(eq_out, Stream::Stdout), (pretty_err, Stream::Stderr)])
            .unwrap()
            .render();
        assert!(
            eq_rendered.contains("left: Order {")
                && eq_rendered.contains("total_cents: 10600,")
                && eq_rendered.contains("right: Order {")
                && eq_rendered.contains("total_cents: 10500,"),
            "multi-line assert_eq! must capture diverging left/right fields:\n{eq_rendered}"
        );

        // 4. All three multi-line diff styles also work in `cargo nextest`.
        let nx = "\
    Starting 3 tests across 1 binary
        FAIL [   0.010s] app::unit config::tests::loads_defaults
--- STDERR:              app::unit config::tests::loads_defaults ---
thread 'config::tests::loads_defaults' panicked at src/config.rs:42:5:
assertion failed: `(left == right)`

Diff < left / right > :
 Config {
     host: \"localhost\",
<    port: 8080,
>    port: 9090,
 }
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace
        FAIL [   0.014s] app::unit invoice::tests::renders_summary
--- STDOUT:              app::unit invoice::tests::renders_summary ---
Snapshot Summary:
Snapshot file: src/snapshots/app__invoice_summary.snap
Source: src/invoice.rs:88
────────────┬─────────────────────────────────────
    0     0 │ Invoice #1001
    1       │-Total: $105.00
          1 │+Total: $106.00
────────────┴─────────────────────────────────────
--- STDERR:              app::unit invoice::tests::renders_summary ---
thread 'invoice::tests::renders_summary' panicked at src/invoice.rs:88:9:
snapshot assertion for 'invoice_summary' failed in line 88
        FAIL [   0.011s] app::unit checkout::tests::order_totals
--- STDERR:              app::unit checkout::tests::order_totals ---
thread 'checkout::tests::order_totals' panicked at tests/checkout.rs:25:5:
assertion `left == right` failed
  left: Order {
    id: 42,
    total_cents: 10600,
}
 right: Order {
    id: 42,
    total_cents: 10500,
}
------------
     Summary [   0.045s] 3 tests run: 0 passed, 3 failed, 0 skipped
";
        let nx_rendered = nextest_totals(&[(nx, Stream::Stderr)]).unwrap().render();
        for expected in [
            "Diff < left / right > :",
            "<    port: 8080,",
            ">    port: 9090,",
            "Snapshot file: src/snapshots/app__invoice_summary.snap",
            "1 │-Total: $105.00",
            "1 │+Total: $106.00",
            "total_cents: 10600,",
            "total_cents: 10500,",
        ] {
            assert!(
                nx_rendered.contains(expected),
                "nextest missing `{expected}`:\n{nx_rendered}"
            );
        }
    }

    #[test]
    fn doctest_compile_runtime_should_panic_and_compile_fail_pin_location_and_cause() {
        let out = "\
\nrunning 4 tests
test src/lib.rs - foo (line 42) - compile ... FAILED
test src/lib.rs - bar (line 60) ... FAILED
test src/lib.rs - divide (line 75) ... FAILED
test src/lib.rs - bad_api (line 90) ... FAILED

failures:

---- src/lib.rs - foo (line 42) stdout ----
error[E0425]: cannot find value `missing_ident` in this scope
 --> src/lib.rs:44:5
  |
4 |     missing_ident();
  |     ^^^^^^^^^^^^^ not found in this scope

error: aborting due to 1 previous error

Couldn't compile the test.

---- src/lib.rs - bar (line 60) stdout ----
Test executable failed (exit status: 101).

stderr:
thread 'main' panicked at src/lib.rs:63:5:
assertion `left == right` failed
  left: 10
 right: 20
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace

---- src/lib.rs - divide (line 75) stdout ----
Test executable succeeded, but it was expected to panic!

---- src/lib.rs - bad_api (line 90) stdout ----
Test compiled successfully, but it was expected to fail!


failures:
    src/lib.rs - foo (line 42)
    src/lib.rs - bar (line 60)
    src/lib.rs - divide (line 75)
    src/lib.rs - bad_api (line 90)

test result: FAILED. 0 passed; 4 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.28s
";
        let err = "   Doc-tests demo\nerror: doctest failed, to rerun pass `--doc`\n";
        let rendered = totals(&[(out, Stream::Stdout), (err, Stream::Stderr)])
            .unwrap()
            .render();
        assert!(
            rendered.starts_with("4 reported failing test(s)\n"),
            "{rendered}"
        );
        for expected in [
            "src/lib.rs - foo (line 42) - compile error[E0425]: cannot find value `missing_ident` in this scope (at src/lib.rs:44:5) [stdout:11-12]",
            "src/lib.rs - bar (line 60) src/lib.rs:63:5: assertion `left == right` failed left: 10 right: 20 [stdout:25-28]",
            "src/lib.rs - divide (line 75) Test executable succeeded, but it was expected to panic! [stdout:32]",
            "src/lib.rs - bad_api (line 90) Test compiled successfully, but it was expected to fail! [stdout:35]",
            "0 passed, 4 failed  doc-tests demo [stdout:",
        ] {
            assert!(
                rendered.contains(expected),
                "missing `{expected}` in:\n{rendered}"
            );
        }
        assert!(
            !rendered.contains("aborting due to 1 previous error"),
            "closing aborting noise should not pollute doctest cause:\n{rendered}"
        );
    }

    #[test]
    fn nextest_timeout_sigsegv_abort_leak_and_retry_brackets_pin_exact_links() {
        // `PASS [retry 1/2]` and `PASS [ 0.002s] [retry 1/2]` parse cleanly as flaky passes.
        assert_eq!(
            nextest_status("PASS [retry 1/2] demo tests::flaky_a"),
            Some(NextestStatus {
                status: "PASS",
                failed: false,
                skipped: false,
                target: "demo tests::flaky_a"
            })
        );
        assert_eq!(
            nextest_status("PASS [   0.002s] [retry 1/2] demo tests::flaky_b"),
            Some(NextestStatus {
                status: "PASS",
                failed: false,
                skipped: false,
                target: "demo tests::flaky_b"
            })
        );
        assert_eq!(
            nextest_failure("EXECFAIL [   0.001s] demo tests::no_exec"),
            Some(("EXECFAIL", "demo tests::no_exec"))
        );

        let err = "\
    Starting 6 tests across 1 binary
        PASS [   0.002s] demo tests::ok
  TRY 1 FAIL [   0.004s] demo tests::flaky_retry
        PASS [retry 1/2] demo tests::flaky_retry
  TRY 1 FAIL [   0.006s] demo tests::escalates_to_segv
     SIGSEGV [   0.009s] (2/2) demo tests::escalates_to_segv
--- STDOUT:              demo tests::escalates_to_segv ---
running 1 test
test tests::escalates_to_segv ... FAILED
--- STDERR:              demo tests::escalates_to_segv ---
AddressSanitizer: SEGV on unknown address 0x000000000000 (src/ffi.rs:77:9)
     TIMEOUT [  60.001s] demo tests::hung_rpc
--- STDERR:              demo tests::hung_rpc ---
waiting for rpc reply on 127.0.0.1:9001
       ABORT [   0.011s] demo tests::aborted
   LEAK-FAIL [   0.104s] demo tests::leaked_child
------------
     Summary [  60.150s] 6 tests run: 2 passed (1 flaky), 4 failed, 1 timed out, 0 skipped
     SIGSEGV [   0.009s] (2/2) demo tests::escalates_to_segv
     TIMEOUT [  60.001s] demo tests::hung_rpc
       ABORT [   0.011s] demo tests::aborted
   LEAK-FAIL [   0.104s] demo tests::leaked_child
";
        let rendered = nextest_totals(&[(err, Stream::Stderr)]).unwrap().render();
        assert!(
            rendered.starts_with("4 reported failing test(s)\n"),
            "{rendered}"
        );
        // `TRY 1 FAIL` upgraded to `SIGSEGV`, libtest stdout boilerplate skipped so ASAN stderr shows.
        assert!(
            rendered.contains("SIGSEGV demo tests::escalates_to_segv [stderr:6-11]"),
            "{rendered}"
        );
        assert!(
            rendered.contains("AddressSanitizer: SEGV on unknown address"),
            "{rendered}"
        );
        assert!(
            !rendered.contains("running 1 test"),
            "libtest stdout boilerplate must not crowd out STDERR diagnostics:\n{rendered}"
        );
        assert!(
            rendered.contains("TIMEOUT demo tests::hung_rpc [stderr:12-14]\n  waiting for rpc reply on 127.0.0.1:9001"),
            "{rendered}"
        );
        assert!(
            rendered.contains("ABORT demo tests::aborted [stderr:15]"),
            "{rendered}"
        );
        assert!(
            rendered.contains("LEAK-FAIL demo tests::leaked_child [stderr:16]"),
            "{rendered}"
        );
        // Flaky test resolved by `PASS [retry 1/2]` is NOT listed as a failure.
        assert!(!rendered.contains("tests::flaky_retry"), "{rendered}");
    }

    #[test]
    fn proptest_counterexamples_stay_verbatim_and_trim_backtrace_boilerplate() {
        let mut out = String::from("\nrunning 22 tests\n");
        for i in 1..=20 {
            out.push_str(&format!("test parser::tests::valid_case_{i:02} ... ok\n"));
        }
        out.push_str(concat!(
            "test parser::tests::roundtrips_config ... FAILED\n",
            "test parser::tests::handles_ranges ... FAILED\n",
            "\nfailures:\n\n",
            "---- parser::tests::roundtrips_config stdout ----\n",
            "proptest: FileFailurePersistence::SourceParallel set, but failed to find lib.rs or main.rs\n",
            "proptest: Saving this and future failures in /repo/proptest-regressions/parser.txt\n",
            "proptest: If this test was run on a CI system, you may wish to add the following line to your copy of the file.\n",
            "cc 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\n\n",
            "thread 'parser::tests::roundtrips_config' panicked at crates/parser/src/lib.rs:142:5:\n",
            "Test failed: assertion `left == right` failed\n",
            "  left: \"a\\nb\"\n",
            " right: \"ab\" at crates/parser/src/lib.rs:145.\n",
            "minimal failing input: input = Config { name: \"\", retries: 0 }\n",
            "\tsuccesses: 42\n",
            "\tlocal rejects: 3\n",
            "\t\t2 times at input must be non-empty\n",
            "\t\t1 times at reserved keyword\n",
            "\tglobal rejects: 0\n\n",
            "note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace\n\n",
            "---- parser::tests::handles_ranges stdout ----\n",
            "thread 'parser::tests::handles_ranges' panicked at crates/parser/src/range.rs:88:1:\n",
            "Test failed: range end must be >= start at crates/parser/src/range.rs:91.\n",
            "minimal failing input: (start, end) = (\n",
            "    10,\n",
            "    3,\n",
            ")\n",
            "\tsuccesses: 11\n",
            "\tlocal rejects: 1\n",
            "\t\t1 times at overflow guard\n",
            "\tglobal rejects: 0\n",
            "stack backtrace:\n",
            "   0: rust_begin_unwind\n",
            "             at /rustc/abcdef/library/std/src/panicking.rs:665:5\n",
            "   1: core::panicking::panic_fmt\n",
            "             at /rustc/abcdef/library/core/src/panicking.rs:75:14\n\n",
            "failures:\n",
            "    parser::tests::roundtrips_config\n",
            "    parser::tests::handles_ranges\n\n",
            "test result: FAILED. 20 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.42s\n",
        ));
        let err = concat!(
            "   Compiling parser v0.1.0 (/repo/crates/parser)\n",
            "    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.61s\n",
            "     Running unittests src/lib.rs (/repo/target/debug/deps/parser-11223344)\n",
            "error: test failed, to rerun pass `--lib`\n",
        );

        let mut parser = crate::summary::Parser::new("cargo test", None);
        for (i, line) in out.split_inclusive('\n').enumerate() {
            parser.observe(line, i + 1);
        }
        for (i, line) in err.split_inclusive('\n').enumerate() {
            parser.observe_stderr(line, i + 1);
        }
        let summary = parser.finish();
        let rendered = summary.render(None, 101).expect("proptest cargo summary");

        assert!(
            rendered.starts_with("2 reported failing test(s)\n"),
            "{rendered}"
        );
        for expected in [
            "1 test(s): parser::tests::roundtrips_config crates/parser/src/lib.rs:142:5: [stdout:34-43]",
            "Test failed: assertion `left == right` failed",
            "left: \"a\\nb\"",
            "right: \"ab\" at crates/parser/src/lib.rs:145.",
            "minimal failing input: input = Config { name: \"\", retries: 0 }",
            "successes: 42",
            "local rejects: 3",
            "2 times at input must be non-empty",
            "1 times at reserved keyword",
            "global rejects: 0",
            "1 test(s): parser::tests::handles_ranges crates/parser/src/range.rs:88:1: [stdout:48-57]",
            "Test failed: range end must be >= start at crates/parser/src/range.rs:91.",
            "minimal failing input: (start, end) = (",
            "10,",
            "3,",
            "successes: 11",
            "local rejects: 1",
            "1 times at overflow guard",
        ] {
            assert!(
                rendered.contains(expected),
                "missing `{expected}` in:\n{rendered}"
            );
        }
        // Boilerplate backtrace hint & stack frames are trimmed cleanly.
        assert!(!rendered.contains("RUST_BACKTRACE=1"), "{rendered}");
        assert!(!rendered.contains("rust_begin_unwind"), "{rendered}");
        assert!(!rendered.contains("FileFailurePersistence"), "{rendered}");
        assert!(
            rendered.len() < out.len() + err.len(),
            "expected strict byte savings: {} >= {}",
            rendered.len(),
            out.len() + err.len()
        );

        // Nextest also pins proptest counterexamples verbatim and trims RUST_BACKTRACE boilerplate.
        let mut nx = String::from("    Starting 12 tests across 1 binary\n");
        for i in 1..=11 {
            nx.push_str(&format!(
                "        PASS [   0.002s] parser::unit valid_case_{i:02}\n"
            ));
        }
        nx.push_str(concat!(
            "        FAIL [   0.041s] parser::unit roundtrips_config\n",
            "--- STDERR:              parser::unit roundtrips_config ---\n",
            "thread 'roundtrips_config' panicked at crates/parser/src/lib.rs:142:5:\n",
            "Test failed: assertion `left == right` failed\n",
            "  left: \"a\\nb\"\n",
            " right: \"ab\" at crates/parser/src/lib.rs:145.\n",
            "minimal failing input: input = Config { name: \"\", retries: 0 }\n",
            "\tsuccesses: 42\n",
            "\tlocal rejects: 3\n",
            "\tglobal rejects: 0\n",
            "note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace\n",
            "------------\n",
            "     Summary [   0.080s] 12 tests run: 11 passed, 1 failed, 0 skipped\n",
        ));
        let nx_rendered = nextest_totals(&[(&nx, Stream::Stderr)]).unwrap().render();
        for expected in [
            "FAIL parser::unit roundtrips_config [stderr:15-22]",
            "Test failed: assertion `left == right` failed",
            "minimal failing input: input = Config { name: \"\", retries: 0 }",
            "successes: 42",
            "local rejects: 3",
            "global rejects: 0",
        ] {
            assert!(
                nx_rendered.contains(expected),
                "nextest missing `{expected}` in:\n{nx_rendered}"
            );
        }
        assert!(!nx_rendered.contains("RUST_BACKTRACE=1"), "{nx_rendered}");
        assert!(nx_rendered.len() < nx.len(), "{nx_rendered}");
    }
}
