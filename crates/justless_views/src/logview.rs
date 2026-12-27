//! Structured container, Kubernetes, JSON/NDJSON (Zap, Pino, Bunyan, Serilog
//! CLEF, OpenTelemetry OTLP), `logfmt`, Rust (`tracing-subscriber`,
//! `env_logger`), Python (`logging`, `uvicorn`, `gunicorn`, `structlog`),
//! standalone HTTP access-log (CLF/Combined/Envoy), and timestamped/syslog log
//! template folding.
//!
//! Collapses repetitive routine log chatter across interleaved services and
//! non-consecutive lines while preserving 100% of distinct errors, warnings,
//! panics, exceptions, and attached multi-runtime stack traces (Node/V8, Python,
//! Java/Kotlin/Scala, Go, Rust, Dart/Flutter, .NET/C#, Ruby/Rails, PHP,
//! Elixir/OTP, Swift/Apple, and native C/C++). Every entry carries exact
//! `[stream:line]` or `[stream:A-B]` archive pointers for lossless recall.
//!
//! Only replaces the ordinary preview when the log is long enough and the
//! folded summary fits within `max_bytes` and saves meaningful space.
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fmt::Write as _;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value};

use justless_core::view_util::{
    StreamRangeTag, any_contains_ascii_ci, any_eq_ascii_ci, contains_ascii_ci, strip_ansi_cow,
    truncate_utf8_cow,
};

/// Minimum total lines before log folding is attempted.
const MIN_LINES: usize = 8;
/// Refuse inputs with absurdly long single lines (matches `capture::SCAN_LINE_LIMIT`).
const MAX_LINE_BYTES: usize = 256 * 1024;
/// Maximum continuation/stack-trace lines kept per error block (head + tail).
const MAX_FRAMES_HEAD: usize = 12;
const MAX_FRAMES_TAIL: usize = 6;
/// Maximum service names listed explicitly in the summary header.
const MAX_HEADER_SERVICES: usize = 5;
/// Maximum display bytes for a single routine pattern template.
const MAX_TEMPLATE_BYTES: usize = 200;
/// Maximum display bytes for a single error/warning header line.
const MAX_ERROR_LINE_BYTES: usize = 420;
/// Maximum display bytes for a single attached stack-trace frame line.
const MAX_FRAME_LINE_BYTES: usize = 240;
/// Maximum display bytes for a single recent-tail line.
const MAX_TAIL_LINE_BYTES: usize = 180;
/// Maximum recent tail lines rendered when budget allows.
const MAX_TAIL_LINES: usize = 3;
/// Cap distinct routine patterns tracked in memory on pathological logs.
const MAX_TRACKED_PATTERNS: usize = 8_192;

static REDACTED_MARKER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\[redacted(?:[:\s][^\]]*)?\]").unwrap());

static K8S_PREFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\[(?:pod|deployment|statefulset|daemonset|job)/([^\]]+)\]\s?(.*)$").unwrap()
});

static KLOG_PREFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^([IWEF])(\d{4})\s+(\d{2}:\d{2}:\d{2}(?:\.\d+)?)\s+(?:0x[0-9a-fA-F]+|\d+)\s+([^\]]+)\]\s?(.*)$",
    )
    .unwrap()
});

// Consume a single separator space after the leading timestamp so indented
// stack-trace lines in `docker logs -t` / `kubectl logs --timestamps` keep
// their indentation intact.
static LEADING_TS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:\[?(\d{4}[-/]\d{2}[-/]\d{2}[T ]\d{2}:\d{2}:\d{2}(?:[.,]\d+)?(?:Z|\s?[+-]\d{2}:?\d{2})?(?:\s+(?:UTC|GMT))?|(?:Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec)\s+\d{1,2}\s+\d{2}:\d{2}:\d{2}|\d{2}/(?:Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec)/\d{4}:\d{2}:\d{2}:\d{2}(?:\s+[+-]\d{4})?|\d{2}:\d{2}:\d{2}(?:[.,]\d+)?)\]?\s)",
    )
    .unwrap()
});

static SYSLOG_UNIT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^([A-Za-z0-9][A-Za-z0-9._-]{0,63})\s+([A-Za-z0-9][A-Za-z0-9_./@-]{0,63})(?:\[(\d+)\])?:\s(.*)$")
        .unwrap()
});

static EXPLICIT_LEVEL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?i)(?:\[\d+\]\s+)?(?:\[\s*|\(\s*|level=|lvl=|severity=)?(TRACE|TRC|DEBUG|DBG|INFO|INF|LOG|NOTICE|WARN|WARNING|WRN|ERROR|ERR|ERRO|FATAL|FATA|CRIT|CRITICAL|PANIC|EMERG|ALERT|SEVERE)(?:\s*\]|\s*\))?(?:[:\s]|$)",
    )
    .unwrap()
});

static HTTP_5XX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?:\b(?:GET|POST|PUT|PATCH|DELETE|HEAD|OPTIONS)\s+\S+(?:\s+HTTP/\d(?:\.\d)?)?"?\s+5\d\d\b|(?i:\b(?:status|status_code|http_status)[=:]\s*5\d\d\b))"#,
    )
    .unwrap()
});

static HTTP_STATUS_SPAN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?:\b(?:GET|POST|PUT|PATCH|DELETE|HEAD|OPTIONS)\s+\S+(?:\s+HTTP/\d(?:\.\d)?)?"?\s+([1-5]\d\d)\b|(?i:\b(?:status|status_code|http_status)[=:]\s*([1-5]\d\d)\b))"#,
    )
    .unwrap()
});

static EXCEPTION_NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?-u)\b[A-Z][A-Za-z0-9_]*(?:Error|Exception|Fault|Failure)\b").unwrap()
});

static GOROUTINE_HEADER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?-u)goroutine\s+[0-9]+\s+\[").unwrap());

static INLINE_TS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?-u)\b(?:[0-9]{4}[-/][0-9]{2}[-/][0-9]{2}[T ][0-9]{2}:[0-9]{2}:[0-9]{2}(?:[.,][0-9]+)?(?:Z|[+-][0-9]{2}:?[0-9]{2})?|[0-9]{2}/(?:Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec)/[0-9]{4}:[0-9]{2}:[0-9]{2}:[0-9]{2}(?:\s+[+-][0-9]{4})?)\b",
    )
    .unwrap()
});

static UUID_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i-u)\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b").unwrap()
});

static KV_ID_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)\b(req(?:uest)?_?id|trace_?id|span_?id|corr(?:elation)?_?id|session_?id|job_?id|task_?id|tx(?:n)?_?id|pod_?uid|cid|rid|x-request-id)([=:])(?:"[^"\s]+"|[A-Za-z0-9._-]+)"#,
    )
    .unwrap()
});

static IPV6_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?-u)\[(?:[0-9a-fA-F]{0,4}:){2,7}[0-9a-fA-F]{0,4}\](?::[0-9]{1,5})?|::ffff:[0-9]{1,3}(?:\.[0-9]{1,3}){3}")
        .unwrap()
});

static IPV4_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?-u)\b(?:[0-9]{1,3}\.){3}[0-9]{1,3}(?::[0-9]{1,5})?\b").unwrap()
});

static HEX_ADDR_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?-u)\b0x[0-9a-fA-F]{4,}\b").unwrap());

static PREFIXED_ID_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?-u)\b([A-Za-z][A-Za-z0-9_]{1,15}[-_])([0-9a-fA-F]{6,}|[0-9]{3,})\b").unwrap()
});

static DURATION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:(?:\d+h)?(?:\d+m)?\d+(?:\.\d+)?(?:ns|us|µs|μs|ms|s)|\d+(?:\.\d+)?[mh])\b")
        .unwrap()
});

static BYTE_SIZE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b\d+(?:\.\d+)?\s?(?:B|(?i:[kmgt]i?b|bytes?))\b").unwrap());

static BRACKET_PID_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[\d+\]").unwrap());

static STANDALONE_NUM_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b\d+(?:\.\d+)?\b").unwrap());

static ZERO_ERROR_NOISE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:0\s+(?:errors?|warnings?|failures?|failed)|(?:errors?|warnings?|failures?|failed|err_count|error_count|fail_count|warn_count)\s*[=:]\s*0)\b")
        .unwrap()
});

static EXIT_NONZERO: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\bexit(?:ed)?(?:\s+(?:with\s+)?(?:status|code))?\s+[1-9]\d*\b").unwrap()
});

static STRONG_ERROR_WORD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:error|fatal|panic|panicked|exception|traceback|failed|failure|oomkilled|segfault|sigsegv|sigkill|econnrefused|etimedout|enomem|eaddrinuse)\b")
        .unwrap()
});

static STRONG_WARN_WORD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(?:warn|warning|deprecated)\b").unwrap());

#[inline]
fn looks_like_klog(body: &str) -> bool {
    let b = body.as_bytes();
    b.len() >= 18
        && matches!(b[0], b'I' | b'W' | b'E' | b'F')
        && b[1].is_ascii_digit()
        && b[2].is_ascii_digit()
        && b[3].is_ascii_digit()
        && b[4].is_ascii_digit()
        && matches!(b[5], b' ' | b'\t')
        && body.contains(']')
}

#[inline]
fn may_start_with_ts(line: &str) -> bool {
    let b = line.as_bytes();
    let Some(&first) = b.first() else {
        return false;
    };
    if first.is_ascii_digit() {
        return b.len() >= 9 && (b[2] == b':' || b[2] == b'/' || b[4] == b'-' || b[4] == b'/');
    }
    if first == b'[' {
        return b.len() >= 11
            && (b[1].is_ascii_digit()
                || matches!(b[1], b'J' | b'F' | b'M' | b'A' | b'S' | b'O' | b'N' | b'D'));
    }
    b.len() >= 15
        && matches!(first, b'J' | b'F' | b'M' | b'A' | b'S' | b'O' | b'N' | b'D')
        && b[3].is_ascii_whitespace()
}

#[inline]
fn may_start_with_level(line: &str) -> bool {
    let Some(&b) = line.as_bytes().first() else {
        return false;
    };
    matches!(
        b.to_ascii_uppercase(),
        b'[' | b'('
            | b'T'
            | b'D'
            | b'I'
            | b'L'
            | b'N'
            | b'W'
            | b'E'
            | b'F'
            | b'C'
            | b'P'
            | b'A'
            | b'S'
    )
}

#[inline]
fn may_have_exception_name(line: &str) -> bool {
    line.contains("Error")
        || line.contains("Exception")
        || line.contains("Fault")
        || line.contains("Failure")
}

#[inline]
fn may_have_http_status(text: &str) -> bool {
    ((text.contains('=') || text.contains(':')) && contains_ascii_ci(text.as_bytes(), b"status"))
        || text.contains("GET")
        || text.contains("POST")
        || text.contains("PUT")
        || text.contains("PATCH")
        || text.contains("DELETE")
        || text.contains("HEAD")
        || text.contains("OPTIONS")
}

#[inline]
fn is_frame_line(body: &str, in_backtrace: bool) -> bool {
    if crate::stacktrace::is_inline_frame(body)
        || crate::stacktrace::is_rust_at_line(body)
        || crate::stacktrace::is_rust_frame_start(body, in_backtrace)
        || crate::stacktrace::is_go_location_line(body)
        || (in_backtrace && crate::stacktrace::is_go_func_line(body))
    {
        return true;
    }
    // Some log shippers strip leading indentation from `.NET`/Java/Node `at ...`
    // or Elixir `(app ver) ...` frames after prepending a timestamp. Re-check
    // with a single leading space only on those tight prefixes (zero false positives).
    if !body.starts_with([' ', '\t']) && (body.starts_with("at ") || body.starts_with('(')) {
        if body.len() < 512 {
            let mut buf = [0u8; 512];
            buf[0] = b' ';
            buf[1..=body.len()].copy_from_slice(body.as_bytes());
            if let Ok(indented) = std::str::from_utf8(&buf[..=body.len()]) {
                return crate::stacktrace::is_inline_frame(indented);
            }
        } else {
            let mut indented = String::with_capacity(body.len() + 1);
            indented.push(' ');
            indented.push_str(body);
            return crate::stacktrace::is_inline_frame(&indented);
        }
    }
    false
}

fn truncate_preserving_redaction(text: &str, max_bytes: usize) -> Cow<'_, str> {
    if text.len() <= max_bytes {
        return Cow::Borrowed(text);
    }
    if !(text.contains('[') && contains_ascii_ci(text.as_bytes(), b"redacted")) {
        return truncate_utf8_cow(text, max_bytes);
    }
    let ellipsis = "…";
    if max_bytes <= ellipsis.len() {
        return truncate_utf8_cow(text, max_bytes);
    }
    let mut cut = text.floor_char_boundary(max_bytes - ellipsis.len());
    for m in REDACTED_MARKER.find_iter(text) {
        if m.start() < cut && m.end() > cut {
            cut = if m.end() <= max_bytes + 64 {
                m.end()
            } else {
                m.start()
            };
            break;
        }
    }
    if cut >= text.len() {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(cut + ellipsis.len());
    out.push_str(&text[..cut]);
    out.push_str(ellipsis);
    Cow::Owned(out)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Severity {
    Routine,
    Warning,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct LineRef {
    stream: String,
    start: usize,
    end: usize,
}

impl LineRef {
    fn single(stream: &str, line: usize) -> Self {
        Self {
            stream: stream.to_owned(),
            start: line,
            end: line,
        }
    }

    fn bracketed(&self) -> StreamRangeTag<'_> {
        StreamRangeTag(&self.stream, self.start, self.end)
    }

    fn fmt_bare(&self) -> String {
        if self.start == self.end {
            format!("{}:{}", self.stream, self.start)
        } else {
            format!("{}:{}-{}", self.stream, self.start, self.end)
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ErrorKey {
    severity: Severity,
    service: Option<String>,
    signature: String,
}

struct ErrorEntry {
    severity: Severity,
    service: Option<String>,
    header: String,
    frames: Vec<String>,
    middle_causes: Vec<String>,
    omitted_frames: usize,
    count: usize,
    first: LineRef,
    last: LineRef,
    order: usize,
}

struct OpenBlock {
    severity: Severity,
    service: Option<String>,
    /// True when `service` was inferred from the log payload (e.g., Rust target
    /// or Python logger) rather than an explicit container/pod prefix, so
    /// unprefixed trailing stack traces attach cleanly to this block.
    inferred_service: bool,
    stream: String,
    start_line: usize,
    end_line: usize,
    header: String,
    norm_header: String,
    frames_head: Vec<String>,
    middle_causes: Vec<String>,
    frames_tail: VecDeque<String>,
    total_frames: usize,
    has_traceback: bool,
    has_python_traceback: bool,
    saw_python_exception: bool,
    expect_chained_traceback: bool,
    order: usize,
}

fn is_chained_cause_line(trimmed: &str) -> bool {
    trimmed.starts_with("Caused by:")
        || trimmed.starts_with("Suppressed:")
        || trimmed.starts_with("During handling of the above exception")
        || trimmed.starts_with("The above exception was the direct cause")
        || trimmed.starts_with("--->")
        || trimmed.starts_with("[cause]:")
}

impl OpenBlock {
    fn push_frame(&mut self, line: &str, line_no: usize) {
        self.end_line = line_no;
        self.total_frames += 1;
        let trimmed = line.trim_start();
        self.expect_chained_traceback = trimmed
            .starts_with("During handling of the above exception")
            || trimmed.starts_with("The above exception was the direct cause");
        if trimmed.starts_with("Traceback") || trimmed.starts_with("File \"") {
            self.has_traceback = true;
            self.has_python_traceback = true;
            self.saw_python_exception = false;
        } else if trimmed.starts_with("at ")
            || (trimmed.starts_with("goroutine ") && GOROUTINE_HEADER.is_match(trimmed))
            || is_frame_line(line, true)
        {
            self.has_traceback = true;
        } else if self.has_python_traceback
            && !line.starts_with([' ', '\t'])
            && trimmed.contains(':')
            && may_have_exception_name(trimmed)
            && EXCEPTION_NAME.is_match(trimmed)
        {
            self.has_python_traceback = false;
            self.saw_python_exception = true;
        }
        let clipped = truncate_preserving_redaction(line, MAX_FRAME_LINE_BYTES).into_owned();
        if self.frames_head.len() < MAX_FRAMES_HEAD {
            self.frames_head.push(clipped);
        } else {
            if self.frames_tail.len() == MAX_FRAMES_TAIL
                && let Some(evicted) = self.frames_tail.pop_front()
                && is_chained_cause_line(evicted.trim_start())
                && self.middle_causes.len() < 6
            {
                self.middle_causes.push(evicted);
            }
            self.frames_tail.push_back(clipped);
        }
    }

    fn into_parts(self) -> (ErrorKey, ErrorEntry) {
        let kept = self.frames_head.len() + self.frames_tail.len() + self.middle_causes.len();
        let omitted_frames = self.total_frames.saturating_sub(kept);
        let mut frames = self.frames_head;
        frames.extend(self.frames_tail);

        // Build a stable signature from header + key frames (first and last) so
        // distinct stack traces sharing a generic header like "Traceback (...):"
        // never collapse into one another, while identical repeats do.
        let mut sig = self.norm_header;
        if let Some(first_frame) = frames.first() {
            sig.push('\n');
            sig.push_str(&normalize_template(first_frame.trim()));
        }
        if frames.len() > 1
            && let Some(last_frame) = frames.last()
        {
            sig.push('\n');
            sig.push_str(&normalize_template(last_frame.trim()));
        }

        let line_ref = LineRef {
            stream: self.stream,
            start: self.start_line,
            end: self.end_line,
        };
        let key = ErrorKey {
            severity: self.severity,
            service: self.service.clone(),
            signature: sig,
        };
        let entry = ErrorEntry {
            severity: self.severity,
            service: self.service,
            header: truncate_preserving_redaction(&self.header, MAX_ERROR_LINE_BYTES).into_owned(),
            frames,
            middle_causes: self.middle_causes,
            omitted_frames,
            count: 1,
            first: line_ref.clone(),
            last: line_ref,
            order: self.order,
        };
        (key, entry)
    }
}

struct PatternEntry {
    service: Option<String>,
    template: String,
    sample: String,
    count: usize,
    streams: BTreeMap<String, (usize, usize)>,
    first_ts: Option<String>,
    last_ts: Option<String>,
    order: usize,
}

impl PatternEntry {
    fn record(&mut self, stream: &str, line_no: usize, ts: Option<&str>) {
        self.count += 1;
        if let Some((_, last)) = self.streams.get_mut(stream) {
            *last = line_no;
        } else {
            self.streams.insert(stream.to_owned(), (line_no, line_no));
        }
        if let Some(ts) = ts {
            if self.first_ts.is_none() {
                self.first_ts = Some(ts.to_owned());
            }
            match &mut self.last_ts {
                Some(buf) => {
                    buf.clear();
                    buf.push_str(ts);
                }
                None => self.last_ts = Some(ts.to_owned()),
            }
        }
    }

    fn pointer(&self) -> String {
        let mut out = String::from("[");
        for (i, (stream, (first, last))) in self.streams.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            if first == last {
                let _ = write!(out, "{stream}:{first}");
            } else {
                let _ = write!(out, "{stream}:{first}-{last}");
            }
        }
        out.push(']');
        out
    }

    fn time_span(&self) -> Option<String> {
        if self.count < 2 {
            return None;
        }
        let first = self.first_ts.as_deref()?;
        let last = self.last_ts.as_deref()?;
        format_time_span(first, last)
    }
}

struct TailLine {
    stream: String,
    line_no: usize,
    text: String,
}

struct Collector {
    services: Vec<String>,
    service_ids: HashMap<String, usize>,
    stream_names: Vec<String>,
    errors: Vec<ErrorEntry>,
    error_index: HashMap<ErrorKey, usize>,
    patterns: Vec<PatternEntry>,
    /// Per-service template -> index in `patterns`. Bucket `0` is `service == None`,
    /// bucket `svc_id + 1` is `Some(&services[svc_id])`. Enables zero-allocation
    /// `&str` lookups on already-seen templates.
    pattern_buckets: Vec<HashMap<String, usize>>,
    overflow_patterns: usize,
    /// Active error/warning blocks awaiting stack-trace continuations, keyed by
    /// `(stream_id, service_bucket)` for strict O(1) lookup/push/flush even when
    /// thousands of distinct services emit errors.
    open_blocks: HashMap<(usize, usize), OpenBlock>,
    /// Active inferred-service open block bucket per `stream_id` (at most 1 per stream).
    inferred_open: HashMap<usize, usize>,
    /// Active GitHub Actions `##[group]` / `::group::` title per `stream_id`.
    gha_groups: HashMap<usize, String>,
    /// Reusable buffer for building normalized routine templates without per-line allocs.
    scratch: String,
    next_order: usize,
    non_empty_lines: usize,
    total_lines: usize,
}

impl Collector {
    fn new(expected_lines: usize) -> Self {
        let pat_cap = expected_lines.min(64);
        let mut pattern_buckets = Vec::with_capacity(8);
        pattern_buckets.push(HashMap::with_capacity(pat_cap));
        Self {
            services: Vec::with_capacity(8),
            service_ids: HashMap::with_capacity(8),
            stream_names: Vec::with_capacity(2),
            errors: Vec::with_capacity(16),
            error_index: HashMap::with_capacity(16),
            patterns: Vec::with_capacity(pat_cap),
            pattern_buckets,
            overflow_patterns: 0,
            open_blocks: HashMap::new(),
            inferred_open: HashMap::new(),
            gha_groups: HashMap::new(),
            scratch: String::with_capacity(256),
            next_order: 0,
            non_empty_lines: 0,
            total_lines: expected_lines,
        }
    }

    fn find_stream_id(&self, stream: &str) -> Option<usize> {
        self.stream_names.iter().position(|s| s == stream)
    }

    fn stream_id(&mut self, stream: &str) -> usize {
        if let Some(id) = self.find_stream_id(stream) {
            return id;
        }
        let id = self.stream_names.len();
        self.stream_names.push(stream.to_owned());
        id
    }

    fn find_service_bucket(&self, service: Option<&str>) -> Option<usize> {
        match service {
            None | Some("") => Some(0),
            Some(svc) => self.service_ids.get(svc).map(|&id| id + 1),
        }
    }

    fn note_service(&mut self, service: Option<&str>) -> usize {
        let Some(svc) = service else {
            return 0;
        };
        if svc.is_empty() {
            return 0;
        }
        if let Some(&id) = self.service_ids.get(svc) {
            return id + 1;
        }
        let id = self.services.len();
        let owned = svc.to_owned();
        self.service_ids.insert(owned.clone(), id);
        self.services.push(owned);
        self.pattern_buckets.push(HashMap::with_capacity(16));
        id + 1
    }

    fn add_error_entry(&mut self, key: ErrorKey, entry: ErrorEntry) {
        if let Some(&idx) = self.error_index.get(&key) {
            let existing = &mut self.errors[idx];
            existing.count += 1;
            existing.last = entry.last;
        } else {
            let idx = self.errors.len();
            self.error_index.insert(key, idx);
            self.errors.push(entry);
        }
    }

    fn flush_open(&mut self, stream: &str, service: Option<&str>) {
        if self.open_blocks.is_empty() {
            return;
        }
        let Some(sid) = self.find_stream_id(stream) else {
            return;
        };
        let Some(bkt) = self.find_service_bucket(service) else {
            return;
        };
        if let Some(block) = self.open_blocks.remove(&(sid, bkt)) {
            if block.inferred_service && self.inferred_open.get(&sid) == Some(&bkt) {
                self.inferred_open.remove(&sid);
            }
            let (key, entry) = block.into_parts();
            self.add_error_entry(key, entry);
        }
    }

    fn flush_inferred_open(&mut self, stream: &str) {
        if self.inferred_open.is_empty() {
            return;
        }
        let Some(sid) = self.find_stream_id(stream) else {
            return;
        };
        if let Some(bkt) = self.inferred_open.remove(&sid)
            && let Some(block) = self.open_blocks.remove(&(sid, bkt))
        {
            let (key, entry) = block.into_parts();
            self.add_error_entry(key, entry);
        }
    }

    fn active_gha_group(&self, stream: &str) -> Option<String> {
        if self.gha_groups.is_empty() {
            return None;
        }
        let sid = self.find_stream_id(stream)?;
        self.gha_groups.get(&sid).cloned()
    }

    fn set_gha_group(&mut self, stream: &str, title: &str) {
        self.clear_gha_group(stream);
        let trimmed = title.trim();
        if trimmed.is_empty() {
            return;
        }
        let sid = self.stream_id(stream);
        let clean = truncate_utf8_cow(&collapse_spaces_cow(trimmed), 64).into_owned();
        self.gha_groups.insert(sid, clean);
    }

    fn clear_gha_group(&mut self, stream: &str) {
        let prev = self.active_gha_group(stream);
        if let Some(prev_name) = prev.as_deref() {
            self.flush_open(stream, Some(prev_name));
        }
        self.flush_open(stream, None);
        self.flush_inferred_open(stream);
        if !self.gha_groups.is_empty()
            && let Some(sid) = self.find_stream_id(stream)
        {
            self.gha_groups.remove(&sid);
        }
    }

    fn push_open_block(&mut self, block: OpenBlock) {
        let sid = self.stream_id(&block.stream);
        let bkt = self.note_service(block.service.as_deref());
        let inferred = block.inferred_service;
        if let Some(prev) = self.open_blocks.insert((sid, bkt), block) {
            let (key, entry) = prev.into_parts();
            self.add_error_entry(key, entry);
        }
        if inferred {
            if let Some(old_bkt) = self.inferred_open.insert(sid, bkt)
                && old_bkt != bkt
                && let Some(prev) = self.open_blocks.remove(&(sid, old_bkt))
            {
                let (key, entry) = prev.into_parts();
                self.add_error_entry(key, entry);
            }
        } else if self.inferred_open.get(&sid) == Some(&bkt) {
            self.inferred_open.remove(&sid);
        }
    }

    fn open_block_key(&self, stream: &str, service: Option<&str>) -> Option<(usize, usize)> {
        if self.open_blocks.is_empty() {
            return None;
        }
        let sid = self.find_stream_id(stream)?;
        if let Some(bkt) = self.find_service_bucket(service)
            && self.open_blocks.contains_key(&(sid, bkt))
        {
            return Some((sid, bkt));
        }
        if service.is_none()
            && let Some(&inf_bkt) = self.inferred_open.get(&sid)
            && self.open_blocks.contains_key(&(sid, inf_bkt))
        {
            return Some((sid, inf_bkt));
        }
        None
    }

    fn flush_all_open(&mut self) {
        if self.open_blocks.is_empty() {
            return;
        }
        self.inferred_open.clear();
        let mut pending: Vec<OpenBlock> = self.open_blocks.drain().map(|(_, b)| b).collect();
        pending.sort_by_key(|b| b.order);
        for block in pending {
            let (key, entry) = block.into_parts();
            self.add_error_entry(key, entry);
        }
    }

    /// Record a routine log event whose normalized template has already been
    /// written into `self.scratch`. Performs zero heap allocations when the
    /// `(service, template)` key has already been seen.
    fn record_routine_from_scratch(
        &mut self,
        stream: &str,
        line_no: usize,
        bucket: usize,
        service: Option<&str>,
        ts: Option<&str>,
        make_sample: impl FnOnce() -> String,
    ) {
        if let Some(&idx) = self.pattern_buckets[bucket].get(self.scratch.as_str()) {
            self.patterns[idx].record(stream, line_no, ts);
        } else if self.patterns.len() < MAX_TRACKED_PATTERNS {
            let order = self.next_order;
            self.next_order += 1;
            let mut streams = BTreeMap::new();
            streams.insert(stream.to_owned(), (line_no, line_no));
            let template = self.scratch.clone();
            let ts_owned = ts.map(str::to_owned);
            let entry = PatternEntry {
                service: service.map(str::to_owned),
                template: template.clone(),
                sample: make_sample(),
                count: 1,
                streams,
                first_ts: ts_owned.clone(),
                last_ts: ts_owned,
                order,
            };
            let idx = self.patterns.len();
            self.pattern_buckets[bucket].insert(template, idx);
            self.patterns.push(entry);
        } else {
            self.overflow_patterns += 1;
        }
    }
}

/// Fold structured container, Kubernetes, JSON/NDJSON, and timestamped/syslog
/// logs across `stdout` and `stderr` into a compact, error-first summary with
/// exact `[stream:line]` / `[stream:A-B]` archive pointers.
///
/// Returns `None` if the log has fewer than 8 lines, contains binary bytes,
/// cannot fit within `max_bytes`, or does not achieve meaningful compaction.
pub fn format(stdout: &str, stderr: &str, max_bytes: usize) -> Option<String> {
    format_streams(&[("stdout", stdout), ("stderr", stderr)], max_bytes)
}

/// Fold a single named log stream (such as `"stdout"` or `"stderr"`) into a
/// compact, error-first summary with exact `[stream:line]` / `[stream:A-B]`
/// archive pointers.
// Wired into capture.rs during Wave-2 integration.
pub fn format_stream(stream: &str, text: &str, max_bytes: usize) -> Option<String> {
    format_streams(&[(stream, text)], max_bytes)
}

fn format_streams(streams: &[(&str, &str)], max_bytes: usize) -> Option<String> {
    if max_bytes == 0 {
        return None;
    }
    let raw_bytes: usize = streams.iter().map(|(_, text)| text.len()).sum();
    if raw_bytes == 0 {
        return None;
    }

    let mut total_lines = 0usize;
    for (_, text) in streams {
        if text.contains('\0') {
            return None;
        }
        for line in text.split_inclusive('\n') {
            if line.len() > MAX_LINE_BYTES {
                return None;
            }
            total_lines += 1;
        }
    }
    if total_lines < MIN_LINES {
        return None;
    }

    let mut collector = Collector::new(total_lines);
    let mut tails_per_stream: Vec<(&str, VecDeque<(usize, &str)>)> =
        Vec::with_capacity(streams.len());

    for &(stream, text) in streams {
        if text.is_empty() {
            continue;
        }
        let compose_mode = detect_compose_stream(text);
        let mut tail: VecDeque<(usize, &str)> = VecDeque::with_capacity(MAX_TAIL_LINES);
        let mut offset = 0usize;

        for (idx, raw) in text.split_inclusive('\n').enumerate() {
            let line_no = idx + 1;
            offset += raw.len();
            let stripped_ansi = strip_ansi_cow(raw);
            let line = stripped_ansi.trim_end_matches(['\n', '\r']);
            if line.trim().is_empty() {
                // Keep a Python chained-exception block open across the blank lines
                // surrounding `During handling of the above exception...` /
                // `The above exception was the direct cause...`!
                if !keep_open_across_blank(&collector, stream, &text[offset..]) {
                    collector.flush_open(stream, None);
                    collector.flush_inferred_open(stream);
                }
                continue;
            }
            collector.non_empty_lines += 1;

            if tail.len() == MAX_TAIL_LINES {
                tail.pop_front();
            }
            tail.push_back((line_no, raw));

            observe_line(&mut collector, stream, line_no, line, compose_mode);
        }

        if !tail.is_empty() {
            tails_per_stream.push((stream, tail));
        }
    }
    collector.flush_all_open();

    if collector.non_empty_lines == 0 {
        return None;
    }

    let distinct_groups = collector.errors.len() + collector.patterns.len();
    let total_error_events: usize = collector.errors.iter().map(|e| e.count).sum();
    let total_routine_events: usize = collector.patterns.iter().map(|p| p.count).sum();
    let folded_lines = (total_error_events + total_routine_events).saturating_sub(distinct_groups);

    // If the raw log already fits in max_bytes and nothing meaningfully folded,
    // keep the raw output verbatim.
    if raw_bytes <= max_bytes && folded_lines < 2 {
        return None;
    }

    let tail_lines = select_tail_lines(tails_per_stream);
    let rendered = render_report(&mut collector, &tail_lines, max_bytes, raw_bytes)?;

    if rendered.len() > max_bytes || rendered.len() >= raw_bytes {
        return None;
    }
    if raw_bytes <= max_bytes
        && (rendered.len() + 64 >= raw_bytes || rendered.len() * 100 > raw_bytes * 85)
    {
        return None;
    }

    Some(rendered)
}

fn keep_open_across_blank(collector: &Collector, stream: &str, remaining: &str) -> bool {
    let Some(key) = collector.open_block_key(stream, None) else {
        return false;
    };
    let Some(open) = collector.open_blocks.get(&key) else {
        return false;
    };
    // Bound lookahead to at most 3 lines so long runs of blank lines stay O(1) per line.
    let Some(next_line) = remaining
        .lines()
        .take(3)
        .map(strip_ansi_cow)
        .find(|l| !l.trim().is_empty())
    else {
        return false;
    };
    let trimmed = next_line.trim();
    if open.has_python_traceback || open.saw_python_exception || open.expect_chained_traceback {
        if trimmed.starts_with("During handling of the above exception")
            || trimmed.starts_with("The above exception was the direct cause")
        {
            return true;
        }
        if open.expect_chained_traceback
            && trimmed.starts_with("Traceback (most recent call last):")
        {
            return true;
        }
    }
    // Keep Rust `anyhow` / `eyre` / `color-eyre` error blocks attached across the
    // blank line separating `Error: ...`, `Caused by:`, `Location:`, and `Stack backtrace:`.
    open.severity == Severity::Error
        && (trimmed == "Caused by:"
            || trimmed == "Location:"
            || trimmed.starts_with("Stack backtrace:")
            || trimmed.starts_with("stack backtrace:")
            || (trimmed.contains("BACKTRACE") && trimmed.contains('━')))
}

fn detect_compose_stream(text: &str) -> bool {
    let mut non_empty = 0usize;
    let mut matched = 0usize;
    for raw in text.split_inclusive('\n') {
        let stripped = strip_ansi_cow(raw);
        let line = stripped.trim_end_matches(['\n', '\r']);
        if line.trim().is_empty() {
            continue;
        }
        non_empty += 1;
        if parse_compose_prefix(line).is_some() {
            matched += 1;
        }
    }
    matched >= 2 && matched * 5 >= non_empty * 2
}

fn parse_compose_prefix(line: &str) -> Option<(&str, &str)> {
    let bytes = line.as_bytes();
    if !bytes.first().is_some_and(u8::is_ascii_alphanumeric) {
        return None;
    }
    let bar = line.find('|')?;
    let name = line[..bar].trim_end_matches([' ', '\t']);
    if name.is_empty()
        || name.len() > 64
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    {
        return None;
    }
    if !name.bytes().any(|b| b.is_ascii_alphabetic()) || is_level_word(name) {
        return None;
    }
    let after_bar = &line[bar + 1..];
    let rest = after_bar
        .strip_prefix(' ')
        .or_else(|| after_bar.strip_prefix('\t'))
        .unwrap_or(after_bar);
    Some((name, rest))
}

fn is_level_word(word: &str) -> bool {
    if !(3..=8).contains(&word.len()) {
        return false;
    }
    const LEVELS: &[&str] = &[
        "TRACE", "TRC", "DEBUG", "DBG", "INFO", "INF", "LOG", "NOTICE", "WARN", "WARNING", "WRN",
        "ERROR", "ERR", "ERRO", "FATAL", "FATA", "CRIT", "CRITICAL", "PANIC", "EMERG", "ALERT",
        "SEVERE", "FINE", "FINER", "FINEST", "ALL", "OFF",
    ];
    LEVELS.iter().any(|lvl| word.eq_ignore_ascii_case(lvl))
}

fn strip_container_prefix(line: &str, compose_mode: bool) -> (Option<&str>, &str) {
    if line.starts_with('[')
        && matches!(line.as_bytes().get(1), Some(b'p' | b'd' | b's' | b'j'))
        && let Some(caps) = K8S_PREFIX.captures(line)
    {
        let svc = caps.get(1).unwrap().as_str();
        let rest = caps.get(2).unwrap().as_str();
        return (Some(svc), rest);
    }
    if compose_mode && let Some((name, rest)) = parse_compose_prefix(line) {
        return (Some(name), rest);
    }
    (None, line)
}

enum GhaMarker<'a> {
    GroupStart(&'a str),
    GroupEnd,
    Error(&'a str),
    Warning(&'a str),
    Notice(&'a str),
    Routine(&'a str),
}

/// Detect `gh run view --log` tab-delimited `<job>\t<step>\t<ISO8601_ts> <body>` prefixes.
fn strip_gha_job_step_prefix(line: &str) -> Option<(&str, &str, &str)> {
    let (job, rest1) = line.split_once('\t')?;
    let (step, rest2) = rest1.split_once('\t')?;
    if job.is_empty() || step.is_empty() || job.len() > 80 || step.len() > 80 || rest2.len() < 20 {
        return None;
    }
    let b = rest2.as_bytes();
    let is_iso_ts = b[0].is_ascii_digit()
        && b[1].is_ascii_digit()
        && b[2].is_ascii_digit()
        && b[3].is_ascii_digit()
        && b[4] == b'-'
        && b[5].is_ascii_digit()
        && b[6].is_ascii_digit()
        && b[7] == b'-'
        && b[8].is_ascii_digit()
        && b[9].is_ascii_digit()
        && b[10] == b'T'
        && b[13] == b':'
        && b[16] == b':';
    is_iso_ts.then_some((job.trim(), step.trim(), rest2))
}

/// Parse GitHub Actions runner/workflow markers (`##[group]...`, `##[endgroup]`,
/// `##[error]...`, `##[warning]...`, `##[notice]...`, `##[command]...`,
/// `##[debug]...`, `::group::...`, `::endgroup::`, `::error ...::...`,
/// `::warning ...::...`, `::notice ...::...`, `::debug::...`).
fn parse_gha_marker(trimmed: &str) -> Option<GhaMarker<'_>> {
    if let Some(after_hash) = trimmed.strip_prefix("##[") {
        let (tag, msg) = after_hash.split_once(']')?;
        return match tag {
            "group" => Some(GhaMarker::GroupStart(msg)),
            "endgroup" => Some(GhaMarker::GroupEnd),
            "error" => Some(GhaMarker::Error(trimmed)),
            "warning" => Some(GhaMarker::Warning(trimmed)),
            "notice" => Some(GhaMarker::Notice(trimmed)),
            "command" | "debug" => Some(GhaMarker::Routine(trimmed)),
            _ => None,
        };
    }
    if let Some(after_colons) = trimmed.strip_prefix("::") {
        let (head, msg) = after_colons.split_once("::")?;
        let (cmd, params) = match head.split_once([' ', '\t']) {
            Some((c, p)) => (c, Some(p.trim())),
            None => (head, None),
        };
        if let Some(p) = params
            && !p.contains('=')
        {
            return None;
        }
        return match cmd {
            "group" if params.is_none() => Some(GhaMarker::GroupStart(msg)),
            "endgroup" if params.is_none() => Some(GhaMarker::GroupEnd),
            "error" => Some(GhaMarker::Error(trimmed)),
            "warning" => Some(GhaMarker::Warning(trimmed)),
            "notice" => Some(GhaMarker::Notice(trimmed)),
            "debug" => Some(GhaMarker::Routine(trimmed)),
            _ => None,
        };
    }
    None
}

fn handle_klog_line(
    collector: &mut Collector,
    stream: &str,
    line_no: usize,
    prefix_service: Option<&str>,
    caps: &regex::Captures<'_>,
) {
    collector.flush_open(stream, prefix_service);
    if prefix_service.is_none() {
        collector.flush_inferred_open(stream);
    }
    let sev_char = caps.get(1).unwrap().as_str();
    let ts = caps.get(3).map(|m| m.as_str());
    let src = caps.get(4).unwrap().as_str();
    let msg = caps.get(5).unwrap().as_str();
    let level_label = match sev_char {
        "E" => "ERROR",
        "F" => "FATAL",
        "W" => "WARN",
        _ => "INFO",
    };
    let severity = match sev_char {
        "E" | "F" => Severity::Error,
        "W" => Severity::Warning,
        _ => classify_plain_severity(msg, true),
    };
    let bucket = collector.note_service(prefix_service);
    let mut full = String::with_capacity(level_label.len() + src.len() + msg.len() + 4);
    let _ = write!(full, "{level_label} {src}] {msg}");
    record_plain_line(
        collector,
        stream,
        line_no,
        bucket,
        prefix_service,
        &full,
        ts,
        severity,
    );
}

fn observe_line(
    collector: &mut Collector,
    stream: &str,
    line_no: usize,
    line: &str,
    compose_mode: bool,
) {
    let (container_service, body_after_container) = strip_container_prefix(line, compose_mode);
    let gha_job_step: Option<String>;
    let (prefix_service, body) = if container_service.is_none()
        && body_after_container.contains('\t')
        && let Some((job, step, rest)) = strip_gha_job_step_prefix(body_after_container)
    {
        gha_job_step = Some(format!("{job}/{step}"));
        (gha_job_step.as_deref(), rest)
    } else {
        (container_service, body_after_container)
    };
    if body.trim().is_empty() {
        collector.flush_open(stream, prefix_service);
        return;
    }

    // Check if this line is a JSON/NDJSON object (possibly after a leading timestamp).
    if let Some(parsed_json) = try_parse_json_log(body) {
        collector.flush_open(stream, prefix_service);
        handle_json_log(collector, stream, line_no, prefix_service, parsed_json);
        return;
    }

    // Handle klog/glog format: `E1125 10:00:01.123456 1 main.go:42] message`
    if looks_like_klog(body)
        && let Some(caps) = KLOG_PREFIX.captures(body)
    {
        handle_klog_line(collector, stream, line_no, prefix_service, &caps);
        return;
    }

    // Handle Rust `env_logger` bracketed format: `[2026-12-27T10:00:01Z INFO  crate::mod] msg`
    if body.starts_with('[')
        && let Some(parsed_rust) = try_parse_env_logger_line(body)
    {
        handle_rust_log(collector, stream, line_no, prefix_service, parsed_rust);
        return;
    }

    // Extract leading timestamp (only if line does not start with indentation).
    let (ts, after_ts) = if body.starts_with([' ', '\t']) {
        (None, body)
    } else {
        extract_leading_ts(body)
    };
    let had_ts = ts.is_some();

    // Handle GitHub Actions log markers (`##[group]...`, `##[endgroup]`, `::error ...::`,
    // `::warning ...::`, `::notice ...::`, `##[error]`, `##[warning]`, `##[command]`),
    // both bare and ISO8601-timestamped (`2026-12-27T12:00:01.1234567Z ...`).
    let after_ts_trimmed = after_ts.trim();
    if let Some(marker) = parse_gha_marker(after_ts_trimmed) {
        match marker {
            GhaMarker::GroupStart(title) => {
                collector.flush_open(stream, prefix_service);
                collector.set_gha_group(stream, title);
                return;
            }
            GhaMarker::GroupEnd => {
                collector.flush_open(stream, prefix_service);
                collector.clear_gha_group(stream);
                return;
            }
            GhaMarker::Error(raw_marker) | GhaMarker::Warning(raw_marker) => {
                let sev = if matches!(marker, GhaMarker::Error(_)) {
                    Severity::Error
                } else {
                    Severity::Warning
                };
                let active_group = if prefix_service.is_none() {
                    collector.active_gha_group(stream)
                } else {
                    None
                };
                let eff_service = prefix_service.or(active_group.as_deref());
                collector.flush_open(stream, prefix_service);
                collector.flush_open(stream, eff_service);
                collector.flush_inferred_open(stream);
                let _ = collector.note_service(eff_service);
                let order = collector.next_order;
                collector.next_order += 1;
                let line_ref = LineRef::single(stream, line_no);
                let svc_owned = eff_service.map(str::to_owned);
                // Keep exact un-normalized annotation text as signature so every distinct
                // `::error` / `::warning` (different file/line/col/message) is pinned verbatim.
                let key = ErrorKey {
                    severity: sev,
                    service: svc_owned.clone(),
                    signature: raw_marker.to_owned(),
                };
                let entry = ErrorEntry {
                    severity: sev,
                    service: svc_owned,
                    header: truncate_preserving_redaction(raw_marker, MAX_ERROR_LINE_BYTES)
                        .into_owned(),
                    frames: Vec::new(),
                    middle_causes: Vec::new(),
                    omitted_frames: 0,
                    count: 1,
                    first: line_ref.clone(),
                    last: line_ref,
                    order,
                };
                collector.add_error_entry(key, entry);
                return;
            }
            GhaMarker::Notice(raw_marker) | GhaMarker::Routine(raw_marker) => {
                let active_group = if prefix_service.is_none() {
                    collector.active_gha_group(stream)
                } else {
                    None
                };
                let eff_service = prefix_service.or(active_group.as_deref());
                collector.flush_open(stream, prefix_service);
                collector.flush_open(stream, eff_service);
                collector.flush_inferred_open(stream);
                let bucket = collector.note_service(eff_service);
                normalize_template_into(raw_marker, &mut collector.scratch);
                collector.record_routine_from_scratch(
                    stream,
                    line_no,
                    bucket,
                    eff_service,
                    ts,
                    || collapse_spaces(raw_marker),
                );
                return;
            }
        }
    }

    // Also handle klog/glog wrapped by `kubectl logs --timestamps` / `docker logs -t`.
    if had_ts
        && looks_like_klog(after_ts)
        && let Some(caps) = KLOG_PREFIX.captures(after_ts)
    {
        handle_klog_line(collector, stream, line_no, prefix_service, &caps);
        return;
    }

    let active_gha_group = if prefix_service.is_none() {
        collector.active_gha_group(stream)
    } else {
        None
    };

    // Check syslog / journalctl `<host> <unit>[<pid>]: <msg>` when no container prefix
    // and no active GitHub Actions group was set.
    let (service, effective_body, syslog_pid) =
        if prefix_service.is_none() && active_gha_group.is_none() && had_ts {
            if let Some((unit, pid, msg)) = parse_syslog_unit(after_ts) {
                (Some(unit), msg, pid)
            } else {
                (None, after_ts, None)
            }
        } else {
            (
                prefix_service.or(active_gha_group.as_deref()),
                after_ts,
                None,
            )
        };

    // Check if this line continues an open error/warning block on the same (stream, service).
    // Checking AFTER timestamp and syslog unit extraction lets stack traces stay attached even
    // under `docker logs -t`, `kubectl logs --prefix --timestamps`, and `journalctl`.
    if let Some(key) = collector.open_block_key(stream, service) {
        let continues = collector
            .open_blocks
            .get(&key)
            .is_some_and(|open| is_continuation_line(effective_body, had_ts, open));
        if continues {
            if let Some(open) = collector.open_blocks.get_mut(&key) {
                open.push_frame(effective_body, line_no);
            }
            return;
        }
        if let Some(block) = collector.open_blocks.remove(&key) {
            if block.inferred_service && collector.inferred_open.get(&key.0) == Some(&key.1) {
                collector.inferred_open.remove(&key.0);
            }
            let (err_key, entry) = block.into_parts();
            collector.add_error_entry(err_key, entry);
        }
    }

    // Structured `logfmt` log lines (Go slog TextHandler, Prometheus, Loki, Grafana,
    // Traefik, Caddy, HashiCorp Nomad/Consul/Vault).
    if !effective_body.starts_with([' ', '\t'])
        && let Some(parsed_logfmt) = try_parse_logfmt_log(effective_body)
    {
        handle_logfmt_log(
            collector,
            stream,
            line_no,
            service,
            ts,
            syslog_pid,
            parsed_logfmt,
        );
        return;
    }

    // Rust `tracing-subscriber` lines (`2026-...  INFO crate::mod: msg key=val`).
    if let Some(parsed_rust) = try_parse_tracing_line(effective_body, ts, had_ts) {
        handle_rust_log(collector, stream, line_no, service, parsed_rust);
        return;
    }

    // Python `uvicorn` HTTP access logs (`INFO:     127.0.0.1:54321 - "GET /health HTTP/1.1" 200 OK`),
    // `structlog` ConsoleRenderer (`[info     ] event key=val`), and `logging` structured lines.
    if let Some(parsed_py) = try_parse_python_log(effective_body, ts, had_ts) {
        handle_python_log(collector, stream, line_no, service, parsed_py);
        return;
    }

    // Standalone Nginx / Apache / Envoy / Caddy / Gunicorn CLF & Combined HTTP access logs.
    if !effective_body.starts_with([' ', '\t'])
        && let Some(parsed_access) = try_parse_access_log(effective_body, ts)
    {
        handle_access_log(collector, stream, line_no, service, parsed_access);
        return;
    }

    let bucket = collector.note_service(service);

    let trimmed = effective_body.trim();
    let severity = classify_plain_severity(trimmed, false);
    if severity != Severity::Routine {
        let order = collector.next_order;
        collector.next_order += 1;
        let norm_header = normalize_template(trimmed);
        let display_error_body = match syslog_pid {
            Some(p) => format!("[pid {p}] {trimmed}"),
            None => trimmed.to_owned(),
        };
        let has_python_traceback = trimmed.starts_with("Traceback")
            || trimmed.starts_with("+ Exception Group Traceback")
            || trimmed.starts_with("| Traceback");
        let has_traceback = has_python_traceback
            || trimmed.starts_with("Stack trace:")
            || trimmed.starts_with("stack backtrace:")
            || trimmed.starts_with("Stack backtrace:")
            || (trimmed.starts_with("goroutine ") && GOROUTINE_HEADER.is_match(trimmed));
        let block = OpenBlock {
            severity,
            service: service.map(str::to_owned),
            inferred_service: false,
            stream: stream.to_owned(),
            start_line: line_no,
            end_line: line_no,
            header: display_error_body,
            norm_header,
            frames_head: Vec::new(),
            middle_causes: Vec::new(),
            frames_tail: VecDeque::new(),
            total_frames: 0,
            has_traceback,
            has_python_traceback,
            saw_python_exception: false,
            expect_chained_traceback: false,
            order,
        };
        collector.push_open_block(block);
    } else {
        normalize_template_into(trimmed, &mut collector.scratch);
        collector.record_routine_from_scratch(stream, line_no, bucket, service, ts, || {
            collapse_spaces(trimmed)
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn record_plain_line(
    collector: &mut Collector,
    stream: &str,
    line_no: usize,
    bucket: usize,
    service: Option<&str>,
    body: &str,
    ts: Option<&str>,
    severity: Severity,
) {
    record_plain_line_with_origin(
        collector, stream, line_no, bucket, service, false, body, ts, severity,
    );
}

#[allow(clippy::too_many_arguments)]
fn record_plain_line_with_origin(
    collector: &mut Collector,
    stream: &str,
    line_no: usize,
    bucket: usize,
    service: Option<&str>,
    inferred_service: bool,
    body: &str,
    ts: Option<&str>,
    severity: Severity,
) {
    let trimmed = body.trim();
    if severity != Severity::Routine {
        let order = collector.next_order;
        collector.next_order += 1;
        let block = OpenBlock {
            severity,
            service: service.map(str::to_owned),
            inferred_service,
            stream: stream.to_owned(),
            start_line: line_no,
            end_line: line_no,
            header: trimmed.to_owned(),
            norm_header: normalize_template(trimmed),
            frames_head: Vec::new(),
            middle_causes: Vec::new(),
            frames_tail: VecDeque::new(),
            total_frames: 0,
            has_traceback: false,
            has_python_traceback: false,
            saw_python_exception: false,
            expect_chained_traceback: false,
            order,
        };
        collector.push_open_block(block);
    } else {
        normalize_template_into(trimmed, &mut collector.scratch);
        collector.record_routine_from_scratch(stream, line_no, bucket, service, ts, || {
            collapse_spaces(trimmed)
        });
    }
}

fn extract_leading_ts(line: &str) -> (Option<&str>, &str) {
    if !may_start_with_ts(line) {
        return (None, line);
    }
    if let Some(caps) = LEADING_TS.captures(line) {
        let full = caps.get(0).unwrap();
        let rest = &line[full.end()..];
        if !rest.is_empty() {
            let ts = caps.get(1).map(|m| m.as_str());
            return (ts, rest);
        }
    }
    (None, line)
}

fn parse_syslog_unit(line: &str) -> Option<(&str, Option<&str>, &str)> {
    if !line.contains(": ")
        || !line
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
    {
        return None;
    }
    let caps = SYSLOG_UNIT.captures(line)?;
    let host = caps.get(1)?.as_str();
    let unit = caps.get(2)?.as_str();
    let pid = caps.get(3).map(|m| m.as_str());
    let msg = caps.get(4)?.as_str();
    // Guard against log levels, timezones, or stack-trace headers masquerading as syslog hosts.
    if is_level_word(host)
        || is_level_word(unit)
        || matches!(
            host,
            "UTC"
                | "GMT"
                | "EST"
                | "PST"
                | "PDT"
                | "EDT"
                | "CET"
                | "Caused"
                | "Stack"
                | "Traceback"
                | "Unhandled"
                | "Last"
                | "PHP"
        )
    {
        return None;
    }
    // Hostname must contain at least one letter (avoids `[1]` or numeric columns).
    if !host.bytes().any(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    Some((unit, pid, msg))
}

fn is_continuation_line(body: &str, had_ts: bool, open: &OpenBlock) -> bool {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return false;
    }
    // A fresh explicit log level (e.g. `INFO ...`, `ERROR ...`), klog header, or
    // GitHub Actions marker always starts a new event.
    if (may_start_with_level(trimmed) && EXPLICIT_LEVEL.is_match(trimmed))
        || (looks_like_klog(trimmed) && KLOG_PREFIX.is_match(trimmed))
        || parse_gha_marker(trimmed).is_some()
    {
        return false;
    }
    if open.has_python_traceback
        && (trimmed.starts_with("+-+---")
            || trimmed.starts_with("+---")
            || trimmed.starts_with("+|")
            || trimmed.starts_with("| "))
    {
        return true;
    }
    if trimmed.starts_with("Traceback (most recent call last):") {
        // Attach a traceback right after an ERROR header or Python chained-exception bridge,
        // but start a fresh block when a previous traceback already finished.
        return !open.has_traceback || open.expect_chained_traceback;
    }
    // Explicit stack-trace / traceback headers, trailers, and 12-runtime frames
    // attach with or without leading timestamps or indentation.
    if trimmed.starts_with("Caused by:")
        || trimmed.starts_with("Suppressed:")
        || trimmed.starts_with("[cause]:")
        || trimmed.starts_with("During handling of the above exception")
        || trimmed.starts_with("The above exception was the direct cause")
        || trimmed.starts_with("Stack trace:")
        || trimmed.starts_with("stack backtrace:")
        || trimmed.starts_with("Stack backtrace:")
        || trimmed.starts_with("Last Exception Backtrace:")
        || trimmed.starts_with("Current stack trace:")
        || trimmed == "Backtrace:"
        || (trimmed.starts_with("Thread ") && trimmed.contains("Crashed"))
        || trimmed == "[stacktrace]"
        || trimmed.starts_with("thrown in ")
        || trimmed.starts_with("--->")
        || (trimmed.starts_with("** (") && !open.has_traceback)
        || trimmed.starts_with("note: run with `RUST_BACKTRACE")
        || (trimmed.starts_with("... ")
            && (trimmed.ends_with(" more") || trimmed.ends_with(" common frames omitted")))
        || (trimmed.starts_with("goroutine ") && GOROUTINE_HEADER.is_match(trimmed))
        || trimmed.starts_with("created by ")
        || trimmed == "<asynchronous suspension>"
        || is_frame_line(body, open.has_traceback)
    {
        return true;
    }
    // Final Python exception line after a Python traceback block (`Traceback` / `File "..."`).
    // Guarded so back-to-back top-down errors (.NET/PHP/Ruby/Elixir/Java) never swallow each other.
    if open.has_python_traceback
        && trimmed.contains(':')
        && !trimmed.starts_with("PHP ")
        && !trimmed.starts_with("Unhandled ")
        && !trimmed.starts_with("** (")
        && may_have_exception_name(trimmed)
        && EXCEPTION_NAME.is_match(trimmed)
    {
        return true;
    }
    // Indented lines are stack frames, Python traceback lines, or error elaboration.
    // When a line carried a fresh timestamp, require >= 2 spaces or a tab so single-space
    // padding after a timestamp never absorbs an unrelated routine line.
    if had_ts {
        body.starts_with("  ") || body.starts_with('\t')
    } else {
        body.starts_with([' ', '\t'])
    }
}

struct ParsedJson<'a> {
    leading_ts: Option<&'a str>,
    map: Map<String, Value>,
}

fn try_parse_json_log(body: &str) -> Option<ParsedJson<'_>> {
    let trimmed = body.trim();
    // Fast path: JSON objects always end with `}` (even when preceded by a timestamp).
    if !trimmed.ends_with('}') {
        return None;
    }
    let (leading_ts, candidate) = if trimmed.starts_with('{') {
        (None, trimmed)
    } else if trimmed.contains('{') {
        let (ts, rest) = extract_leading_ts(trimmed);
        let rest_trimmed = rest.trim_start();
        if rest_trimmed.starts_with('{') {
            (ts, rest_trimmed)
        } else {
            return None;
        }
    } else {
        return None;
    };

    let Value::Object(map) = serde_json::from_str::<Value>(candidate).ok()? else {
        return None;
    };
    Some(ParsedJson { leading_ts, map })
}

fn format_epoch_ts(v: u64) -> Option<String> {
    if v < 1_000_000_000 {
        return None;
    }
    let secs = if v >= 10_000_000_000_000_000 {
        v / 1_000_000_000
    } else if v >= 10_000_000_000_000 {
        v / 1_000_000
    } else if v >= 10_000_000_000 {
        v / 1_000
    } else {
        v
    };
    let h = (secs / 3600) % 24;
    let m = (secs / 60) % 60;
    let s = secs % 60;
    Some(format!("{h:02}:{m:02}:{s:02}Z"))
}

fn extract_json_ts(map: &Map<String, Value>) -> Option<Cow<'_, str>> {
    for key in [
        "ts",
        "timestamp",
        "time",
        "@timestamp",
        "@t",
        "Timestamp",
        "ObservedTimestamp",
        "timeUnixNano",
        "observedTimeUnixNano",
        "datetime",
        "date",
        "t",
    ] {
        if let Some(val) = map.get(key) {
            match val {
                Value::String(s) if !s.is_empty() => {
                    let trimmed = s.trim();
                    if matches!(key, "timeUnixNano" | "observedTimeUnixNano")
                        && trimmed.len() >= 10
                        && trimmed.bytes().all(|b| b.is_ascii_digit())
                        && let Ok(v) = trimmed.parse::<u64>()
                        && let Some(formatted) = format_epoch_ts(v)
                    {
                        return Some(Cow::Owned(formatted));
                    }
                    return Some(Cow::Borrowed(s.as_str()));
                }
                Value::Number(n) => {
                    // Unix epoch in s/ms/us/ns as integer or float (Pino/Bunyan/Zap/K8s klog/OTel JSON).
                    let v_opt = n.as_u64().or_else(|| {
                        n.as_f64()
                            .filter(|f| f.is_finite() && *f >= 1_000_000_000.0)
                            .map(|f| f as u64)
                    });
                    if let Some(formatted) = v_opt.and_then(format_epoch_ts) {
                        return Some(Cow::Owned(formatted));
                    }
                }
                _ => {}
            }
        }
    }
    None
}

struct JsonLevel {
    label: Option<Cow<'static, str>>,
    severity: Severity,
    recognized: bool,
}

fn match_named_level(t: &str) -> Option<(Cow<'static, str>, Severity)> {
    const TABLE: &[(&[&str], &str, Severity)] = &[
        (
            &["info", "inf", "i", "information"],
            "INFO",
            Severity::Routine,
        ),
        (&["debug", "dbg", "d"], "DEBUG", Severity::Routine),
        (
            &["trace", "trc", "t", "verbose"],
            "TRACE",
            Severity::Routine,
        ),
        (&["warn", "warning", "wrn", "w"], "WARN", Severity::Warning),
        (&["error", "err", "erro", "e"], "ERROR", Severity::Error),
        (&["fatal", "fata", "f"], "FATAL", Severity::Error),
        (&["crit"], "CRIT", Severity::Error),
        (&["critical"], "CRITICAL", Severity::Error),
        (&["panic"], "PANIC", Severity::Error),
        (&["dpanic"], "DPANIC", Severity::Error),
        (&["emerg"], "EMERG", Severity::Error),
        (&["emergency"], "EMERGENCY", Severity::Error),
        (&["alert"], "ALERT", Severity::Error),
        (&["severe"], "SEVERE", Severity::Error),
        (&["notice"], "NOTICE", Severity::Routine),
        (&["log"], "LOG", Severity::Routine),
    ];
    if t.len() > 12 {
        return None;
    }
    if let Some(&(_, label, sev)) = TABLE.iter().find(|(names, _, _)| any_eq_ascii_ci(t, names)) {
        return Some((Cow::Borrowed(label), sev));
    }
    // OpenTelemetry SeverityText sub-levels (`TRACE2`..`TRACE4`, `DEBUG2`..`DEBUG4`,
    // `INFO2`..`INFO4`, `WARN2`..`WARN4`, `ERROR2`..`ERROR4`, `FATAL2`..`FATAL4`).
    if t.len() >= 5
        && matches!(t.as_bytes().last(), Some(b'1'..=b'4'))
        && let Some((label, sev)) = TABLE
            .iter()
            .find(|(names, _, _)| any_eq_ascii_ci(&t[..t.len() - 1], names))
            .map(|&(_, label, sev)| (label, sev))
    {
        return Some((Cow::Borrowed(label), sev));
    }
    None
}

fn parse_otel_severity_num(v: u64) -> Option<(Cow<'static, str>, Severity)> {
    // OpenTelemetry Log Data Model SeverityNumber scale (1..=24).
    match v {
        1..=4 => Some((Cow::Borrowed("TRACE"), Severity::Routine)),
        5..=8 => Some((Cow::Borrowed("DEBUG"), Severity::Routine)),
        9..=12 => Some((Cow::Borrowed("INFO"), Severity::Routine)),
        13..=16 => Some((Cow::Borrowed("WARN"), Severity::Warning)),
        17..=20 => Some((Cow::Borrowed("ERROR"), Severity::Error)),
        21..=24 => Some((Cow::Borrowed("FATAL"), Severity::Error)),
        _ => None,
    }
}

fn parse_level_num(v: u64, syslog_scale: bool) -> Option<(Cow<'static, str>, Severity)> {
    if syslog_scale {
        // RFC 5424 syslog severity scale: 0..=3 Error, 4 Warning, 5..=7 Routine.
        return match v {
            0 => Some((Cow::Borrowed("EMERG"), Severity::Error)),
            1 => Some((Cow::Borrowed("ALERT"), Severity::Error)),
            2 => Some((Cow::Borrowed("CRIT"), Severity::Error)),
            3 => Some((Cow::Borrowed("ERROR"), Severity::Error)),
            4 => Some((Cow::Borrowed("WARN"), Severity::Warning)),
            5 => Some((Cow::Borrowed("NOTICE"), Severity::Routine)),
            6 => Some((Cow::Borrowed("INFO"), Severity::Routine)),
            7 => Some((Cow::Borrowed("DEBUG"), Severity::Routine)),
            _ => None,
        };
    }
    // Pino / Bunyan numeric log levels.
    Some(match v {
        0..=15 => (Cow::Borrowed("TRACE"), Severity::Routine),
        16..=25 => (Cow::Borrowed("DEBUG"), Severity::Routine),
        26..=35 => (Cow::Borrowed("INFO"), Severity::Routine),
        36..=45 => (Cow::Borrowed("WARN"), Severity::Warning),
        46..=55 => (Cow::Borrowed("ERROR"), Severity::Error),
        _ => (Cow::Borrowed("FATAL"), Severity::Error),
    })
}

fn parse_level_str(t: &str, syslog_scale: bool) -> Option<(Cow<'static, str>, Severity)> {
    if let Ok(v) = t.parse::<u64>() {
        return parse_level_num(v, syslog_scale);
    }
    if let Some(found) = match_named_level(t) {
        return Some(found);
    }
    // Go `log/slog` extended levels such as `"ERROR+4"`, `"WARN+1"`, `"DEBUG-4"`.
    if let Some((base, offset)) = t.split_once(['+', '-'])
        && !offset.is_empty()
        && offset.bytes().all(|b| b.is_ascii_digit())
        && let Some((_, sev)) = match_named_level(base.trim())
    {
        return Some((Cow::Owned(t.to_ascii_uppercase()), sev));
    }
    None
}

fn extract_json_level_value(val: &Value, syslog_scale: bool) -> Option<JsonLevel> {
    match val {
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                return None;
            }
            if let Some((label, severity)) = parse_level_str(t, syslog_scale) {
                Some(JsonLevel {
                    label: Some(label),
                    severity,
                    recognized: true,
                })
            } else {
                Some(JsonLevel {
                    label: Some(Cow::Owned(t.to_ascii_uppercase())),
                    severity: Severity::Routine,
                    recognized: false,
                })
            }
        }
        Value::Number(n) => {
            let v = n.as_u64()?;
            let (label, severity) = parse_level_num(v, syslog_scale)?;
            Some(JsonLevel {
                label: Some(label),
                severity,
                recognized: true,
            })
        }
        Value::Object(inner) => {
            // Nested level objects (e.g. `{"level":{"name":"ERROR"}}` or `{"level":{"label":"warn"}}`).
            let mut fallback = None;
            for key in ["name", "label", "level", "severity", "value"] {
                if let Some(nested) = inner.get(key)
                    && let Some(found) = extract_json_level_value(nested, syslog_scale)
                {
                    if found.recognized {
                        return Some(found);
                    }
                    if fallback.is_none() {
                        fallback = Some(found);
                    }
                }
            }
            fallback
        }
        _ => None,
    }
}

fn extract_json_level(map: &Map<String, Value>) -> JsonLevel {
    let mut fallback: Option<JsonLevel> = None;
    for key in [
        "level",
        "@l",
        "Level",
        "severity",
        "SeverityText",
        "severityText",
        "severity_text",
        "lvl",
        "log.level",
        "levelname",
        "priority",
        "PRIORITY",
    ] {
        let syslog_scale = key.eq_ignore_ascii_case("priority");
        if let Some(val) = map.get(key)
            && let Some(found) = extract_json_level_value(val, syslog_scale)
        {
            if found.recognized {
                return found;
            }
            if fallback.is_none() {
                fallback = Some(found);
            }
        }
    }
    // OpenTelemetry numeric SeverityNumber (1..=24).
    for key in ["SeverityNumber", "severityNumber", "severity_number"] {
        if let Some(val) = map.get(key) {
            let num = val
                .as_u64()
                .or_else(|| val.as_str().and_then(|s| s.trim().parse::<u64>().ok()));
            if let Some((label, severity)) = num.and_then(parse_otel_severity_num) {
                return JsonLevel {
                    label: Some(label),
                    severity,
                    recognized: true,
                };
            }
        }
    }
    // ECS / Datadog / Logstash nested `{"log": {"level": "error"}}` object.
    if let Some(Value::Object(log_obj)) = map.get("log") {
        for key in ["level", "severity", "lvl", "priority"] {
            let syslog_scale = key == "priority";
            if let Some(val) = log_obj.get(key)
                && let Some(found) = extract_json_level_value(val, syslog_scale)
            {
                if found.recognized {
                    return found;
                }
                if fallback.is_none() {
                    fallback = Some(found);
                }
            }
        }
    }
    fallback.unwrap_or(JsonLevel {
        label: None,
        severity: Severity::Routine,
        recognized: false,
    })
}

fn extract_json_string<'a>(map: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a str> {
    for &key in keys {
        if let Some(Value::String(s)) = map.get(key)
            && !s.trim().is_empty()
        {
            return Some(s.trim());
        }
    }
    None
}

fn extract_json_service(map: &Map<String, Value>) -> Option<&str> {
    // Check explicit service/logger/controller keys BEFORE `name`, because
    // Kubernetes `controller-runtime` sets `"controller"` to the controller
    // and `"name"` to the per-reconcile Kubernetes object name (`ord-42`, ...).
    if let Some(svc) = extract_json_string(
        map,
        &[
            "service",
            "service.name",
            "SourceContext",
            "logger",
            "controller",
            "component",
            "module",
            "target",
            "app",
            "subsystem",
        ],
    ) {
        return Some(svc);
    }
    // Avoid promoting K8s resource instance `"name"` when `"controllerKind"` /
    // `"namespace"` / `"reconcileID"` indicate a Kubernetes object context.
    let is_k8s_object_ctx = map.contains_key("reconcileID")
        || map.contains_key("controllerKind")
        || map.contains_key("controllerGroup");
    if !is_k8s_object_ctx && let Some(svc) = extract_json_string(map, &["name"]) {
        return Some(svc);
    }
    // OpenTelemetry `Resource` / `resource` (`{"service.name": "..."}` or OTLP attributes array).
    for res_key in ["Resource", "resource"] {
        if let Some(Value::Object(res)) = map.get(res_key) {
            if let Some(svc) = extract_json_string(res, &["service.name", "service"]) {
                return Some(svc);
            }
            if let Some(Value::Array(attrs)) = res.get("attributes") {
                for item in attrs {
                    if let Value::Object(attr) = item
                        && attr.get("key").and_then(Value::as_str) == Some("service.name")
                        && let Some(Value::Object(val_obj)) = attr.get("value")
                        && let Some(Value::String(s)) = val_obj.get("stringValue")
                        && !s.trim().is_empty()
                    {
                        return Some(s.trim());
                    }
                }
            }
        }
    }
    None
}

fn extract_json_msg(map: &Map<String, Value>) -> Option<&str> {
    if let Some(msg) = extract_json_string(
        map,
        &[
            "msg",
            "message",
            "@m",
            "@mt",
            "RenderedMessage",
            "MessageTemplate",
            "event",
            "text",
            "log",
            "body",
            "Body",
        ],
    ) {
        return Some(msg);
    }
    // OTLP AnyValue `{"body": {"stringValue": "..."}}` or `{"Body": {"stringValue": "..."}}`.
    for key in ["body", "Body"] {
        if let Some(Value::Object(obj)) = map.get(key)
            && let Some(Value::String(s)) = obj.get("stringValue")
            && !s.trim().is_empty()
        {
            return Some(s.trim());
        }
    }
    None
}

fn otel_attributes(map: &Map<String, Value>) -> Option<&Map<String, Value>> {
    for key in ["Attributes", "attributes"] {
        if let Some(Value::Object(obj)) = map.get(key) {
            return Some(obj);
        }
    }
    None
}

fn is_truthy_error_value(val: &Value) -> bool {
    match val {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_u64() != Some(0) && n.as_f64() != Some(0.0),
        Value::String(s) => {
            let t = s.trim();
            !t.is_empty() && !t.eq_ignore_ascii_case("null") && !t.eq_ignore_ascii_case("none")
        }
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

fn handle_json_log(
    collector: &mut Collector,
    stream: &str,
    line_no: usize,
    prefix_service: Option<&str>,
    parsed: ParsedJson<'_>,
) {
    let map = &parsed.map;
    let json_service = extract_json_service(map);
    let service = prefix_service.or(json_service);
    let bucket = collector.note_service(service);

    let level = extract_json_level(map);
    let mut severity = level.severity;
    let msg = extract_json_msg(map);

    // Check for non-empty error payload fields (`err`, `error`, `exception`, `@x`, `Exception`, `stack`, etc.).
    let has_err_field = [
        "err",
        "error",
        "errorVerbose",
        "exception",
        "Exception",
        "@x",
        "exc_info",
        "stack",
        "stacktrace",
        "stack_trace",
        "stackTrace",
        "traceback",
        "panic",
    ]
    .iter()
    .any(|k| map.get(*k).is_some_and(is_truthy_error_value))
        || otel_attributes(map).is_some_and(|attrs| {
            [
                "exception.message",
                "exception.stacktrace",
                "exception.type",
                "error.type",
                "error",
            ]
            .iter()
            .any(|k| attrs.get(*k).is_some_and(is_truthy_error_value))
        });
    if has_err_field && severity < Severity::Error {
        severity = Severity::Error;
    }

    // Check for HTTP 5xx numeric status field (top-level or OTel `Attributes`).
    let status_is_5xx = |m: &Map<String, Value>| {
        [
            "status",
            "status_code",
            "http_status",
            "http.status_code",
            "http.response.status_code",
        ]
        .iter()
        .any(|k| {
            m.get(*k)
                .and_then(Value::as_u64)
                .is_some_and(|code| (500..=599).contains(&code))
        })
    };
    let has_5xx = status_is_5xx(map) || otel_attributes(map).is_some_and(status_is_5xx);
    if has_5xx && severity < Severity::Error {
        severity = Severity::Error;
    }

    // If no recognized explicit level was set, infer severity from the message text
    // (or synthesized summary when no standard message key is present).
    let mut synth_summary: Option<String> = None;
    if !level.recognized {
        if let Some(m) = msg {
            severity = severity.max(classify_plain_severity(m, false));
        } else {
            let synth = synthesize_json_summary(map);
            severity = severity.max(classify_plain_severity(&synth, false));
            synth_summary = Some(synth);
        }
    } else if severity == Severity::Routine
        && let Some(m) = msg
    {
        // Even on an INFO JSON entry, escalate unmistakable crash/panic/OOM messages.
        if any_contains_ascii_ci(
            m,
            &[
                "panic",
                "oomkilled",
                "out of memory",
                "unhandled exception",
                "fatal:",
            ],
        ) {
            severity = Severity::Error;
        }
    }

    let level_label = level.label.unwrap_or(match severity {
        Severity::Error => Cow::Borrowed("ERROR"),
        Severity::Warning => Cow::Borrowed("WARN"),
        Severity::Routine => Cow::Borrowed("INFO"),
    });

    if severity != Severity::Routine {
        let (header, frames, omitted, sig) = format_json_error(map, &level_label, msg);
        let order = collector.next_order;
        collector.next_order += 1;
        let line_ref = LineRef::single(stream, line_no);
        let service_owned = service.map(str::to_owned);
        let key = ErrorKey {
            severity,
            service: service_owned.clone(),
            signature: sig,
        };
        let entry = ErrorEntry {
            severity,
            service: service_owned,
            header: truncate_preserving_redaction(&header, MAX_ERROR_LINE_BYTES).into_owned(),
            frames,
            middle_causes: Vec::new(),
            omitted_frames: omitted,
            count: 1,
            first: line_ref.clone(),
            last: line_ref,
            order,
        };
        collector.add_error_entry(key, entry);
        return;
    }

    let ts = extract_json_ts(map).or_else(|| parsed.leading_ts.map(Cow::Borrowed));

    // Routine JSON log: fold by (service, level, normalized_msg) with zero alloc on hit.
    collector.scratch.clear();
    collector.scratch.push_str(&level_label);
    collector.scratch.push(' ');
    if let Some(m) = msg {
        append_normalized_template(m, &mut collector.scratch);
        collector.record_routine_from_scratch(
            stream,
            line_no,
            bucket,
            service,
            ts.as_deref(),
            || format!("{level_label} {}", collapse_spaces_cow(m)),
        );
    } else {
        let synth = synth_summary.unwrap_or_else(|| synthesize_json_summary(map));
        append_normalized_template(&synth, &mut collector.scratch);
        collector.record_routine_from_scratch(
            stream,
            line_no,
            bucket,
            service,
            ts.as_deref(),
            || format!("{level_label} {synth}"),
        );
    }
}

fn format_json_error(
    map: &Map<String, Value>,
    level: &str,
    msg: Option<&str>,
) -> (String, Vec<String>, usize, String) {
    let mut header = String::from(level);
    let mut sig = String::from(level);
    if let Some(m) = msg {
        header.push(' ');
        header.push_str(&collapse_spaces_cow(m));
        sig.push(' ');
        append_normalized_template(m, &mut sig);
    }

    // Collect embedded stack traces (top-level Zap/slog/zerolog/Pino/Serilog/structlog,
    // Zap `errorVerbose`, OTel `Attributes.exception.stacktrace`, nested inside `err`/`error`,
    // or Go zerolog structured array `"stack": [{"func":...,"source":...,"line":...}]`).
    let mut stack_text: Option<Cow<'_, str>> = None;
    for key in [
        "stack",
        "stacktrace",
        "stack_trace",
        "stackTrace",
        "traceback",
        "exc_info",
        "@x",
        "Exception",
    ] {
        if let Some(val) = map.get(key) {
            match val {
                Value::String(s) if !s.trim().is_empty() => {
                    stack_text = Some(Cow::Borrowed(s.as_str()));
                    break;
                }
                Value::Array(arr) if !arr.is_empty() => {
                    if let Some(rendered) = format_zerolog_stack_array(arr) {
                        stack_text = Some(Cow::Owned(rendered));
                        break;
                    }
                }
                _ => {}
            }
        }
    }
    if stack_text.is_none() {
        for key in ["errorVerbose", "exception"] {
            if let Some(Value::String(s)) = map.get(key)
                && s.contains('\n')
                && !s.trim().is_empty()
            {
                stack_text = Some(Cow::Borrowed(s.as_str()));
                break;
            }
        }
    }
    if stack_text.is_none()
        && let Some(attrs) = otel_attributes(map)
        && let Some(Value::String(s)) = attrs.get("exception.stacktrace")
        && !s.trim().is_empty()
    {
        stack_text = Some(Cow::Borrowed(s.as_str()));
    }
    if stack_text.is_none() {
        for key in ["err", "error"] {
            if let Some(Value::Object(inner)) = map.get(key)
                && let Some(Value::String(s)) = inner
                    .get("stack")
                    .or_else(|| inner.get("stacktrace"))
                    .or_else(|| inner.get("stack_trace"))
                    .or_else(|| inner.get("stackTrace"))
                    .or_else(|| inner.get("traceback"))
                    .or_else(|| inner.get("exc_info"))
                && !s.trim().is_empty()
            {
                stack_text = Some(Cow::Borrowed(s.as_str()));
                break;
            }
        }
    }

    // Render error fields first (preserving exact values), then short context fields.
    let mut details = Vec::new();
    let mut sig_details = Vec::new();
    let priority_keys = [
        "err",
        "error",
        "exception",
        "reason",
        "cause",
        "code",
        "status",
        "status_code",
        "method",
        "path",
        "route",
        "caller",
        "req_id",
        "request_id",
    ];
    let skip_keys = [
        "ts",
        "timestamp",
        "time",
        "@timestamp",
        "@t",
        "Timestamp",
        "ObservedTimestamp",
        "timeUnixNano",
        "observedTimeUnixNano",
        "datetime",
        "date",
        "t",
        "level",
        "@l",
        "Level",
        "severity",
        "SeverityText",
        "severityText",
        "severity_text",
        "SeverityNumber",
        "severityNumber",
        "severity_number",
        "lvl",
        "log.level",
        "levelname",
        "priority",
        "PRIORITY",
        "msg",
        "message",
        "@m",
        "@mt",
        "RenderedMessage",
        "MessageTemplate",
        "event",
        "text",
        "log",
        "body",
        "Body",
        "service",
        "service.name",
        "SourceContext",
        "Resource",
        "resource",
        "logger",
        "controller",
        "component",
        "module",
        "target",
        "app",
        "name",
        "subsystem",
        "stack",
        "stacktrace",
        "stack_trace",
        "stackTrace",
        "errorVerbose",
        "traceback",
        "exc_info",
        "@x",
        "Exception",
        "source",
        "pid",
        "hostname",
        "v",
    ];

    for &key in &priority_keys {
        if key == "exception"
            && stack_text.is_some()
            && map
                .get("exception")
                .and_then(Value::as_str)
                .is_some_and(|s| s.contains('\n'))
        {
            continue;
        }
        if let Some(val) = map.get(key)
            && !val.is_null()
        {
            let formatted = format_json_field_value(val, true);
            if !formatted.is_empty() {
                details.push(format!("{key}={formatted}"));
                // Include semantic error fields in dedup signature, excluding volatile request IDs.
                if !matches!(key, "req_id" | "request_id") {
                    sig_details.push(format!("{key}={}", normalize_template(&formatted)));
                }
            }
        }
    }
    if let Some(attrs) = otel_attributes(map) {
        for &key in &[
            "error.type",
            "exception.type",
            "exception.message",
            "http.status_code",
            "http.response.status_code",
            "http.method",
            "http.request.method",
            "http.route",
            "url.path",
        ] {
            if let Some(val) = attrs.get(key)
                && !val.is_null()
            {
                let formatted = format_json_field_value(val, true);
                if !formatted.is_empty() {
                    details.push(format!("{key}={formatted}"));
                    sig_details.push(format!("{key}={}", normalize_template(&formatted)));
                }
            }
        }
    }

    // Concisely format Go `log/slog` `source` object (`{"function":...,"file":...,"line":N}`).
    if let Some(Value::Object(src)) = map.get("source")
        && let Some(loc) = format_slog_source(src)
    {
        details.push(format!("source={loc}"));
        sig_details.push(format!("source={}", normalize_template(&loc)));
    }

    // Add remaining concise non-metadata fields so no useful error context is dropped.
    let mut extra_budget = 4usize;
    for (key, val) in map {
        if extra_budget == 0 {
            break;
        }
        if priority_keys.contains(&key.as_str())
            || skip_keys.contains(&key.as_str())
            || val.is_null()
        {
            continue;
        }
        let formatted = format_json_field_value(val, false);
        if !formatted.is_empty() && formatted.len() <= 80 {
            details.push(format!("{key}={formatted}"));
            if !matches!(
                key.as_str(),
                "trace_id"
                    | "span_id"
                    | "correlation_id"
                    | "reconcileID"
                    | "reconcile_id"
                    | "rid"
                    | "cid"
                    | "id"
                    | "latency"
                    | "latency_ms"
                    | "duration"
                    | "duration_ms"
                    | "elapsed"
                    | "elapsed_ms"
            ) {
                sig_details.push(format!("{key}={}", normalize_template(&formatted)));
            }
            extra_budget -= 1;
        }
    }

    if !details.is_empty() {
        header.push_str(" | ");
        header.push_str(&details.join(" "));
    }
    if !sig_details.is_empty() {
        sig.push_str(" | ");
        sig.push_str(&sig_details.join(" "));
    }

    let (frames, omitted) = match stack_text {
        Some(raw_stack) => {
            // Collapse external/runtime frames in long embedded multi-line stack traces
            // (Go zap/controller-runtime/slog, Node, Python, Java, Rust) before head/tail
            // clipping so user frames in the middle of deep stacks stay pinned.
            let collapsed = crate::stacktrace::collapse(&raw_stack, None, None);
            let stack_src = collapsed.as_deref().unwrap_or(raw_stack.as_ref());
            let lines: Vec<String> = stack_src
                .lines()
                .map(|l| l.trim_end())
                .filter(|l| !l.trim().is_empty())
                .map(|l| {
                    let formatted = if l.starts_with('\t') {
                        format!("    {}", l.trim_start())
                    } else {
                        format!("  {}", l.trim_start())
                    };
                    truncate_preserving_redaction(&formatted, MAX_FRAME_LINE_BYTES).into_owned()
                })
                .collect();
            if lines.len() > MAX_FRAMES_HEAD + MAX_FRAMES_TAIL {
                let omitted = lines.len() - MAX_FRAMES_HEAD - MAX_FRAMES_TAIL;
                let mut kept = Vec::with_capacity(MAX_FRAMES_HEAD + MAX_FRAMES_TAIL);
                kept.extend_from_slice(&lines[..MAX_FRAMES_HEAD]);
                kept.extend_from_slice(&lines[lines.len() - MAX_FRAMES_TAIL..]);
                (kept, omitted)
            } else {
                (lines, 0)
            }
        }
        None => (Vec::new(), 0),
    };

    if let Some(first_frame) = frames.first() {
        sig.push('\n');
        append_normalized_template(first_frame.trim(), &mut sig);
    }
    if frames.len() > 1
        && let Some(last_frame) = frames.last()
    {
        sig.push('\n');
        append_normalized_template(last_frame.trim(), &mut sig);
    }

    (header, frames, omitted, sig)
}

fn format_zerolog_stack_array(arr: &[Value]) -> Option<String> {
    let mut out = String::new();
    for item in arr {
        let Value::Object(obj) = item else {
            return None;
        };
        let func = obj.get("func").and_then(Value::as_str).unwrap_or("");
        let source = obj.get("source").and_then(Value::as_str).unwrap_or("");
        let line = obj.get("line").map(|v| match v {
            Value::String(s) => s.as_str().to_owned(),
            Value::Number(n) => n.to_string(),
            _ => String::new(),
        });
        if func.is_empty() && source.is_empty() {
            continue;
        }
        if !func.is_empty() {
            out.push_str(func);
            out.push('\n');
        }
        if !source.is_empty() {
            out.push('\t');
            out.push_str(source);
            if let Some(l) = line
                && !l.is_empty()
            {
                out.push(':');
                out.push_str(&l);
            }
            out.push('\n');
        }
    }
    (!out.is_empty()).then_some(out)
}

fn format_slog_source(src: &Map<String, Value>) -> Option<String> {
    let file = src.get("file").and_then(Value::as_str).unwrap_or("").trim();
    let func = src
        .get("function")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let line = src.get("line").and_then(Value::as_u64);
    let short_file = file.rsplit_once('/').map_or(file, |(_, tail)| tail);
    match (short_file.is_empty(), func.is_empty(), line) {
        (false, _, Some(l)) => Some(format!("{short_file}:{l}")),
        (false, _, None) => Some(short_file.to_owned()),
        (true, false, Some(l)) => Some(format!("{func}:{l}")),
        (true, false, None) => Some(func.to_owned()),
        _ => None,
    }
}

fn format_json_field_value(val: &Value, strip_nested_stack: bool) -> String {
    match val {
        Value::Null => String::new(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => {
            let clean = collapse_spaces_cow(s.trim());
            if clean.contains(' ') {
                format!("\"{clean}\"")
            } else {
                clean.into_owned()
            }
        }
        Value::Object(obj) if strip_nested_stack => {
            let mut filtered = Map::new();
            for (k, v) in obj {
                if !matches!(
                    k.as_str(),
                    "stack" | "stacktrace" | "traceback" | "exc_info"
                ) {
                    filtered.insert(k.clone(), v.clone());
                }
            }
            if filtered.is_empty() {
                String::new()
            } else {
                serde_json::to_string(&Value::Object(filtered)).unwrap_or_default()
            }
        }
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

fn synthesize_json_summary(map: &Map<String, Value>) -> String {
    let skip = [
        "ts",
        "timestamp",
        "time",
        "@timestamp",
        "datetime",
        "date",
        "t",
        "level",
        "severity",
        "lvl",
        "log.level",
        "levelname",
        "priority",
        "service",
        "service.name",
        "logger",
        "component",
        "module",
        "target",
        "app",
        "name",
        "subsystem",
        "pid",
        "hostname",
        "v",
    ];
    let mut parts = Vec::new();
    for (k, v) in map {
        if skip.contains(&k.as_str()) || v.is_null() {
            continue;
        }
        let formatted = format_json_field_value(v, false);
        if !formatted.is_empty() {
            parts.push(format!("{k}={formatted}"));
        }
        if parts.len() >= 6 {
            break;
        }
    }
    if parts.is_empty() {
        "{}".to_owned()
    } else {
        parts.join(" ")
    }
}

// ---------------------------------------------------------------------------
// Structured `logfmt` log parsing (Go slog, Prometheus, Loki, Grafana, Traefik, HashiCorp)

struct ParsedLogfmt<'a> {
    pairs: Vec<(&'a str, Cow<'a, str>)>,
}

fn is_logfmt_key_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || matches!(b, b'_' | b'@')
}

fn is_logfmt_key_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'/' | b'@')
}

fn unescape_logfmt_quoted(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn is_logfmt_level_key(key: &str) -> bool {
    any_eq_ascii_ci(key, &["level", "lvl", "severity", "log.level", "levelname"])
}

fn is_logfmt_ts_key(key: &str) -> bool {
    any_eq_ascii_ci(
        key,
        &["time", "ts", "t", "timestamp", "@timestamp", "datetime"],
    )
}

fn is_logfmt_msg_key(key: &str) -> bool {
    any_eq_ascii_ci(key, &["msg", "message"])
}

fn is_logfmt_status_key(key: &str) -> bool {
    any_eq_ascii_ci(
        key,
        &[
            "status",
            "status_code",
            "http_status",
            "http.status",
            "http.status_code",
            "resp.status",
        ],
    )
}

fn is_logfmt_err_key(key: &str) -> bool {
    any_eq_ascii_ci(
        key,
        &[
            "err",
            "error",
            "exception",
            "panic",
            "err.msg",
            "error.message",
        ],
    )
}

fn is_logfmt_path_key(key: &str) -> bool {
    any_eq_ascii_ci(
        key,
        &[
            "path",
            "uri",
            "url",
            "route",
            "request_uri",
            "http.target",
            "url.path",
            "http.route",
        ],
    )
}

fn is_logfmt_volatile_id_key(key: &str) -> bool {
    any_eq_ascii_ci(
        key,
        &[
            "req_id",
            "request_id",
            "reqid",
            "trace_id",
            "traceid",
            "span_id",
            "spanid",
            "correlation_id",
            "corr_id",
            "session_id",
            "job_id",
            "task_id",
            "tx_id",
            "txn_id",
            "pod_uid",
            "rid",
            "cid",
            "x-request-id",
            "x_request_id",
            "x-trace-id",
            "x-correlation-id",
        ],
    )
}

fn is_logfmt_duration_key(key: &str) -> bool {
    any_eq_ascii_ci(
        key,
        &[
            "duration",
            "duration_ms",
            "dur",
            "latency",
            "latency_ms",
            "elapsed",
            "elapsed_ms",
            "took",
            "rtt",
            "response_time",
            "upstream_response_time",
        ],
    )
}

fn match_logfmt_level(
    val: &str,
    allow_single_letter: bool,
) -> Option<(Cow<'static, str>, Severity)> {
    let t = val.trim();
    if t.is_empty() || t.len() > 14 {
        return None;
    }
    if t.len() == 1 && !allow_single_letter {
        return None;
    }
    if let Some(found) = match_named_level(t) {
        return Some(found);
    }
    // Go `log/slog` extended levels such as `ERROR+4`, `WARN+1`, `INFO-2`.
    if let Some((base, offset)) = t.split_once(['+', '-'])
        && !offset.is_empty()
        && offset.bytes().all(|b| b.is_ascii_digit())
        && base.len() >= 2
        && let Some((_, sev)) = match_named_level(base.trim())
    {
        return Some((Cow::Owned(t.to_ascii_uppercase()), sev));
    }
    None
}

fn looks_like_logfmt_ts(val: &str) -> bool {
    let t = val.trim();
    if t.len() < 8 {
        return false;
    }
    let digits = t.bytes().filter(u8::is_ascii_digit).count();
    if t.contains(':') && digits >= 6 {
        return true;
    }
    // Unix epoch in seconds/ms/us/ns (integer or float >= 1_000_000_000).
    let int_part = t.split_once('.').map_or(t, |(head, _)| head);
    int_part.len() >= 9
        && int_part.len() <= 19
        && int_part.bytes().all(|b| b.is_ascii_digit())
        && int_part.parse::<u64>().is_ok_and(|v| v >= 1_000_000_000)
}

fn is_truthy_logfmt_error(val: &str) -> bool {
    let t = val.trim();
    if t.is_empty() {
        return false;
    }
    !any_eq_ascii_ci(
        t,
        &[
            "nil", "<nil>", "null", "none", "false", "0", "ok", "no", "-",
        ],
    )
}

fn parse_http_status_code(val: &str) -> Option<u16> {
    let t = val.trim();
    if t.len() != 3 || !t.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let code = t.parse::<u16>().ok()?;
    (100..=599).contains(&code).then_some(code)
}

fn try_parse_logfmt_log(body: &str) -> Option<ParsedLogfmt<'_>> {
    let line = body.trim_end();
    let bytes = line.as_bytes();
    let len = bytes.len();
    if len < 5 || !line.contains('=') || !is_logfmt_key_start(bytes[0]) {
        return None;
    }

    let mut pairs: Vec<(&str, Cow<'_, str>)> = Vec::with_capacity(8);
    let mut i = 0usize;
    while i < len {
        while i < len && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
        if i >= len {
            break;
        }
        let key_start = i;
        if !is_logfmt_key_start(bytes[i]) {
            return None;
        }
        i += 1;
        while i < len && is_logfmt_key_byte(bytes[i]) {
            i += 1;
        }
        let key_len = i - key_start;
        if key_len == 0 || key_len > 64 || i >= len || bytes[i] != b'=' {
            return None;
        }
        let key = &line[key_start..i];
        i += 1; // consume '='

        let val = if i >= len || matches!(bytes[i], b' ' | b'\t') {
            Cow::Borrowed("")
        } else if bytes[i] == b'"' {
            i += 1; // consume opening '"'
            let val_start = i;
            let mut has_escape = false;
            while i < len {
                if bytes[i] == b'\\' {
                    has_escape = true;
                    i += 2;
                    if i > len {
                        return None;
                    }
                } else if bytes[i] == b'"' {
                    break;
                } else {
                    i += 1;
                }
            }
            if i >= len || bytes[i] != b'"' {
                return None;
            }
            let raw_val = &line[val_start..i];
            i += 1; // consume closing '"'
            if i < len && !matches!(bytes[i], b' ' | b'\t') {
                return None;
            }
            if has_escape {
                Cow::Owned(unescape_logfmt_quoted(raw_val))
            } else {
                Cow::Borrowed(raw_val)
            }
        } else {
            let val_start = i;
            while i < len && !matches!(bytes[i], b' ' | b'\t') {
                if bytes[i] == b'"' {
                    return None;
                }
                // Keep `[REDACTED ...]` markers with internal spaces intact inside unquoted values.
                if bytes[i] == b'['
                    && i + 10 <= len
                    && contains_ascii_ci(&bytes[i + 1..(i + 10).min(len)], b"redacted")
                    && let Some(rel_close) = line[i..].find(']')
                {
                    i += rel_close + 1;
                    continue;
                }
                i += 1;
            }
            Cow::Borrowed(&line[val_start..i])
        };

        pairs.push((key, val));
        if pairs.len() > 128 {
            return None;
        }
    }

    if pairs.len() < 2 {
        return None;
    }

    let has_valid_ts = pairs
        .iter()
        .any(|(k, v)| is_logfmt_ts_key(k) && looks_like_logfmt_ts(v));
    let has_msg_key = pairs.iter().any(|(k, _)| is_logfmt_msg_key(k));
    let allow_single = has_valid_ts || has_msg_key;
    let has_valid_level = pairs
        .iter()
        .any(|(k, v)| is_logfmt_level_key(k) && match_logfmt_level(v, allow_single).is_some());

    // Fail closed on arbitrary key=value lines, shell env vars, or code assignments.
    if !(has_valid_level || (has_valid_ts && has_msg_key)) {
        return None;
    }

    Some(ParsedLogfmt { pairs })
}

fn extract_logfmt_ts<'a>(pairs: &'a [(&'a str, Cow<'a, str>)]) -> Option<Cow<'a, str>> {
    for (k, v) in pairs {
        if is_logfmt_ts_key(k) && !v.trim().is_empty() {
            let t = v.trim();
            let int_part = t.split_once('.').map_or(t, |(head, _)| head);
            if int_part.len() >= 9
                && int_part.len() <= 19
                && int_part.bytes().all(|b| b.is_ascii_digit())
                && let Ok(num) = int_part.parse::<u64>()
                && let Some(formatted) = format_epoch_ts(num)
            {
                return Some(Cow::Owned(formatted));
            }
            return Some(Cow::Borrowed(t));
        }
    }
    None
}

fn extract_logfmt_service<'a>(pairs: &'a [(&'a str, Cow<'a, str>)]) -> Option<(&'a str, &'a str)> {
    const SERVICE_KEYS: &[&str] = &[
        "service",
        "service.name",
        "component",
        "logger",
        "app",
        "subsystem",
        "caller",
    ];
    for &wanted in SERVICE_KEYS {
        for (k, v) in pairs {
            if k.eq_ignore_ascii_case(wanted) {
                let t = v.trim();
                if !t.is_empty() && !any_eq_ascii_ci(t, &["nil", "<nil>", "null", "none", "-"]) {
                    return Some((*k, t));
                }
            }
        }
    }
    None
}

fn format_logfmt_val(val: &str) -> String {
    let clean = collapse_spaces_cow(val.trim());
    if clean.is_empty() {
        "\"\"".to_owned()
    } else if clean.contains(' ') {
        format!("\"{clean}\"")
    } else {
        clean.into_owned()
    }
}

fn has_redacted_marker(text: &str) -> bool {
    text.contains('[') && contains_ascii_ci(text.as_bytes(), b"redacted")
}

fn append_normalized_logfmt_kv(key: &str, val: &str, out: &mut String) {
    out.push_str(key);
    out.push('=');
    let trimmed = val.trim();
    if trimmed.is_empty() {
        out.push_str("\"\"");
        return;
    }
    if has_redacted_marker(trimmed) {
        let mut norm = String::with_capacity(trimmed.len());
        append_normalized_template(trimmed, &mut norm);
        if norm.contains(' ') {
            out.push('"');
            out.push_str(&norm);
            out.push('"');
        } else {
            out.push_str(&norm);
        }
        return;
    }
    if is_logfmt_status_key(key) && parse_http_status_code(trimmed).is_some() {
        out.push_str(trimmed);
        return;
    }
    if is_logfmt_volatile_id_key(key) {
        out.push_str("<id>");
        return;
    }
    if is_logfmt_path_key(key) {
        let norm_path = normalize_http_path(trimmed);
        if norm_path.contains(' ') {
            out.push('"');
            out.push_str(&norm_path);
            out.push('"');
        } else {
            out.push_str(&norm_path);
        }
        return;
    }
    if is_logfmt_duration_key(key) && trimmed.as_bytes()[0].is_ascii_digit() {
        out.push_str("<dur>");
        return;
    }
    let mut norm = String::with_capacity(trimmed.len());
    append_normalized_template(trimmed, &mut norm);
    if norm.contains(' ') {
        out.push('"');
        out.push_str(&norm);
        out.push('"');
    } else {
        out.push_str(&norm);
    }
}

fn format_logfmt_error(
    pairs: &[(&str, Cow<'_, str>)],
    level: &str,
    msg: Option<&str>,
    promoted_service_key: Option<&str>,
    syslog_pid: Option<&str>,
) -> (String, Vec<String>, usize, String) {
    let mut header = String::new();
    if let Some(pid) = syslog_pid {
        let _ = write!(header, "[pid {pid}] ");
    }
    header.push_str(level);
    let mut sig = String::from(level);
    if let Some(m) = msg {
        header.push(' ');
        header.push_str(&collapse_spaces_cow(m));
        sig.push(' ');
        append_normalized_template(m, &mut sig);
    }

    let mut stack_text: Option<&str> = None;
    for (k, v) in pairs {
        if any_eq_ascii_ci(k, &["stack", "stacktrace", "traceback", "exc_info"])
            && !v.trim().is_empty()
        {
            stack_text = Some(v.as_ref());
            break;
        }
    }

    let priority_keys = [
        "err",
        "error",
        "exception",
        "panic",
        "reason",
        "cause",
        "code",
        "status",
        "status_code",
        "http_status",
        "http.status",
        "http.status_code",
        "method",
        "path",
        "route",
        "uri",
        "url",
        "caller",
        "req_id",
        "request_id",
    ];

    let mut details: Vec<String> = Vec::new();
    let mut sig_details: Vec<String> = Vec::new();
    let mut emitted_indices: Vec<usize> = Vec::new();

    for &wanted in &priority_keys {
        for (idx, (k, v)) in pairs.iter().enumerate() {
            if emitted_indices.contains(&idx) || !k.eq_ignore_ascii_case(wanted) {
                continue;
            }
            if promoted_service_key.is_some_and(|pk| pk.eq_ignore_ascii_case(k)) {
                continue;
            }
            let t = v.trim();
            if t.is_empty() {
                continue;
            }
            emitted_indices.push(idx);
            details.push(format!("{k}={}", format_logfmt_val(t)));
            if !is_logfmt_volatile_id_key(k) {
                let mut sig_kv = String::with_capacity(k.len() + t.len() + 4);
                append_normalized_logfmt_kv(k, t, &mut sig_kv);
                sig_details.push(sig_kv);
            }
        }
    }

    let mut extra_budget = 4usize;
    for (idx, (k, v)) in pairs.iter().enumerate() {
        if extra_budget == 0 {
            break;
        }
        if emitted_indices.contains(&idx)
            || is_logfmt_ts_key(k)
            || is_logfmt_level_key(k)
            || is_logfmt_msg_key(k)
            || any_eq_ascii_ci(
                k,
                &["stack", "stacktrace", "traceback", "exc_info", "pid", "v"],
            )
            || promoted_service_key.is_some_and(|pk| pk.eq_ignore_ascii_case(k))
        {
            continue;
        }
        let t = v.trim();
        if t.is_empty() || t.len() > 80 {
            continue;
        }
        details.push(format!("{k}={}", format_logfmt_val(t)));
        if !is_logfmt_volatile_id_key(k) && !is_logfmt_duration_key(k) {
            let mut sig_kv = String::with_capacity(k.len() + t.len() + 4);
            append_normalized_logfmt_kv(k, t, &mut sig_kv);
            sig_details.push(sig_kv);
        }
        extra_budget -= 1;
    }

    if !details.is_empty() {
        header.push_str(" | ");
        header.push_str(&details.join(" "));
    }
    if !sig_details.is_empty() {
        sig.push_str(" | ");
        sig.push_str(&sig_details.join(" "));
    }

    let (frames, omitted) = match stack_text {
        Some(raw_stack) => {
            let lines: Vec<String> = raw_stack
                .lines()
                .map(|l| l.trim_end())
                .filter(|l| !l.trim().is_empty())
                .map(|l| {
                    truncate_preserving_redaction(
                        &format!("  {}", l.trim_start()),
                        MAX_FRAME_LINE_BYTES,
                    )
                    .into_owned()
                })
                .collect();
            if lines.len() > MAX_FRAMES_HEAD + MAX_FRAMES_TAIL {
                let omitted = lines.len() - MAX_FRAMES_HEAD - MAX_FRAMES_TAIL;
                let mut kept = Vec::with_capacity(MAX_FRAMES_HEAD + MAX_FRAMES_TAIL);
                kept.extend_from_slice(&lines[..MAX_FRAMES_HEAD]);
                kept.extend_from_slice(&lines[lines.len() - MAX_FRAMES_TAIL..]);
                (kept, omitted)
            } else {
                (lines, 0)
            }
        }
        None => (Vec::new(), 0),
    };

    if let Some(first_frame) = frames.first() {
        sig.push('\n');
        append_normalized_template(first_frame.trim(), &mut sig);
    }

    (header, frames, omitted, sig)
}

#[allow(clippy::too_many_arguments)]
fn handle_logfmt_log(
    collector: &mut Collector,
    stream: &str,
    line_no: usize,
    prefix_service: Option<&str>,
    leading_ts: Option<&str>,
    syslog_pid: Option<&str>,
    parsed: ParsedLogfmt<'_>,
) {
    let pairs = &parsed.pairs;
    let promoted_svc = if prefix_service.is_none() {
        extract_logfmt_service(pairs)
    } else {
        None
    };
    let (promoted_service_key, service) = match promoted_svc {
        Some((k, v)) => (Some(k), Some(v)),
        None => (None, prefix_service),
    };

    collector.flush_open(stream, prefix_service);
    if service != prefix_service {
        collector.flush_open(stream, service);
    }
    let bucket = collector.note_service(service);

    let mut level_label: Option<Cow<'static, str>> = None;
    let mut severity = Severity::Routine;
    let mut level_recognized = false;
    for (k, v) in pairs {
        if is_logfmt_level_key(k)
            && let Some((label, sev)) = match_logfmt_level(v, true)
        {
            level_label = Some(label);
            severity = sev;
            level_recognized = true;
            break;
        }
    }

    let msg = pairs
        .iter()
        .find(|(k, v)| is_logfmt_msg_key(k) && !v.trim().is_empty())
        .map(|(_, v)| v.trim());

    // Escalate HTTP 5xx status codes and non-empty truthy `err=`/`error=` fields
    // (keeping `err=nil`, `err=<nil>`, `err=""`, `errors=0` strictly routine).
    let has_err_field = pairs
        .iter()
        .any(|(k, v)| is_logfmt_err_key(k) && is_truthy_logfmt_error(v));
    if has_err_field && severity < Severity::Error {
        severity = Severity::Error;
    }

    let has_5xx = pairs.iter().any(|(k, v)| {
        is_logfmt_status_key(k)
            && parse_http_status_code(v).is_some_and(|code| (500..=599).contains(&code))
    });
    if has_5xx && severity < Severity::Error {
        severity = Severity::Error;
    }

    if !level_recognized {
        if let Some(m) = msg {
            severity = severity.max(classify_plain_severity(m, false));
        }
    } else if severity == Severity::Routine
        && let Some(m) = msg
        && any_contains_ascii_ci(
            m,
            &[
                "panic",
                "oomkilled",
                "out of memory",
                "unhandled exception",
                "fatal:",
            ],
        )
    {
        severity = Severity::Error;
    }

    let level_label = level_label.unwrap_or(match severity {
        Severity::Error => Cow::Borrowed("ERROR"),
        Severity::Warning => Cow::Borrowed("WARN"),
        Severity::Routine => Cow::Borrowed("INFO"),
    });

    if severity != Severity::Routine {
        let (header, frames, omitted, sig) =
            format_logfmt_error(pairs, &level_label, msg, promoted_service_key, syslog_pid);
        let order = collector.next_order;
        collector.next_order += 1;
        if !frames.is_empty() || service != prefix_service {
            let line_ref = LineRef::single(stream, line_no);
            let service_owned = service.map(str::to_owned);
            let key = ErrorKey {
                severity,
                service: service_owned.clone(),
                signature: sig,
            };
            let entry = ErrorEntry {
                severity,
                service: service_owned,
                header: truncate_preserving_redaction(&header, MAX_ERROR_LINE_BYTES).into_owned(),
                frames,
                middle_causes: Vec::new(),
                omitted_frames: omitted,
                count: 1,
                first: line_ref.clone(),
                last: line_ref,
                order,
            };
            collector.add_error_entry(key, entry);
        } else {
            // No embedded stack and same service scope: allow trailing multi-line stack
            // frames to attach cleanly to this logfmt error block.
            let block = OpenBlock {
                severity,
                service: service.map(str::to_owned),
                inferred_service: false,
                stream: stream.to_owned(),
                start_line: line_no,
                end_line: line_no,
                header,
                norm_header: sig,
                frames_head: Vec::new(),
                middle_causes: Vec::new(),
                frames_tail: VecDeque::new(),
                total_frames: 0,
                has_traceback: false,
                has_python_traceback: false,
                saw_python_exception: false,
                expect_chained_traceback: false,
                order,
            };
            collector.push_open_block(block);
        }
        return;
    }

    let ts = extract_logfmt_ts(pairs).or_else(|| leading_ts.map(Cow::Borrowed));

    // Routine logfmt: build normalized template into `collector.scratch` preserving
    // level, msg, method, normalized path, status, and non-metadata kvs.
    collector.scratch.clear();
    collector.scratch.push_str(&level_label);
    if let Some(m) = msg {
        collector.scratch.push(' ');
        append_normalized_template(m, &mut collector.scratch);
    }
    for (k, v) in pairs {
        if is_logfmt_ts_key(k)
            || is_logfmt_level_key(k)
            || is_logfmt_msg_key(k)
            || promoted_service_key.is_some_and(|pk| pk.eq_ignore_ascii_case(k))
        {
            continue;
        }
        collector.scratch.push(' ');
        append_normalized_logfmt_kv(k, v, &mut collector.scratch);
    }

    collector.record_routine_from_scratch(stream, line_no, bucket, service, ts.as_deref(), || {
        let mut sample = String::from(level_label.as_ref());
        if let Some(m) = msg {
            sample.push(' ');
            sample.push_str(&collapse_spaces_cow(m));
        }
        for (k, v) in pairs {
            if is_logfmt_ts_key(k)
                || is_logfmt_level_key(k)
                || is_logfmt_msg_key(k)
                || promoted_service_key.is_some_and(|pk| pk.eq_ignore_ascii_case(k))
            {
                continue;
            }
            sample.push(' ');
            sample.push_str(k);
            sample.push('=');
            sample.push_str(&format_logfmt_val(v));
        }
        sample
    });
}

// ---------------------------------------------------------------------------
// Rust `tracing-subscriber` & `env_logger` Log Parsing

struct ParsedRustLog<'a> {
    ts: Option<&'a str>,
    level: &'static str,
    severity: Severity,
    target: &'a str,
    spans: Option<&'a str>,
    msg: &'a str,
}

fn match_rust_level(tok: &str) -> Option<(&'static str, Severity)> {
    match tok {
        "TRACE" | "trace" => Some(("TRACE", Severity::Routine)),
        "DEBUG" | "debug" => Some(("DEBUG", Severity::Routine)),
        "INFO" | "info" => Some(("INFO", Severity::Routine)),
        "WARN" | "warn" => Some(("WARN", Severity::Warning)),
        "ERROR" | "error" => Some(("ERROR", Severity::Error)),
        _ => None,
    }
}

fn is_valid_rust_target(target: &str) -> bool {
    if target.is_empty() || target.len() > 128 || target.starts_with(':') || target.ends_with(':') {
        return false;
    }
    let Some(first) = target.as_bytes().first().copied() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return false;
    }
    let mut prev_colon = false;
    let mut colons_in_run = 0usize;
    for b in target.bytes() {
        if b == b':' {
            colons_in_run += 1;
            if colons_in_run > 2 {
                return false;
            }
            prev_colon = true;
        } else {
            if prev_colon && colons_in_run != 2 {
                return false;
            }
            prev_colon = false;
            colons_in_run = 0;
            if !(b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
                return false;
            }
        }
    }
    !prev_colon
}

/// Parse Rust `env_logger` bracketed format:
/// `[2026-12-27T10:00:01Z INFO  my_crate::orders] fetched order order_id=1042`
fn try_parse_env_logger_line(body: &str) -> Option<ParsedRustLog<'_>> {
    let rest = body.strip_prefix('[')?;
    let (header, after_close) = rest.split_once("] ")?;
    let msg = after_close.trim();
    if msg.is_empty() || header.len() < 14 {
        return None;
    }
    // Extract timestamp token (`YYYY-MM-DDTHH:MM:SS...` or `YYYY-MM-DD HH:MM:SS...`).
    let mut parts = header.split_ascii_whitespace();
    let first = parts.next()?;
    let (ts, lvl_tok) = if first.len() >= 19
        && (first.contains('T') || first.contains(':'))
        && first.as_bytes()[0].is_ascii_digit()
    {
        (first, parts.next()?)
    } else if first.len() == 10 && first.as_bytes()[4] == b'-' && first.as_bytes()[7] == b'-' {
        // `[2026-12-27 10:00:01 INFO crate::mod]`
        let second = parts.next()?;
        if second.len() < 8 || second.as_bytes()[2] != b':' {
            return None;
        }
        let ts_end = header.find(second)? + second.len();
        (&header[..ts_end], parts.next()?)
    } else {
        return None;
    };
    let (level, severity) = match_rust_level(lvl_tok)?;
    let target = parts.next()?;
    if parts.next().is_some() || !is_valid_rust_target(target) {
        return None;
    }
    Some(ParsedRustLog {
        ts: Some(ts),
        level,
        severity,
        target,
        spans: None,
        msg,
    })
}

/// Strip optional `tracing-subscriber` span prefixes (`req{id=42}: inner{k=v}: `)
/// from the front of `s`, returning `(spans_slice, remainder)`.
fn split_tracing_spans(s: &str) -> (Option<&str>, &str) {
    let mut pos = 0usize;
    let bytes = s.as_bytes();
    while pos < bytes.len() {
        let rem = &s[pos..];
        let mut i = 0usize;
        while i < rem.len()
            && (rem.as_bytes()[i].is_ascii_alphanumeric()
                || matches!(rem.as_bytes()[i], b'_' | b'-' | b':'))
        {
            i += 1;
        }
        if i == 0 || rem.as_bytes().get(i) != Some(&b'{') {
            break;
        }
        let mut depth = 0usize;
        let mut j = i;
        let mut in_quotes = false;
        while j < rem.len() {
            let b = rem.as_bytes()[j];
            if b == b'"' && (j == 0 || rem.as_bytes()[j - 1] != b'\\') {
                in_quotes = !in_quotes;
            } else if !in_quotes {
                if b == b'{' {
                    depth += 1;
                } else if b == b'}' {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        j += 1;
                        break;
                    }
                }
            }
            j += 1;
        }
        if depth != 0 || !rem[j..].starts_with(": ") {
            break;
        }
        pos += j + 2;
    }
    if pos > 0 {
        (Some(s[..pos].trim_end()), &s[pos..])
    } else {
        (None, s)
    }
}

/// Parse Rust `tracing-subscriber` fmt lines:
/// `2026-12-27T10:00:01.123456Z  INFO my_crate::orders: fetched order order_id=1042`
/// `2026-12-27T10:00:01.123456Z  INFO request{id=42}: my_crate::http: handled GET /health 200`
fn try_parse_tracing_line<'a>(
    effective_body: &'a str,
    ts: Option<&'a str>,
    had_ts: bool,
) -> Option<ParsedRustLog<'a>> {
    let had_extra_pad = effective_body.starts_with(' ');
    let rest = effective_body.trim_start_matches(' ');
    let (lvl_tok, after_lvl) = rest.split_once(' ')?;
    let (level, severity) = match_rust_level(lvl_tok)?;
    let mut cursor = after_lvl.trim_start_matches(' ');

    // Skip optional `ThreadId(02) ` field from `with_thread_ids(true)`.
    if let Some(after_tid) = cursor.strip_prefix("ThreadId(")
        && let Some(close) = after_tid.find(") ")
    {
        cursor = after_tid[close + 2..].trim_start_matches(' ');
    }

    let (spans, after_spans) = split_tracing_spans(cursor);
    let (target_colon, msg) = after_spans.split_once(": ")?;
    let target = target_colon.trim();
    let msg = msg.trim();
    if msg.is_empty() || !is_valid_rust_target(target) {
        return None;
    }
    // Require `::` in target (e.g. `crate::mod`), OR explicit tracing spans, OR
    // `tracing-subscriber` padded level with a leading timestamp.
    if !(target.contains("::") || spans.is_some() || (had_ts && had_extra_pad)) {
        return None;
    }
    Some(ParsedRustLog {
        ts,
        level,
        severity,
        target,
        spans,
        msg,
    })
}

fn handle_rust_log(
    collector: &mut Collector,
    stream: &str,
    line_no: usize,
    prefix_service: Option<&str>,
    parsed: ParsedRustLog<'_>,
) {
    let inferred = prefix_service.is_none();
    let service = prefix_service.or(Some(parsed.target));
    collector.flush_open(stream, prefix_service);
    if inferred {
        collector.flush_inferred_open(stream);
    }
    if service != prefix_service {
        collector.flush_open(stream, service);
    }
    let bucket = collector.note_service(service);

    let severity = match parsed.severity {
        Severity::Error => Severity::Error,
        Severity::Warning => Severity::Warning.max(classify_plain_severity(parsed.msg, true)),
        Severity::Routine => classify_plain_severity(parsed.msg, true),
    };

    let mut full = String::with_capacity(parsed.msg.len() + 32);
    full.push_str(parsed.level);
    if prefix_service.is_some() {
        full.push(' ');
        full.push_str(parsed.target);
        full.push(':');
    }
    if let Some(spans) = parsed.spans {
        full.push(' ');
        full.push_str(spans);
    }
    full.push(' ');
    full.push_str(parsed.msg);

    record_plain_line_with_origin(
        collector, stream, line_no, bucket, service, inferred, &full, parsed.ts, severity,
    );
}

// ---------------------------------------------------------------------------
// Python `uvicorn` / `logging` / `structlog` Structured Log Parsing

enum ParsedPythonLog<'a> {
    UvicornAccess {
        ts: Option<&'a str>,
        level: &'static str,
        level_severity: Severity,
        client: &'a str,
        method: &'a str,
        target: &'a str,
        proto: &'a str,
        status: u16,
        reason: &'a str,
        raw: &'a str,
    },
    Structured {
        ts: Option<&'a str>,
        level: &'static str,
        severity: Severity,
        logger: Option<&'a str>,
        msg: &'a str,
    },
}

fn match_python_level(tok: &str) -> Option<(&'static str, Severity)> {
    match tok.to_ascii_uppercase().as_str() {
        "DEBUG" => Some(("DEBUG", Severity::Routine)),
        "INFO" => Some(("INFO", Severity::Routine)),
        "WARN" | "WARNING" => Some(("WARN", Severity::Warning)),
        "ERROR" => Some(("ERROR", Severity::Error)),
        "CRITICAL" | "FATAL" => Some(("CRITICAL", Severity::Error)),
        _ => None,
    }
}

fn is_valid_python_logger(name: &str) -> bool {
    if name.is_empty() || name.len() > 96 {
        return false;
    }
    let Some(first) = name.as_bytes().first().copied() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn try_parse_uvicorn_access<'a>(
    trimmed: &'a str,
    ts: Option<&'a str>,
) -> Option<ParsedPythonLog<'a>> {
    // `INFO:     127.0.0.1:54321 - "GET /health HTTP/1.1" 200 OK`
    let (lvl_tok, after_colon) = trimmed.split_once(':')?;
    let (level, level_severity) = match_python_level(lvl_tok)?;
    let rest = after_colon.trim_start_matches([' ', '\t']);
    if rest.len() == after_colon.len() || rest.is_empty() {
        return None;
    }
    let (client, after_dash) = rest.split_once(" - \"")?;
    let client = client.trim();
    if client.is_empty() || client.contains(' ') || !is_access_host(client) {
        return None;
    }
    let close = find_closing_quote(after_dash)?;
    let req_line = &after_dash[..close];
    let (method, target) = parse_http_request_line(req_line, true)?;
    let proto = req_line
        .split_ascii_whitespace()
        .nth(2)
        .unwrap_or("HTTP/1.1");
    let after_req = after_dash[close + 1..].strip_prefix(' ')?.trim_start();
    let (status_tok, reason) = match after_req.split_once(' ') {
        Some((s, r)) => (s, r.trim()),
        None => (after_req, ""),
    };
    let status = parse_http_status_code(status_tok)?;
    Some(ParsedPythonLog::UvicornAccess {
        ts,
        level,
        level_severity,
        client,
        method,
        target,
        proto,
        status,
        reason,
        raw: trimmed,
    })
}

fn try_parse_structlog_console<'a>(
    trimmed: &'a str,
    ts: Option<&'a str>,
) -> Option<ParsedPythonLog<'a>> {
    // `structlog` ConsoleRenderer pads level inside brackets: `[info     ] event  k=v`
    let after_open = trimmed.strip_prefix('[')?;
    let (inside, after_close) = after_open.split_once("] ")?;
    // Require trailing whitespace inside brackets so Elixir `[info]` / `[error]` stay untouched.
    if !inside.ends_with(' ') {
        return None;
    }
    let (level, severity) = match_python_level(inside.trim())?;
    let msg = after_close.trim();
    if msg.is_empty() {
        return None;
    }
    // Optional `logger=app.orders` field in structlog ConsoleRenderer output.
    let logger = msg
        .split_ascii_whitespace()
        .find_map(|tok| tok.strip_prefix("logger="))
        .filter(|l| is_valid_python_logger(l));
    Some(ParsedPythonLog::Structured {
        ts,
        level,
        severity,
        logger,
        msg,
    })
}

fn try_parse_python_logging<'a>(
    trimmed: &'a str,
    ts: Option<&'a str>,
    had_ts: bool,
) -> Option<ParsedPythonLog<'a>> {
    // Form 1: `2026-12-27 10:00:01,123 - my_app.orders - INFO - processed order 1042`
    if had_ts
        && let Some(after_dash) = trimmed.strip_prefix("- ")
        && let Some((logger, rest1)) = after_dash.split_once(" - ")
        && let Some((lvl_tok, msg)) = rest1.split_once(" - ")
    {
        let logger = logger.trim();
        let (level, severity) = match_python_level(lvl_tok.trim())?;
        let msg = msg.trim();
        if is_valid_python_logger(logger) && !msg.is_empty() {
            return Some(ParsedPythonLog::Structured {
                ts,
                level,
                severity,
                logger: Some(logger),
                msg,
            });
        }
    }

    // Form 2: `logging.basicConfig()` default `LEVEL:logger.name:message`
    if let Some((lvl_tok, rest1)) = trimmed.split_once(':')
        && lvl_tok.bytes().all(|b| b.is_ascii_uppercase())
        && let Some((level, severity)) = match_python_level(lvl_tok)
        && !rest1.starts_with([' ', '\t'])
        && let Some((logger, msg)) = rest1.split_once(':')
    {
        let msg = msg.trim();
        if is_valid_python_logger(logger) && !msg.is_empty() {
            return Some(ParsedPythonLog::Structured {
                ts,
                level,
                severity,
                logger: Some(logger),
                msg,
            });
        }
    }
    None
}

fn try_parse_python_log<'a>(
    effective_body: &'a str,
    ts: Option<&'a str>,
    had_ts: bool,
) -> Option<ParsedPythonLog<'a>> {
    if effective_body.starts_with([' ', '\t']) {
        return None;
    }
    let trimmed = effective_body.trim();
    if trimmed.is_empty() {
        return None;
    }
    try_parse_uvicorn_access(trimmed, ts)
        .or_else(|| try_parse_structlog_console(trimmed, ts))
        .or_else(|| try_parse_python_logging(trimmed, ts, had_ts))
}

fn handle_python_log(
    collector: &mut Collector,
    stream: &str,
    line_no: usize,
    prefix_service: Option<&str>,
    parsed: ParsedPythonLog<'_>,
) {
    match parsed {
        ParsedPythonLog::UvicornAccess {
            ts,
            level,
            level_severity,
            client,
            method,
            target,
            proto,
            status,
            reason,
            raw,
        } => {
            collector.flush_open(stream, prefix_service);
            if prefix_service.is_none() {
                collector.flush_inferred_open(stream);
            }
            let bucket = collector.note_service(prefix_service);
            let norm_path = normalize_http_path(target);

            // Pin every 5xx as Error and every 4xx as Warning ahead of folded 200/204/3xx runs!
            let status_severity = if (500..=599).contains(&status) {
                Severity::Error
            } else if (400..=499).contains(&status) {
                Severity::Warning
            } else {
                Severity::Routine
            };
            let severity = level_severity.max(status_severity);

            if severity != Severity::Routine {
                let mut sig = String::with_capacity(norm_path.len() + 32);
                let _ = write!(
                    sig,
                    "{level} <ip> - \"{method} {norm_path} {proto}\" {status}"
                );
                let order = collector.next_order;
                collector.next_order += 1;
                let block = OpenBlock {
                    severity,
                    service: prefix_service.map(str::to_owned),
                    inferred_service: false,
                    stream: stream.to_owned(),
                    start_line: line_no,
                    end_line: line_no,
                    header: collapse_spaces(raw),
                    norm_header: sig,
                    frames_head: Vec::new(),
                    middle_causes: Vec::new(),
                    frames_tail: VecDeque::new(),
                    total_frames: 0,
                    has_traceback: false,
                    has_python_traceback: false,
                    saw_python_exception: false,
                    expect_chained_traceback: false,
                    order,
                };
                collector.push_open_block(block);
                return;
            }

            collector.scratch.clear();
            let _ = write!(
                collector.scratch,
                "{level} <ip> - \"{method} {norm_path} {proto}\" {status}"
            );
            if !reason.is_empty() {
                collector.scratch.push(' ');
                collector.scratch.push_str(reason);
            }
            collector.record_routine_from_scratch(
                stream,
                line_no,
                bucket,
                prefix_service,
                ts,
                || {
                    let mut sample = String::with_capacity(raw.len());
                    let _ = write!(
                        sample,
                        "{level} {client} - \"{method} {target} {proto}\" {status}"
                    );
                    if !reason.is_empty() {
                        sample.push(' ');
                        sample.push_str(reason);
                    }
                    sample
                },
            );
        }
        ParsedPythonLog::Structured {
            ts,
            level,
            severity,
            logger,
            msg,
        } => {
            let inferred = prefix_service.is_none() && logger.is_some();
            let service = prefix_service.or(logger);
            collector.flush_open(stream, prefix_service);
            if prefix_service.is_none() {
                collector.flush_inferred_open(stream);
            }
            if service != prefix_service {
                collector.flush_open(stream, service);
            }
            let bucket = collector.note_service(service);
            let eff_severity = match severity {
                Severity::Error => Severity::Error,
                Severity::Warning => Severity::Warning.max(classify_plain_severity(msg, true)),
                Severity::Routine => classify_plain_severity(msg, true),
            };
            let mut full = String::with_capacity(level.len() + msg.len() + 2);
            full.push_str(level);
            full.push(' ');
            full.push_str(&collapse_spaces_cow(msg));
            record_plain_line_with_origin(
                collector,
                stream,
                line_no,
                bucket,
                service,
                inferred,
                &full,
                ts,
                eff_severity,
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Standalone CLF / Combined / Envoy HTTP Access Log Parsing

struct ParsedAccessLog<'a> {
    host: Option<&'a str>,
    ts: Option<&'a str>,
    method: &'a str,
    target: &'a str,
    status: u16,
    trailing: &'a str,
    raw: &'a str,
}

fn is_valid_http_method(m: &str) -> bool {
    matches!(
        m,
        "GET"
            | "POST"
            | "PUT"
            | "PATCH"
            | "DELETE"
            | "HEAD"
            | "OPTIONS"
            | "CONNECT"
            | "TRACE"
            | "PROPFIND"
            | "MKCOL"
            | "COPY"
            | "MOVE"
            | "LOCK"
            | "UNLOCK"
            | "REPORT"
            | "PURGE"
    )
}

fn is_access_host(s: &str) -> bool {
    if s.is_empty() || s.len() > 128 {
        return false;
    }
    s.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b':' | b'-' | b'_' | b'[' | b']'))
}

fn is_access_token(s: &str) -> bool {
    if s.is_empty() || s.len() > 64 {
        return false;
    }
    s.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'@' | b'+' | b'%'))
}

fn is_clf_month(m: &[u8]) -> bool {
    matches!(
        m,
        b"Jan"
            | b"Feb"
            | b"Mar"
            | b"Apr"
            | b"May"
            | b"Jun"
            | b"Jul"
            | b"Aug"
            | b"Sep"
            | b"Oct"
            | b"Nov"
            | b"Dec"
    )
}

/// Validates `[DD/Mon/YYYY:HH:MM:SS(.frac)? (±ZZZZ)?]` or ISO timestamp inside CLF brackets.
fn is_clf_timestamp(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() >= 20
        && b[0].is_ascii_digit()
        && b[1].is_ascii_digit()
        && b[2] == b'/'
        && is_clf_month(&b[3..6])
        && b[6] == b'/'
        && b[7..11].iter().all(u8::is_ascii_digit)
        && b[11] == b':'
        && b[12].is_ascii_digit()
        && b[13].is_ascii_digit()
        && b[14] == b':'
        && b[15].is_ascii_digit()
        && b[16].is_ascii_digit()
        && b[17] == b':'
        && b[18].is_ascii_digit()
        && b[19].is_ascii_digit()
    {
        let mut rest = &b[20..];
        if rest.starts_with(b".") {
            let frac = rest[1..].iter().take_while(|c| c.is_ascii_digit()).count();
            if frac == 0 {
                return false;
            }
            rest = &rest[1 + frac..];
        }
        if rest.is_empty() || rest == b"Z" || rest == b" UTC" || rest == b" GMT" {
            return true;
        }
        if rest.len() == 6
            && rest[0] == b' '
            && matches!(rest[1], b'+' | b'-')
            && rest[2..6].iter().all(u8::is_ascii_digit)
        {
            return true;
        }
    }
    false
}

fn parse_http_request_line(req: &str, require_proto: bool) -> Option<(&str, &str)> {
    let mut parts = req.split_ascii_whitespace();
    let method = parts.next()?;
    let target = parts.next()?;
    let proto = parts.next();
    if parts.next().is_some() || !is_valid_http_method(method) {
        return None;
    }
    let valid_target = target.starts_with('/')
        || target == "*"
        || target.starts_with("http://")
        || target.starts_with("https://")
        || (method == "CONNECT" && target.contains(':'));
    if !valid_target {
        return None;
    }
    match proto {
        Some(p) => {
            if !p.starts_with("HTTP/") || p.len() < 6 {
                return None;
            }
        }
        None if require_proto => return None,
        None => {}
    }
    Some((method, target))
}

fn find_closing_quote(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
        } else if bytes[i] == b'"' {
            return Some(i);
        } else {
            i += 1;
        }
    }
    None
}

fn try_parse_access_log<'a>(
    body: &'a str,
    leading_ts: Option<&'a str>,
) -> Option<ParsedAccessLog<'a>> {
    let trimmed = body.trim_end();
    if trimmed.len() < 20 {
        return None;
    }

    // Form A: Standard CLF / Combined access log:
    // `<host> <ident> <user> [DD/Mon/YYYY:HH:MM:SS ±ZZZZ] "METHOD /path HTTP/1.1" STATUS BYTES[ ...]`
    if let Some((prefix, after_bracket)) = trimmed.split_once(" [")
        && let Some((ts_raw, after_ts)) = after_bracket.split_once("] \"")
        && is_clf_timestamp(ts_raw)
    {
        let mut ptoks = prefix.split_ascii_whitespace();
        let host = ptoks.next()?;
        let ident = ptoks.next()?;
        let user = ptoks.next()?;
        if ptoks.next().is_some()
            || !is_access_host(host)
            || !is_access_token(ident)
            || !is_access_token(user)
        {
            return None;
        }
        let close = find_closing_quote(after_ts)?;
        let req_line = &after_ts[..close];
        let (method, target) = parse_http_request_line(req_line, false)?;
        let after_req = after_ts[close + 1..].strip_prefix(' ')?;
        let after_req = after_req.trim_start_matches(' ');
        let (status_tok, rest_after_status) = match after_req.split_once([' ', '\t']) {
            Some((s, r)) => (s, r.trim_start_matches([' ', '\t'])),
            None => (after_req, ""),
        };
        let status = parse_http_status_code(status_tok)?;
        let trailing = if rest_after_status.is_empty() {
            ""
        } else {
            let (bytes_tok, tail) = match rest_after_status.split_once([' ', '\t']) {
                Some((b, t)) => (b, t),
                None => (rest_after_status, ""),
            };
            if bytes_tok != "-" && !bytes_tok.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            tail
        };
        return Some(ParsedAccessLog {
            host: Some(host),
            ts: Some(ts_raw),
            method,
            target,
            status,
            trailing,
            raw: trimmed,
        });
    }

    // Form B: Timestamp-prefixed Envoy access log:
    // `[2026-12-27T10:00:01.123Z] "GET /api/orders/123 HTTP/1.1" 200 - 0 1842 ...`
    if let Some(ts) = leading_ts
        && let Some(after_open) = trimmed.strip_prefix('"')
        && let Some(close) = find_closing_quote(after_open)
    {
        let req_line = &after_open[..close];
        let (method, target) = parse_http_request_line(req_line, true)?;
        let after_req = after_open[close + 1..].strip_prefix(' ')?;
        let after_req = after_req.trim_start_matches(' ');
        let (status_tok, rest_after_status) = match after_req.split_once([' ', '\t']) {
            Some((s, r)) => (s, r.trim_start_matches([' ', '\t'])),
            None => (after_req, ""),
        };
        let status = parse_http_status_code(status_tok)?;
        if !rest_after_status.is_empty() {
            let next_tok = rest_after_status
                .split_ascii_whitespace()
                .next()
                .unwrap_or("");
            let valid_next = next_tok == "-"
                || next_tok.bytes().all(|b| b.is_ascii_digit())
                || (next_tok.len() <= 8
                    && next_tok
                        .bytes()
                        .all(|b| b.is_ascii_uppercase() || b == b',' || b == b'_'));
            if !valid_next {
                return None;
            }
        }
        return Some(ParsedAccessLog {
            host: None,
            ts: Some(ts),
            method,
            target,
            status,
            trailing: rest_after_status,
            raw: trimmed,
        });
    }

    None
}

/// Normalize an HTTP request target (`path[?query]`): collapses numeric path
/// segments, UUIDs, hex tokens, and prefixed IDs into `<id>`, collapses query
/// values into `?<q>`, and preserves API version prefixes (`/v1`, `/v1.2`) and
/// redaction markers (`[redacted:...]`, `[REDACTED...]`).
fn normalize_http_path(target: &str) -> Cow<'_, str> {
    let (path_part, query_part) = match target.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (target, None),
    };

    let norm_path = normalize_http_path_only(path_part);
    match query_part {
        None => norm_path,
        Some("") => Cow::Owned(format!("{norm_path}?")),
        Some(q) if has_redacted_marker(q) => {
            let mut out = String::with_capacity(norm_path.len() + q.len() + 1);
            out.push_str(&norm_path);
            out.push('?');
            append_normalized_template(q, &mut out);
            Cow::Owned(out)
        }
        Some(_) => Cow::Owned(format!("{norm_path}?<q>")),
    }
}

fn normalize_http_path_only(path: &str) -> Cow<'_, str> {
    if has_redacted_marker(path) {
        let mut buf = String::with_capacity(path.len());
        let mut last = 0usize;
        for m in REDACTED_MARKER.find_iter(path) {
            if m.start() > last {
                buf.push_str(&normalize_http_path_chunk(&path[last..m.start()]));
            }
            buf.push_str(m.as_str());
            last = m.end();
        }
        if last < path.len() {
            buf.push_str(&normalize_http_path_chunk(&path[last..]));
        }
        return Cow::Owned(buf);
    }
    normalize_http_path_chunk(path)
}

fn normalize_http_path_chunk(path: &str) -> Cow<'_, str> {
    let mut has_digit = false;
    let mut has_dash = false;
    let mut has_underscore = false;
    for &b in path.as_bytes() {
        match b {
            b'0'..=b'9' => has_digit = true,
            b'-' => has_dash = true,
            b'_' => has_underscore = true,
            _ => {}
        }
    }
    if !(has_digit || (has_dash && path.len() >= 36)) {
        return Cow::Borrowed(path);
    }
    let mut s = Cow::Borrowed(path);
    if has_dash && s.len() >= 36 {
        s = cow_replace(&UUID_RE, s, "<id>");
    }
    if !has_digit {
        return s;
    }
    if s.contains("0x") {
        s = cow_replace(&HEX_ADDR_RE, s, "<id>");
    }
    if s.len() >= 7 {
        s = cow_map(s, replace_hex_ids);
    }
    if has_dash || has_underscore {
        s = cow_map(s, replace_prefixed_ids);
    }
    if s.bytes().any(|b| b.is_ascii_digit()) {
        s = cow_map(s, replace_path_numeric_segments);
    }
    s
}

fn append_trailing_redaction_markers(trailing: &str, out: &mut String) {
    if !has_redacted_marker(trailing) {
        return;
    }
    for m in REDACTED_MARKER.find_iter(trailing) {
        out.push(' ');
        out.push_str(m.as_str());
    }
}

fn handle_access_log(
    collector: &mut Collector,
    stream: &str,
    line_no: usize,
    service: Option<&str>,
    parsed: ParsedAccessLog<'_>,
) {
    collector.flush_open(stream, service);
    let bucket = collector.note_service(service);
    let norm_path = normalize_http_path(parsed.target);

    if (500..=599).contains(&parsed.status) {
        let mut sig = String::with_capacity(norm_path.len() + 24);
        if parsed.host.is_some() {
            sig.push_str("<ip> ");
        }
        let _ = write!(sig, "{} {} {}", parsed.method, norm_path, parsed.status);
        append_trailing_redaction_markers(parsed.trailing, &mut sig);

        let order = collector.next_order;
        collector.next_order += 1;
        let line_ref = LineRef::single(stream, line_no);
        let service_owned = service.map(str::to_owned);
        let key = ErrorKey {
            severity: Severity::Error,
            service: service_owned.clone(),
            signature: sig,
        };
        let entry = ErrorEntry {
            severity: Severity::Error,
            service: service_owned,
            header: truncate_preserving_redaction(parsed.raw, MAX_ERROR_LINE_BYTES).into_owned(),
            frames: Vec::new(),
            middle_causes: Vec::new(),
            omitted_frames: 0,
            count: 1,
            first: line_ref.clone(),
            last: line_ref,
            order,
        };
        collector.add_error_entry(key, entry);
        return;
    }

    collector.scratch.clear();
    if parsed.host.is_some() {
        collector.scratch.push_str("<ip> ");
    }
    let _ = write!(
        collector.scratch,
        "{} {} {}",
        parsed.method, norm_path, parsed.status
    );
    append_trailing_redaction_markers(parsed.trailing, &mut collector.scratch);

    collector.record_routine_from_scratch(stream, line_no, bucket, service, parsed.ts, || {
        let mut sample = String::with_capacity(parsed.target.len() + 32);
        if let Some(host) = parsed.host {
            sample.push_str(host);
            sample.push(' ');
        }
        let _ = write!(
            sample,
            "{} {} {}",
            parsed.method, parsed.target, parsed.status
        );
        append_trailing_redaction_markers(parsed.trailing, &mut sample);
        sample
    });
}

fn classify_plain_severity(line: &str, explicit_info: bool) -> Severity {
    // 1. Check explicit log-level prefix (byte-guarded to skip numeric/non-level lines).
    let mut has_explicit_routine = explicit_info;
    if may_start_with_level(line)
        && let Some(caps) = EXPLICIT_LEVEL.captures(line)
    {
        let lvl = caps.get(1).unwrap().as_str();
        if any_eq_ascii_ci(
            lvl,
            &[
                "error", "err", "erro", "fatal", "fata", "crit", "critical", "panic", "emerg",
                "alert", "severe",
            ],
        ) {
            return Severity::Error;
        }
        if any_eq_ascii_ci(lvl, &["warn", "warning", "wrn"]) {
            return Severity::Warning;
        }
        has_explicit_routine = true;
    }

    // 2. HTTP 5xx in access logs is always an error (requires ASCII `'5'` and HTTP verb/status key).
    if line.as_bytes().contains(&b'5') && may_have_http_status(line) && HTTP_5XX.is_match(line) {
        return Severity::Error;
    }

    // 3. Unmistakable crash / panic / traceback / OOM / runtime exception signals
    //    always escalate to Error even if prefixed with INFO.
    //    Lowercase into a stack buffer for typical lines (<= 512 B) to avoid heap allocs.
    let src = line.as_bytes();
    let mut stack = [0u8; 512];
    let heap: Vec<u8>;
    let lower_bytes: &[u8] = if src.len() <= stack.len() {
        for (dst, &b) in stack[..src.len()].iter_mut().zip(src) {
            *dst = b.to_ascii_lowercase();
        }
        &stack[..src.len()]
    } else {
        heap = src.to_ascii_lowercase();
        &heap
    };
    let lower = std::str::from_utf8(lower_bytes).unwrap_or(line);

    const CRASH_NEEDLES: &[&str] = &[
        "panic:",
        "panicked at",
        "traceback (most recent call last)",
        "unhandled rejection",
        "unhandledpromiserejection",
        "uncaught exception",
        "exception in thread",
        "fatal error",
        "fatal:",
        "segmentation fault",
        "segfault",
        "oomkilled",
        "oom-killer",
        "out of memory",
        "killed process",
        "cannot allocate memory",
        "crashloopbackoff",
        "back-off restarting failed container",
        "connection refused",
        "econnrefused",
        "eaddrinuse",
        "address already in use",
        "deadlock detected",
        "no space left on device",
        "read-only file system",
        "permission denied",
        "certificate has expired",
        "failed to ",
        "failed with ",
        "could not ",
        "unable to ",
        "** (exit)",
        "** (throw)",
        "** (stop)",
    ];

    if CRASH_NEEDLES.iter().any(|needle| lower.contains(needle))
        || lower.starts_with("fail:")
        || (line.starts_with("goroutine ") && GOROUTINE_HEADER.is_match(line))
        || (may_have_exception_name(line) && EXCEPTION_NAME.is_match(line))
        || (lower.contains("exit") && EXIT_NONZERO.is_match(line))
    {
        return Severity::Error;
    }

    // 4. For lines without an explicit INFO/DEBUG/TRACE/LOG prefix, also inspect
    //    general error/warning words (while ignoring `0 errors` / `errors=0` noise).
    if !has_explicit_routine {
        let cleaned = if src.contains(&b'0') {
            ZERO_ERROR_NOISE.replace_all(line, "")
        } else {
            Cow::Borrowed(line)
        };
        if STRONG_ERROR_WORD.is_match(&cleaned) {
            return Severity::Error;
        }
        if STRONG_WARN_WORD.is_match(&cleaned) {
            return Severity::Warning;
        }
    }

    Severity::Routine
}

/// Normalize volatile fields in a log line into stable template placeholders
/// while preserving `[redacted:...]` / `[REDACTED ...]` markers and HTTP status
/// codes verbatim.
fn normalize_template(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    append_normalized_template(line, &mut out);
    out
}

fn normalize_template_into(line: &str, out: &mut String) {
    out.clear();
    append_normalized_template(line, out);
}

fn append_normalized_template(line: &str, out: &mut String) {
    // Fast path: skip `REDACTED_MARKER` regex completely unless `[` + `redacted` appear.
    let has_redacted = line.contains('[') && contains_ascii_ci(line.as_bytes(), b"redacted");
    if !has_redacted {
        let norm = normalize_chunk(line);
        let collapsed = collapse_spaces_cow(norm.trim());
        out.push_str(&collapsed);
        return;
    }

    // Split around redaction markers so no normalization pass can ever touch them.
    let mut buf = String::with_capacity(line.len());
    let mut last = 0usize;
    for m in REDACTED_MARKER.find_iter(line) {
        if m.start() > last {
            buf.push_str(&normalize_chunk(&line[last..m.start()]));
        }
        buf.push_str(m.as_str());
        last = m.end();
    }
    if last < line.len() {
        buf.push_str(&normalize_chunk(&line[last..]));
    }
    out.push_str(&collapse_spaces_cow(buf.trim()));
}

fn normalize_chunk(chunk: &str) -> Cow<'_, str> {
    let mut has_digit = false;
    let mut has_colon = false;
    let mut has_eq = false;
    let mut has_dot = false;
    let mut has_slash = false;
    let mut has_dash = false;
    let mut has_underscore = false;
    let mut has_lbracket = false;
    for &b in chunk.as_bytes() {
        match b {
            b'0'..=b'9' => has_digit = true,
            b':' => has_colon = true,
            b'=' => has_eq = true,
            b'.' => has_dot = true,
            b'/' => has_slash = true,
            b'-' => has_dash = true,
            b'_' => has_underscore = true,
            b'[' => has_lbracket = true,
            _ => {}
        }
    }

    // Fast path: plain text with no digits, no `=`/`:` key-value/IPv6 IDs, and no UUID-length dashes needs zero regexes.
    if !(has_digit || has_eq || has_colon || (has_dash && chunk.len() >= 36)) {
        return Cow::Borrowed(chunk);
    }

    let mut s = Cow::Borrowed(chunk);

    if has_digit && has_colon && (has_dash || has_slash) {
        s = cow_replace(&INLINE_TS, s, "<ts>");
    }
    if has_dash && s.len() >= 36 {
        s = cow_replace(&UUID_RE, s, "<id>");
    }
    if has_eq || has_colon {
        s = cow_replace(&KV_ID_RE, s, "${1}${2}<id>");
    }
    if has_colon && (has_lbracket || (has_digit && s.contains("::ffff:"))) {
        s = cow_replace(&IPV6_RE, s, "<ip>");
    }
    if !has_digit {
        return s;
    }
    if has_dot {
        s = cow_replace(&IPV4_RE, s, "<ip>");
    }
    if s.contains("0x") {
        s = cow_replace(&HEX_ADDR_RE, s, "<id>");
    }
    if s.len() >= 7 {
        s = cow_map(s, replace_hex_ids);
    }
    if has_dash || has_underscore {
        s = cow_map(s, replace_prefixed_ids);
    }
    if s.bytes().any(|b| b.is_ascii_digit()) {
        s = cow_replace(&DURATION_RE, s, "<dur>");
    } else {
        return s;
    }
    // Re-check digits after UUID/IP/ID/duration normalization: many log lines have none left!
    if !s.bytes().any(|b| b.is_ascii_digit()) {
        return s;
    }
    if s.contains(['b', 'B']) {
        s = cow_replace(&BYTE_SIZE_RE, s, "<size>");
    }
    if has_slash {
        s = cow_map(s, replace_path_numeric_segments);
    }
    if has_lbracket {
        s = cow_replace(&BRACKET_PID_RE, s, "[<id>]");
    }
    if s.bytes().any(|b| b.is_ascii_digit()) {
        s = cow_map(s, replace_numbers_preserving_context);
    }
    s
}

#[inline]
fn cow_replace<'a>(re: &Regex, input: Cow<'a, str>, rep: &str) -> Cow<'a, str> {
    match re.replace_all(&input, rep) {
        Cow::Borrowed(_) => input,
        Cow::Owned(owned) => Cow::Owned(owned),
    }
}

#[inline]
fn cow_map<'a>(input: Cow<'a, str>, f: impl FnOnce(&str) -> Cow<'_, str>) -> Cow<'a, str> {
    match f(&input) {
        Cow::Borrowed(_) => input,
        Cow::Owned(owned) => Cow::Owned(owned),
    }
}

#[inline]
fn is_word_boundary_before(text: &str, idx: usize) -> bool {
    if idx == 0 {
        return true;
    }
    let prev = text.as_bytes()[idx - 1];
    if prev.is_ascii() {
        !prev.is_ascii_alphanumeric() && prev != b'_'
    } else {
        text[..idx]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_alphanumeric() && c != '_')
    }
}

#[inline]
fn is_word_boundary_after(text: &str, idx: usize) -> bool {
    if idx >= text.len() {
        return true;
    }
    let next = text.as_bytes()[idx];
    if next.is_ascii() {
        !next.is_ascii_alphanumeric() && next != b'_'
    } else {
        text[idx..]
            .chars()
            .next()
            .is_none_or(|c| !c.is_alphanumeric() && c != '_')
    }
}

/// Pure-byte replacement of mixed hex IDs (`>= 7` hex chars with both digit & alpha)
/// and long pure hex digests (`>= 16` chars with digit), returning `Cow::Borrowed`
/// when nothing is replaced.
fn replace_hex_ids(text: &str) -> Cow<'_, str> {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut copied = 0usize;
    let mut out = String::new();

    while i < len {
        if bytes[i].is_ascii_hexdigit() {
            let start = i;
            let mut has_digit = false;
            let mut has_alpha = false;
            while i < len && bytes[i].is_ascii_hexdigit() {
                if bytes[i].is_ascii_digit() {
                    has_digit = true;
                } else {
                    has_alpha = true;
                }
                i += 1;
            }
            let tok_len = i - start;
            if tok_len >= 7
                && has_digit
                && (has_alpha || tok_len >= 16)
                && is_word_boundary_before(text, start)
                && is_word_boundary_after(text, i)
            {
                if copied == 0 {
                    out.reserve(len);
                }
                out.push_str(&text[copied..start]);
                out.push_str("<id>");
                copied = i;
            }
        } else {
            i += 1;
        }
    }

    if copied == 0 {
        Cow::Borrowed(text)
    } else {
        out.push_str(&text[copied..]);
        Cow::Owned(out)
    }
}

fn replace_prefixed_ids(text: &str) -> Cow<'_, str> {
    let mut copied = 0usize;
    let mut out = String::new();
    for caps in PREFIXED_ID_RE.captures_iter(text) {
        let full = caps.get(0).unwrap();
        let prefix = caps.get(1).unwrap().as_str();
        let suffix = caps.get(2).unwrap().as_str();
        if !suffix.bytes().any(|b| b.is_ascii_digit()) {
            continue;
        }
        let stem = prefix.trim_end_matches(['-', '_']);
        // Preserve well-known protocol/encoding/crypto identifiers.
        const PRESERVE: &[&str] = &[
            "utf", "sha", "aes", "rsa", "md", "tls", "ssl", "http", "rfc", "iso", "x86", "arm",
            "amd", "win", "ipv", "base",
        ];
        if PRESERVE.iter().any(|p| stem.eq_ignore_ascii_case(p)) {
            continue;
        }
        if copied == 0 {
            out.reserve(text.len());
        }
        out.push_str(&text[copied..full.start()]);
        out.push_str(prefix);
        out.push_str("<id>");
        copied = full.end();
    }
    if copied == 0 {
        Cow::Borrowed(text)
    } else {
        out.push_str(&text[copied..]);
        Cow::Owned(out)
    }
}

/// Replace pure numeric URL path segments (`/users/12345/orders/99` -> `/users/<id>/orders/<id>`).
fn replace_path_numeric_segments(text: &str) -> Cow<'_, str> {
    let bytes = text.as_bytes();
    let mut out = String::new();
    let mut i = 0usize;
    let mut copied = 0usize;

    while i < bytes.len() {
        if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit() {
            // Skip protocol/version slashes like `HTTP/1.1` or `HTTP/2`.
            let is_http_ver = i >= 4
                && bytes[..i].ends_with(b"HTTP")
                && (i == 4 || !bytes[i - 5].is_ascii_alphanumeric());
            if !is_http_ver {
                let mut j = i + 1;
                while j < bytes.len() && bytes[j].is_ascii_digit() {
                    j += 1;
                }
                let boundary = j == bytes.len()
                    || matches!(
                        bytes[j],
                        b'/' | b'?' | b'#' | b' ' | b'\t' | b'"' | b'\'' | b')' | b',' | b']'
                    );
                if boundary {
                    if copied == 0 {
                        out.reserve(text.len());
                    }
                    out.push_str(&text[copied..=i]);
                    out.push_str("<id>");
                    copied = j;
                    i = j;
                    continue;
                }
            }
        }
        i += 1;
    }

    if copied == 0 {
        Cow::Borrowed(text)
    } else {
        out.push_str(&text[copied..]);
        Cow::Owned(out)
    }
}

/// Replace standalone numbers with `<num>`, preserving HTTP status codes and
/// protocol/version numbers (such as `HTTP/1.1`, `v2`, `UTF-8`, `SHA256`).
fn replace_numbers_preserving_context(text: &str) -> Cow<'_, str> {
    let mut protected: Vec<(usize, usize)> = Vec::new();
    if may_have_http_status(text) {
        for caps in HTTP_STATUS_SPAN.captures_iter(text) {
            if let Some(m) = caps.get(1).or_else(|| caps.get(2)) {
                protected.push((m.start(), m.end()));
            }
        }
    }

    let bytes = text.as_bytes();
    let mut out = String::new();
    let mut last = 0usize;

    for m in STANDALONE_NUM_RE.find_iter(text) {
        let start = m.start();
        let end = m.end();
        let is_protected = protected.iter().any(|&(ps, pe)| start == ps && end == pe)
            || is_version_or_proto_num(text, bytes, start);
        if is_protected {
            continue;
        }
        if last == 0 {
            out.reserve(text.len());
        }
        out.push_str(&text[last..start]);
        out.push_str("<num>");
        last = end;
    }

    if last == 0 {
        Cow::Borrowed(text)
    } else {
        out.push_str(&text[last..]);
        Cow::Owned(out)
    }
}

fn is_version_or_proto_num(text: &str, bytes: &[u8], start: usize) -> bool {
    if start == 0 {
        return false;
    }
    let before = &text[..start];
    if before.ends_with("HTTP/")
        || before.ends_with("http/")
        || before.ends_with("TLSv")
        || before.ends_with("UTF-")
        || before.ends_with("utf-")
        || before.ends_with("SHA-")
        || before.ends_with("sha-")
    {
        return true;
    }
    // Preserve `v1`, `v2.0`, etc. (note: `\b` wouldn't fire after `v`, but handle
    // dots inside `v1.2.3` where `.2` starts after `.`!).
    if bytes[start - 1] == b'.' {
        // Preserve semver/protocol dotted components like `HTTP/1.1` or `v1.2.3`.
        let prev = &bytes[..start - 1];
        if prev.ends_with(b"HTTP/1") || prev.ends_with(b"HTTP/2") {
            return true;
        }
        // Scan back over digits and dots to see if this belongs to a `v1.2.3` token.
        let mut p = start - 1;
        while p > 0 && (bytes[p - 1].is_ascii_digit() || bytes[p - 1] == b'.') {
            p -= 1;
        }
        if p > 0
            && matches!(bytes[p - 1], b'v' | b'V')
            && (p == 1 || !bytes[p - 2].is_ascii_alphanumeric())
        {
            return true;
        }
    }
    false
}

fn collapse_spaces_cow(text: &str) -> Cow<'_, str> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i + 1 < bytes.len() {
        if matches!(bytes[i], b' ' | b'\t') && matches!(bytes[i + 1], b' ' | b'\t') {
            let mut out = String::with_capacity(text.len());
            out.push_str(&text[..i]);
            out.push(' ');
            i += 2;
            while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
                i += 1;
            }
            let mut copied = i;
            while i + 1 < bytes.len() {
                if matches!(bytes[i], b' ' | b'\t') && matches!(bytes[i + 1], b' ' | b'\t') {
                    out.push_str(&text[copied..i]);
                    out.push(' ');
                    i += 2;
                    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
                        i += 1;
                    }
                    copied = i;
                } else {
                    i += 1;
                }
            }
            out.push_str(&text[copied..]);
            return Cow::Owned(out);
        }
        i += 1;
    }
    Cow::Borrowed(text)
}

fn collapse_spaces(text: &str) -> String {
    collapse_spaces_cow(text).into_owned()
}

fn format_time_span(first: &str, last: &str) -> Option<String> {
    let f = compact_ts(first);
    let l = compact_ts(last);
    if f.is_empty() || l.is_empty() || f == l {
        return None;
    }
    // If both share the same date prefix (`YYYY-MM-DD ` or `Mon DD `), show only the times.
    if let (Some((fd, ft)), Some((ld, lt))) = (split_date_time(&f), split_date_time(&l))
        && fd == ld
    {
        if ft == lt {
            return None;
        }
        return Some(format!("{ft}..{lt}"));
    }
    Some(format!("{f}..{l}"))
}

fn compact_ts(raw: &str) -> String {
    let s = raw.trim().trim_matches(['[', ']']);
    // Strip trailing ` UTC` / ` GMT` or ` +0000` / ` -0700` timezone offset.
    let s = s
        .strip_suffix(" UTC")
        .or_else(|| s.strip_suffix(" GMT"))
        .unwrap_or(s);
    let s = if s.len() > 6 {
        let tail = &s.as_bytes()[s.len() - 6..];
        if tail[0] == b' '
            && matches!(tail[1], b'+' | b'-')
            && tail[2..6].iter().all(u8::is_ascii_digit)
        {
            &s[..s.len() - 6]
        } else {
            s
        }
    } else {
        s
    };
    // Normalize ISO `T` separator (`YYYY-MM-DDTHH:MM:SS`) or CLF `:` separator
    // (`DD/Mon/YYYY:HH:MM:SS`) to space so `split_date_time` extracts the date & clock.
    let mut s = if s.len() >= 19 && s.as_bytes().get(10) == Some(&b'T') {
        format!("{} {}", &s[..10], &s[11..])
    } else if s.len() >= 20
        && s.as_bytes()[2] == b'/'
        && s.as_bytes()[6] == b'/'
        && s.as_bytes()[11] == b':'
    {
        format!("{} {}", &s[..11], &s[12..])
    } else {
        s.to_owned()
    };
    // Trim fractional seconds + trailing Z/+HH:MM if present after `HH:MM:SS`.
    if let Some(dot) = s.find(['.', ',']) {
        let prefix = &s[..dot];
        if prefix.len() >= 8 && prefix.as_bytes()[prefix.len() - 3] == b':' {
            return prefix.to_owned();
        }
    }
    // Strip trailing `Z` or ISO `±HH:MM` / `±HHMM` offset.
    if s.ends_with('Z') {
        s.pop();
    } else if s.len() > 6 {
        let b = s.as_bytes();
        let n = b.len();
        if matches!(b[n - 6], b'+' | b'-')
            && b[n - 5].is_ascii_digit()
            && b[n - 4].is_ascii_digit()
            && b[n - 3] == b':'
            && b[n - 2].is_ascii_digit()
            && b[n - 1].is_ascii_digit()
        {
            s.truncate(n - 6);
        }
    }
    s
}

fn split_date_time(ts: &str) -> Option<(&str, &str)> {
    // `2026-11-25 10:00:01` or `Nov 25 10:00:01`
    let idx = ts.rfind(' ')?;
    let date = ts[..idx].trim();
    let time = ts[idx + 1..].trim();
    let b = time.as_bytes();
    if b.len() >= 8
        && b[0].is_ascii_digit()
        && b[1].is_ascii_digit()
        && b[2] == b':'
        && b[3].is_ascii_digit()
        && b[4].is_ascii_digit()
        && b[5] == b':'
        && b[6].is_ascii_digit()
        && b[7].is_ascii_digit()
    {
        Some((date, &time[..8]))
    } else {
        None
    }
}

fn materialize_tail_line(stream: &str, line_no: usize, raw: &str) -> TailLine {
    let stripped = strip_ansi_cow(raw);
    let line = stripped.trim_end_matches(['\n', '\r']);
    TailLine {
        stream: stream.to_owned(),
        line_no,
        text: line.to_owned(),
    }
}

fn select_tail_lines(mut per_stream: Vec<(&str, VecDeque<(usize, &str)>)>) -> Vec<TailLine> {
    if per_stream.is_empty() {
        return Vec::new();
    }
    if per_stream.len() == 1 {
        let (stream, queue) = per_stream.pop().unwrap();
        return queue
            .into_iter()
            .map(|(line_no, raw)| materialize_tail_line(stream, line_no, raw))
            .collect();
    }
    // Both stdout and stderr have content: keep up to 2 recent stdout + 1 recent stderr.
    let mut out = Vec::with_capacity(MAX_TAIL_LINES);
    let (stream1, mut first) = per_stream.remove(0);
    let (stream2, mut second) = per_stream.remove(0);
    let take_first = if second.is_empty() {
        MAX_TAIL_LINES
    } else {
        MAX_TAIL_LINES - 1
    };
    while first.len() > take_first {
        first.pop_front();
    }
    for (line_no, raw) in first {
        out.push(materialize_tail_line(stream1, line_no, raw));
    }
    if let Some((line_no, raw)) = second.pop_back() {
        out.push(materialize_tail_line(stream2, line_no, raw));
    }
    out
}

fn render_report(
    collector: &mut Collector,
    tail_lines: &[TailLine],
    max_bytes: usize,
    raw_bytes: usize,
) -> Option<String> {
    // Sort errors: Error before Warning, chronological within each tier.
    collector.errors.sort_by(|a, b| {
        b.severity
            .cmp(&a.severity)
            .then_with(|| a.order.cmp(&b.order))
    });
    // Sort routine patterns: highest count first, deterministic first-seen tie-breaker.
    collector
        .patterns
        .sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.order.cmp(&b.order)));

    let header = build_header(collector);
    if header.len() > max_bytes {
        return None;
    }
    let mut out = String::with_capacity(max_bytes.min(raw_bytes));
    out.push_str(&header);

    // 1. Errors & Warnings section FIRST — routine chatter can never displace errors.
    if !collector.errors.is_empty() {
        let heading = "Errors & warnings:\n";
        if out.len() + heading.len() <= max_bytes {
            out.push_str(heading);
            let mut shown_errors = 0usize;
            for (idx, entry) in collector.errors.iter().enumerate() {
                let remaining_after = collector.errors.len() - idx - 1;
                let overflow_note_reserve = if remaining_after > 0 { 48 } else { 0 };
                let block = format_error_entry(entry);
                if out.len() + block.len() + overflow_note_reserve <= max_bytes {
                    out.push_str(&block);
                    shown_errors += 1;
                } else {
                    // Try fitting at least the header line of this error if stack frames made it big.
                    let header_only = format_error_header_only(entry);
                    if out.len() + header_only.len() + overflow_note_reserve <= max_bytes {
                        out.push_str(&header_only);
                        shown_errors += 1;
                    } else {
                        let clipped = collector.errors.len() - shown_errors;
                        let note = format!("  … +{clipped} more error/warning group(s) in log\n");
                        if out.len() + note.len() <= max_bytes {
                            out.push_str(&note);
                        }
                        break;
                    }
                }
            }
        }
    }

    // Reserve room for Recent tail if enough budget remains.
    let tail_block = if !tail_lines.is_empty() {
        build_tail_section(tail_lines)
    } else {
        String::new()
    };
    let tail_reserve = if !tail_block.is_empty() && out.len() + tail_block.len() + 180 <= max_bytes
    {
        tail_block.len()
    } else {
        0
    };

    // 2. Routine Patterns section within remaining budget.
    if !collector.patterns.is_empty() {
        let pattern_budget = max_bytes.saturating_sub(tail_reserve);
        let heading = "Routine patterns:\n";
        if out.len() + heading.len() <= pattern_budget {
            let mut section = String::from(heading);
            let mut shown_patterns = 0usize;
            for (idx, pat) in collector.patterns.iter().enumerate() {
                let remaining_after =
                    collector.patterns.len() - idx - 1 + collector.overflow_patterns;
                let overflow_reserve = if remaining_after > 0 { 36 } else { 0 };
                let line = format_pattern_line(pat);
                if out.len() + section.len() + line.len() + overflow_reserve <= pattern_budget {
                    section.push_str(&line);
                    shown_patterns += 1;
                } else {
                    let hidden =
                        collector.patterns.len() - shown_patterns + collector.overflow_patterns;
                    let note = format!("  … +{hidden} more pattern(s)\n");
                    if out.len() + section.len() + note.len() <= pattern_budget {
                        section.push_str(&note);
                    }
                    break;
                }
            }
            if shown_patterns == collector.patterns.len() && collector.overflow_patterns > 0 {
                let note = format!("  … +{} more pattern(s)\n", collector.overflow_patterns);
                if out.len() + section.len() + note.len() <= pattern_budget {
                    section.push_str(&note);
                }
            }
            if shown_patterns > 0 {
                out.push_str(&section);
            }
        }
    }

    // 3. Recent tail section if budget allows and it still preserves meaningful savings.
    if !tail_block.is_empty() && out.len() + tail_block.len() <= max_bytes {
        let keeps_savings = raw_bytes > max_bytes
            || (out.len() + tail_block.len() + 64 < raw_bytes
                && (out.len() + tail_block.len()) * 100 <= raw_bytes * 85);
        if keeps_savings {
            out.push_str(&tail_block);
        }
    }

    Some(out)
}

fn build_header(collector: &Collector) -> String {
    let mut header = format!("{} log lines", collector.total_lines);
    if !collector.services.is_empty() {
        let n = collector.services.len();
        let noun = if n == 1 { "service" } else { "services" };
        let shown: Vec<&str> = collector
            .services
            .iter()
            .take(MAX_HEADER_SERVICES)
            .map(String::as_str)
            .collect();
        let _ = write!(header, " ({n} {noun}: {}", shown.join(", "));
        if n > MAX_HEADER_SERVICES {
            let _ = write!(header, ", +{} more", n - MAX_HEADER_SERVICES);
        }
        header.push(')');
    }

    let err_groups = collector
        .errors
        .iter()
        .filter(|e| e.severity == Severity::Error)
        .count();
    let err_events: usize = collector
        .errors
        .iter()
        .filter(|e| e.severity == Severity::Error)
        .map(|e| e.count)
        .sum();
    let warn_groups = collector
        .errors
        .iter()
        .filter(|e| e.severity == Severity::Warning)
        .count();
    let warn_events: usize = collector
        .errors
        .iter()
        .filter(|e| e.severity == Severity::Warning)
        .map(|e| e.count)
        .sum();

    if err_groups > 0 {
        if err_events > err_groups {
            let noun = if err_groups == 1 { "error" } else { "errors" };
            let _ = write!(
                header,
                " · {err_groups} distinct {noun} ({err_events} total)"
            );
        } else {
            let noun = if err_groups == 1 { "error" } else { "errors" };
            let _ = write!(header, " · {err_groups} {noun}");
        }
    } else {
        header.push_str(" · 0 errors");
    }

    if warn_groups > 0 {
        if warn_events > warn_groups {
            let noun = if warn_groups == 1 {
                "warning"
            } else {
                "warnings"
            };
            let _ = write!(
                header,
                " · {warn_groups} distinct {noun} ({warn_events} total)"
            );
        } else {
            let noun = if warn_groups == 1 {
                "warning"
            } else {
                "warnings"
            };
            let _ = write!(header, " · {warn_groups} {noun}");
        }
    }

    let pat_count = collector.patterns.len() + collector.overflow_patterns;
    if pat_count > 0 {
        let noun = if pat_count == 1 {
            "routine pattern"
        } else {
            "routine patterns"
        };
        let _ = write!(header, " · {pat_count} {noun}");
    }

    header.push('\n');
    header
}

fn format_error_header_only(entry: &ErrorEntry) -> String {
    let mut line = String::from("  ");
    if let Some(svc) = &entry.service {
        let _ = write!(line, "[{svc}] ");
    }
    line.push_str(&entry.header);
    let _ = write!(line, " {}", entry.first.bracketed());
    if entry.count > 1 {
        let _ = write!(
            line,
            " [×{}, first {}, last {}]",
            entry.count,
            entry.first.fmt_bare(),
            entry.last.fmt_bare()
        );
    }
    line.push('\n');
    line
}

fn format_error_entry(entry: &ErrorEntry) -> String {
    let mut block = format_error_header_only(entry);
    if entry.frames.is_empty() {
        return block;
    }
    if entry.omitted_frames == 0 && entry.middle_causes.is_empty() {
        for frame in &entry.frames {
            let _ = writeln!(block, "    {}", frame.trim_end());
        }
    } else {
        for frame in &entry.frames[..MAX_FRAMES_HEAD.min(entry.frames.len())] {
            let _ = writeln!(block, "    {}", frame.trim_end());
        }
        if entry.omitted_frames > 0 {
            let _ = writeln!(
                block,
                "    … +{} frame(s) omitted {}",
                entry.omitted_frames,
                entry.first.bracketed()
            );
        }
        for cause in &entry.middle_causes {
            let _ = writeln!(block, "    {}", cause.trim_end());
        }
        for frame in &entry.frames[MAX_FRAMES_HEAD.min(entry.frames.len())..] {
            let _ = writeln!(block, "    {}", frame.trim_end());
        }
    }
    block
}

fn format_pattern_line(pat: &PatternEntry) -> String {
    let body = if pat.count == 1 {
        truncate_utf8_cow(&pat.sample, MAX_TEMPLATE_BYTES)
    } else {
        truncate_utf8_cow(&pat.template, MAX_TEMPLATE_BYTES)
    };
    let mut line = format!("  ×{} ", pat.count);
    if let Some(svc) = &pat.service {
        let _ = write!(line, "[{svc}] ");
    }
    line.push_str(&body);
    if let Some(span) = pat.time_span() {
        let _ = write!(line, " ({span})");
    }
    let _ = writeln!(line, " {}", pat.pointer());
    line
}

fn build_tail_section(tail_lines: &[TailLine]) -> String {
    let mut out = String::from("Recent:\n");
    for item in tail_lines {
        let collapsed = collapse_spaces(item.text.trim());
        let clean = truncate_utf8_cow(&collapsed, MAX_TAIL_LINE_BYTES);
        let _ = writeln!(out, "  [{}:{}] {clean}", item.stream, item.line_no);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn docker_compose_interleaved_three_services_folds_and_preserves_all_errors() {
        let mut stdout = String::new();
        let mut line_no = 0usize;
        let mut push = |s: &str| {
            stdout.push_str(s);
            stdout.push('\n');
            line_no += 1;
            line_no
        };

        let mut db_err_first = 0usize;
        let mut db_err_last = 0usize;
        let mut oom_line = 0usize;
        let mut warn_line = 0usize;
        let mut py_err_start = 0usize;
        let mut py_err_end = 0usize;

        for i in 0..110 {
            let sec = i % 60;
            let min = i / 60;
            push(&format!(
                "api-1     | 2026-11-25T10:{min:02}:{sec:02}Z INFO GET /health 200 {:.1}ms req_id=req-{i:04}",
                0.8 + (i % 7) as f64 * 0.2
            ));
            push(&format!(
                "worker-1  | 2026-11-25T10:{min:02}:{sec:02}Z INFO processed job 550e8400-e29b-41d4-a716-44665544{:04x} in {}ms",
                i,
                10 + (i % 35)
            ));
            push(&format!(
                "db-1      | 2026-11-25T10:{min:02}:{sec:02}Z LOG: checkpoint complete: wrote {} buffers (1.2%)",
                100 + i
            ));

            if i == 20 || i == 40 || i == 60 {
                let l = push(&format!(
                    "api-1     | 2026-11-25T10:{min:02}:{sec:02}Z ERROR db connection refused to 10.0.0.5:5432 attempt={}",
                    i / 20
                ));
                if db_err_first == 0 {
                    db_err_first = l;
                }
                db_err_last = l;
            }
            if i == 55 {
                // Interleaved traceback on api-1 with worker-1 INFO line right in the middle!
                py_err_start = push(&format!(
                    "api-1     | 2026-11-25T10:{min:02}:{sec:02}Z ERROR unhandled request error"
                ));
                push("api-1     | Traceback (most recent call last):");
                push(
                    "worker-1  | 2026-11-25T10:00:55Z INFO processed job 550e8400-e29b-41d4-a716-44665544beef in 15ms",
                );
                push("api-1     |   File \"/app/server.py\", line 88, in handle");
                push("api-1     |     return charge_card(order_id)");
                py_err_end = push("api-1     | ValueError: negative total amount");
            }
            if i == 75 {
                warn_line = push(
                    "db-1      | 2026-11-25T10:01:15Z WARN slow query took 4200ms on table orders",
                );
            }
            if i == 90 {
                oom_line = push(
                    "worker-1  | 2026-11-25T10:01:30Z FATAL OutOfMemoryError: Java heap space",
                );
            }
        }

        let raw_len = stdout.len();
        assert!(line_no > 330);
        let out = format(&stdout, "", 8192).expect("compose logs should fold");
        let reduction = 100.0 * (1.0 - out.len() as f64 / raw_len as f64);
        if std::env::var_os("LOGVIEW_BENCH").is_some() {
            println!(
                "BENCH docker_compose ({line_no} lines): {raw_len} B -> {} B ({reduction:.1}% reduction)\n{out}",
                out.len()
            );
        }
        assert!(
            reduction >= 80.0,
            "expected >= 80% reduction, got {reduction:.1}% ({} -> {} bytes)\n{out}",
            raw_len,
            out.len()
        );

        // Header identifies all 3 services and counts.
        assert!(out.contains("3 services: api-1, worker-1, db-1"), "{out}");

        // Errors appear BEFORE routine patterns.
        let err_pos = out.find("Errors & warnings:").expect("errors section");
        let pat_pos = out.find("Routine patterns:").expect("patterns section");
        assert!(err_pos < pat_pos, "{out}");

        // Repeated connection-refused error folded with ×3 and exact first/last pointers.
        assert!(
            out.contains(&format!(
                "[stdout:{db_err_first}] [×3, first stdout:{db_err_first}, last stdout:{db_err_last}]"
            )),
            "{out}"
        );
        // Interleaved traceback stays attached to api-1 with exact line span!
        assert!(
            out.contains(&format!("[stdout:{py_err_start}-{py_err_end}]")),
            "{out}"
        );
        assert!(out.contains("ValueError: negative total amount"), "{out}");
        assert!(out.contains("File \"/app/server.py\", line 88"), "{out}");

        // Distinct OOM fatal error and DB warning preserved verbatim with exact line pointers.
        assert!(
            out.contains(&format!(
                "FATAL OutOfMemoryError: Java heap space [stdout:{oom_line}]"
            )),
            "{out}"
        );
        assert!(
            out.contains(&format!(
                "WARN slow query took 4200ms on table orders [stdout:{warn_line}]"
            )),
            "{out}"
        );

        // Routine templates folded across interleaving, preserving HTTP 200 status code.
        assert!(
            out.contains("×110 [api-1] INFO GET /health 200 <dur>"),
            "{out}"
        );
        assert!(
            out.contains("×111 [worker-1] INFO processed job <id> in <dur>"),
            "{out}"
        );
        assert!(
            out.contains("×110 [db-1] LOG: checkpoint complete"),
            "{out}"
        );
    }

    #[test]
    fn kubectl_prefix_multi_pod_folds_health_checks_and_surfaces_oom_crash() {
        let mut stdout = String::new();
        let mut line_no = 0usize;
        let mut crash_line = 0usize;

        for i in 1..=90 {
            let s = i % 60;
            let m = i / 60;
            stdout.push_str(&format!(
                "[pod/api-7f9b/app] 2026-11-25T10:{m:02}:{s:02}Z INFO GET /readyz 200 0.{}ms\n",
                i % 9 + 1
            ));
            line_no += 1;
            stdout.push_str(&format!(
                "[pod/worker-3c2a/worker] 2026-11-25T10:{m:02}:{s:02}Z INFO polled queue depth={} in {}ms\n",
                i % 5,
                2 + (i % 8)
            ));
            line_no += 1;
            if i == 64 {
                stdout.push_str(
                    "[pod/worker-3c2a/worker] 2026-11-25T10:01:04Z FATAL container OOMKilled (exit code 137)\n",
                );
                line_no += 1;
                crash_line = line_no;
            }
        }

        let raw_len = stdout.len();
        let out = format(&stdout, "", 8192).expect("kubectl logs should fold");
        let reduction = 100.0 * (1.0 - out.len() as f64 / raw_len as f64);
        if std::env::var_os("LOGVIEW_BENCH").is_some() {
            println!(
                "BENCH kubectl_prefix ({line_no} lines): {raw_len} B -> {} B ({reduction:.1}% reduction)\n{out}",
                out.len()
            );
        }
        assert!(
            reduction >= 80.0,
            "expected >= 80% reduction, got {reduction:.1}%\n{out}"
        );
        assert!(out.contains("api-7f9b/app"), "{out}");
        assert!(out.contains("worker-3c2a/worker"), "{out}");
        assert!(
            out.contains(&format!(
                "[worker-3c2a/worker] FATAL container OOMKilled (exit code 137) [stdout:{crash_line}]"
            )),
            "{out}"
        );
        assert!(
            out.contains("×90 [api-7f9b/app] INFO GET /readyz 200 <dur>"),
            "{out}"
        );
        assert!(
            out.contains("×90 [worker-3c2a/worker] INFO polled queue depth=<num> in <dur>"),
            "{out}"
        );
    }

    #[test]
    fn json_ndjson_logs_fold_info_and_preserve_all_errors_with_fields() {
        let mut stdout = String::new();
        let mut line_no = 0usize;
        let mut err1_line = 0usize;
        let mut err2_line = 0usize;

        for i in 1..=200 {
            let s = i % 60;
            let m = i / 60;
            stdout.push_str(&format!(
                r#"{{"ts":"2026-11-25T10:{m:02}:{s:02}Z","level":"info","service":"checkout","msg":"request complete","req_id":"req-{i:04}","latency_ms":{:.1},"status":200}}"#,
                8.0 + (i % 15) as f64 * 0.5
            ));
            stdout.push('\n');
            line_no += 1;

            if i == 77 {
                stdout.push_str(
                    r#"{"ts":"2026-11-25T10:01:17Z","level":"error","service":"checkout","msg":"charge failed","err":"gateway timeout after 5000ms","code":"ETIMEDOUT","req_id":"req-0077"}"#,
                );
                stdout.push('\n');
                line_no += 1;
                err1_line = line_no;
            }
            if i == 155 {
                stdout.push_str(
                    r#"{"ts":"2026-11-25T10:02:35Z","level":"fatal","service":"checkout","msg":"database pool exhausted","err":"pq: sorry, too many clients already","stack":"Error: pool exhausted\n  at Pool.acquire (/app/db.js:91:11)\n  at pay (/app/checkout.js:42:5)"}"#,
                );
                stdout.push('\n');
                line_no += 1;
                err2_line = line_no;
            }
        }

        let raw_len = stdout.len();
        let out = format(&stdout, "", 8192).expect("ndjson logs should fold");
        let reduction = 100.0 * (1.0 - out.len() as f64 / raw_len as f64);
        if std::env::var_os("LOGVIEW_BENCH").is_some() {
            println!(
                "BENCH json_ndjson ({line_no} lines): {raw_len} B -> {} B ({reduction:.1}% reduction)\n{out}",
                out.len()
            );
        }
        assert!(
            reduction >= 80.0,
            "expected >= 80% reduction, got {reduction:.1}% ({} -> {} bytes)\n{out}",
            raw_len,
            out.len()
        );

        // Both error JSON objects preserved with their err fields and exact line pointers.
        assert!(
            out.contains(&format!("[stdout:{err1_line}]"))
                && out.contains("charge failed")
                && out.contains("gateway timeout after 5000ms")
                && out.contains("ETIMEDOUT"),
            "{out}"
        );
        assert!(
            out.contains(&format!("[stdout:{err2_line}]"))
                && out.contains("database pool exhausted")
                && out.contains("pq: sorry, too many clients already")
                && out.contains("at Pool.acquire (/app/db.js:91:11)"),
            "{out}"
        );

        // 200 info lines folded into 1 pattern with count, time span, and first-last span.
        assert!(
            out.contains(
                "×200 [checkout] INFO request complete (10:00:01..10:03:20) [stdout:1-202]"
            ),
            "{out}"
        );
    }

    #[test]
    fn journalctl_syslog_folds_repeated_units_and_keeps_failure() {
        let mut stdout = String::new();
        let mut line_no = 0usize;
        let mut fail_line = 0usize;

        for i in 0..80 {
            let s = i % 60;
            let m = i / 60;
            stdout.push_str(&format!(
                "Nov 25 10:{m:02}:{s:02} prod-01 nginx[{}]: 10.0.0.{} GET /api/items/{} 200 {}.1ms\n",
                1400 + (i % 4),
                10 + (i % 20),
                1000 + i,
                1 + (i % 9)
            ));
            line_no += 1;
            stdout.push_str(&format!(
                "Nov 25 10:{m:02}:{s:02} prod-01 systemd[1]: Started Session {} of User deploy.\n",
                500 + i
            ));
            line_no += 1;
            if i == 45 {
                stdout.push_str(
                    "Nov 25 10:00:45 prod-01 kernel: Out of memory: Killed process 9821 (worker) total-vm:4194304kB\n",
                );
                line_no += 1;
                fail_line = line_no;
            }
        }

        let raw_len = stdout.len();
        let out = format_stream("stdout", &stdout, 8192).expect("journalctl should fold");
        let reduction = 100.0 * (1.0 - out.len() as f64 / raw_len as f64);
        if std::env::var_os("LOGVIEW_BENCH").is_some() {
            println!(
                "BENCH journalctl ({line_no} lines): {raw_len} B -> {} B ({reduction:.1}% reduction)\n{out}",
                out.len()
            );
        }
        assert!(
            reduction >= 80.0,
            "expected >= 80% reduction, got {reduction:.1}%\n{out}"
        );
        assert!(
            out.contains(&format!(
                "[kernel] Out of memory: Killed process 9821 (worker) total-vm:4194304kB [stdout:{fail_line}]"
            )),
            "{out}"
        );
        assert!(
            out.contains("×80 [nginx] <ip> GET /api/items/<id> 200 <dur>"),
            "{out}"
        );
        assert!(
            out.contains("×80 [systemd] Started Session <num> of User deploy."),
            "{out}"
        );
    }

    #[test]
    fn short_and_compact_unique_logs_return_none() {
        // Fewer than 8 lines -> None even if repeated.
        let short = "2026-11-25T10:00:01Z INFO ping\n".repeat(7);
        assert_eq!(format(&short, "", 8192), None);

        // Already-compact unique lines under max_bytes -> None (no bloat).
        let unique = (1..=14)
            .map(|i| match i {
                1 => "booting kernel module alpha\n",
                2 => "mounting root filesystem ext4\n",
                3 => "configuring loopback interface\n",
                4 => "loading tls certificates from disk\n",
                5 => "connecting to primary postgres instance\n",
                6 => "applying schema migration create_users\n",
                7 => "warming redis cache entries\n",
                8 => "registering grpc reflection endpoints\n",
                9 => "starting background scheduler thread\n",
                10 => "opening prometheus metrics listener\n",
                11 => "binding http server socket\n",
                12 => "marking readiness probe healthy\n",
                13 => "subscribing to kafka orders topic\n",
                _ => "service initialization complete\n",
            })
            .collect::<String>();
        assert_eq!(format(&unique, "", 8192), None);
    }

    #[test]
    fn redaction_markers_are_never_mangled_or_collapsed() {
        let mut stdout = String::new();
        for i in 1..=30 {
            stdout.push_str(&format!(
                "api-1 | 2026-11-25T10:00:{:02}Z INFO auth ok token=[redacted:github-token:4f1c] key=[REDACTED API_KEY 9876] in {}ms\n",
                i % 60,
                i
            ));
        }
        stdout.push_str(
            "api-1 | 2026-11-25T10:00:31Z ERROR auth rejected header=[REDACTED BEARER 1234] secret=[redacted:secret:1d0d]\n",
        );

        let out = format(&stdout, "", 8192).expect("redacted log should fold");
        assert!(out.contains("[redacted:github-token:4f1c]"), "{out}");
        assert!(out.contains("[REDACTED API_KEY 9876]"), "{out}");
        assert!(out.contains("[REDACTED BEARER 1234]"), "{out}");
        assert!(out.contains("[redacted:secret:1d0d]"), "{out}");
        assert!(!out.contains("[redacted:github-token:<id>]"), "{out}");
        assert!(!out.contains("[REDACTED API_KEY <num>]"), "{out}");
    }

    #[test]
    fn stderr_and_stdout_streams_preserve_exact_stream_pointers() {
        let mut stdout = String::new();
        let mut stderr = String::new();
        for i in 1..=25 {
            stdout.push_str(&format!(
                "2026-11-25T10:00:{i:02}Z INFO tick worker={i} latency={i}.2ms\n"
            ));
        }
        stderr.push_str("2026-11-25T10:00:10Z INFO starting diagnostics\n");
        stderr.push_str("2026-11-25T10:00:12Z ERROR disk full on /var/lib/app\n");

        let out = format(&stdout, &stderr, 8192).expect("dual-stream log should fold");
        assert!(
            out.contains("ERROR disk full on /var/lib/app [stderr:2]"),
            "{out}"
        );
        assert!(
            out.contains(
                "×25 INFO tick worker=<num> latency=<dur> (10:00:01..10:00:25) [stdout:1-25]"
            ),
            "{out}"
        );
    }

    #[test]
    fn respects_tight_max_bytes_without_losing_errors() {
        let mut stdout = String::new();
        for i in 1..=100 {
            stdout.push_str(&format!(
                "api-1 | 2026-11-25T10:00:{:02}Z INFO pattern_{} val={i} took {i}ms\n",
                i % 60,
                i % 25
            ));
        }
        stdout.push_str("api-1 | 2026-11-25T10:01:41Z FATAL critical panic: nil pointer\n");

        let budget = 512;
        let out = format(&stdout, "", budget).expect("should fit in tight budget");
        assert!(out.len() <= budget, "len {} > {budget}\n{out}", out.len());
        assert!(
            out.contains("FATAL critical panic: nil pointer [stdout:101]"),
            "{out}"
        );
    }

    #[test]
    fn pino_numeric_levels_and_compose_json_logs_fold_cleanly() {
        let mut stdout = String::new();
        for i in 1..=40 {
            let ts = 1732528800000u64 + (i as u64) * 1000;
            stdout.push_str(&format!(
                "web-1 | {{\"time\":{ts},\"level\":30,\"msg\":\"handled webhook\",\"id\":\"wh-{i:04}\"}}\n"
            ));
        }
        stdout.push_str(
            "web-1 | {\"time\":1732528850000,\"level\":50,\"msg\":\"webhook signature invalid\",\"err\":\"hmac mismatch\"}\n",
        );

        let out = format(&stdout, "", 8192).expect("pino compose logs should fold");
        assert!(
            out.contains(
                "[web-1] ERROR webhook signature invalid | err=\"hmac mismatch\" [stdout:41]"
            ),
            "{out}"
        );
        assert!(out.contains("×40 [web-1] INFO handled webhook"), "{out}");
    }

    #[test]
    fn http_5xx_in_info_access_log_escalates_and_never_merges_with_200() {
        let mut stdout = String::new();
        for i in 1..=30 {
            stdout.push_str(&format!(
                "api-1 | 2026-11-25T10:00:{i:02}Z INFO GET /api/orders 200 {i}.1ms\n"
            ));
        }
        stdout.push_str("api-1 | 2026-11-25T10:00:31Z INFO POST /api/orders 503 412.0ms\n");

        let out = format(&stdout, "", 8192).expect("access log should fold");
        assert!(
            out.contains("[api-1] INFO POST /api/orders 503 412.0ms [stdout:31]"),
            "{out}"
        );
        assert!(
            out.contains("×30 [api-1] INFO GET /api/orders 200 <dur>"),
            "{out}"
        );
    }

    #[test]
    fn timestamped_k8s_and_journalctl_stack_traces_stay_attached() {
        let mut k8s = String::new();
        for i in 1..=25 {
            k8s.push_str(&format!(
                "[pod/api-7f9b/app] 2026-11-25T10:00:{i:02}Z INFO GET /health 200 0.{i}ms\n"
            ));
        }
        k8s.push_str("[pod/api-7f9b/app] 2026-11-25T10:00:26Z ERROR TypeError: cannot read id\n");
        k8s.push_str(
            "[pod/api-7f9b/app] 2026-11-25T10:00:26Z     at handleOrder (/app/orders.js:55:19)\n",
        );
        k8s.push_str(
            "[pod/api-7f9b/app] 2026-11-25T10:00:26Z     at processTicks (node:internal:95:5)\n",
        );

        let out = format(&k8s, "", 8192).expect("k8s timestamped stack should fold");
        assert!(out.contains("[stdout:26-28]"), "{out}");
        assert!(
            out.contains("at handleOrder (/app/orders.js:55:19)"),
            "{out}"
        );
        assert!(
            out.contains("at processTicks (node:internal:95:5)"),
            "{out}"
        );

        // Distinct Python tracebacks sharing `Traceback (most recent call last):` never merge.
        let mut py = String::new();
        for i in 1..=30 {
            py.push_str(&format!(
                "Nov 25 10:00:{i:02} prod-01 worker[42]: INFO heartbeat ok id={i}\n"
            ));
        }
        py.push_str("Nov 25 10:00:31 prod-01 worker[42]: Traceback (most recent call last):\n");
        py.push_str(
            "Nov 25 10:00:31 prod-01 worker[42]:   File \"/app/a.py\", line 10, in parse\n",
        );
        py.push_str("Nov 25 10:00:31 prod-01 worker[42]: KeyError: 'tenant_id'\n");
        py.push_str("Nov 25 10:00:32 prod-01 worker[42]: Traceback (most recent call last):\n");
        py.push_str(
            "Nov 25 10:00:32 prod-01 worker[42]:   File \"/app/b.py\", line 22, in charge\n",
        );
        py.push_str("Nov 25 10:00:32 prod-01 worker[42]: ZeroDivisionError: division by zero\n");

        let py_out = format(&py, "", 8192).expect("journalctl tracebacks should fold");
        assert!(py_out.contains("KeyError: 'tenant_id'"), "{py_out}");
        assert!(
            py_out.contains("ZeroDivisionError: division by zero"),
            "{py_out}"
        );
        assert!(py_out.contains("[stdout:31-33]"), "{py_out}");
        assert!(py_out.contains("[stdout:34-36]"), "{py_out}");
    }

    #[test]
    fn klog_ansi_and_binary_safety() {
        // ANSI-colored compose logs strip colors cleanly.
        let mut ansi = String::new();
        for i in 1..=25 {
            ansi.push_str(&format!(
                "\x1b[36mapi-1 |\x1b[0m 2026-11-25T10:00:{i:02}Z \x1b[32mINFO\x1b[0m GET /v1.2/ping 200 {i}ms\n"
            ));
        }
        ansi.push_str(
            "\x1b[36mapi-1 |\x1b[0m 2026-11-25T10:00:26Z \x1b[31mERROR\x1b[0m upstream refused\n",
        );
        let out = format(&ansi, "", 8192).expect("ansi compose log should fold");
        assert!(
            out.contains("[api-1] ERROR upstream refused [stdout:26]"),
            "{out}"
        );
        assert!(
            out.contains("×25 [api-1] INFO GET /v1.2/ping 200 <dur>"),
            "{out}"
        );

        // Kubernetes klog/glog format.
        let mut klog = String::new();
        for i in 1..=25 {
            klog.push_str(&format!(
                "I1125 10:00:{i:02}.123456 1 controller.go:88] synced pod default/api-{i:04}\n"
            ));
        }
        klog.push_str(
            "E1125 10:00:26.654321 1 controller.go:104] failed to reconcile pod default/db-0\n",
        );
        let kout = format(&klog, "", 8192).expect("klog should fold");
        assert!(
            kout.contains(
                "ERROR controller.go:104] failed to reconcile pod default/db-0 [stdout:26]"
            ),
            "{kout}"
        );
        assert!(
            kout.contains("×25 INFO controller.go:<num>] synced pod default/api-<id>"),
            "{kout}"
        );

        // Binary data with NUL returns None.
        let bin = "INFO ok\0binary\n".repeat(20);
        assert_eq!(format(&bin, "", 8192), None);
    }

    #[test]
    fn json_zap_pino_zerolog_slog_burst_dedup_pins_errors_warns_verbatim() {
        let mut stdout = String::new();
        let mut stderr = String::new();
        let mut line_no = 0usize;

        // 1) Zap float-second timestamps with repetitive info/debug bursts + 1 caller-annotated error.
        for i in 1..=60 {
            let ts = 1712001600.0 + (i as f64) * 1.25;
            stdout.push_str(&format!(
                r#"{{"level":"info","ts":{ts:.6},"service":"billing","caller":"billing/worker.go:42","msg":"processed invoice inv-{i:04} in {i}ms"}}"#
            ));
            stdout.push('\n');
            line_no += 1;
            stdout.push_str(&format!(
                r#"{{"level":"debug","ts":{ts:.6},"service":"billing","msg":"cache lookup key=user-{i:04} hit"}}"#
            ));
            stdout.push('\n');
            line_no += 1;
        }
        stdout.push_str(
            r#"{"level":"error","ts":1712001690.500000,"service":"billing","caller":"billing/charge.go:91","msg":"stripe charge declined","error":"card_declined","req_id":"req-9001"}"#,
        );
        stdout.push('\n');
        line_no += 1;
        let zap_err_line = line_no;

        // 2) Pino numeric levels (20=debug, 30=info, 40=warn, 60=fatal) + nested err stack.
        for i in 1..=40 {
            let ts_ms = 1712001700000u64 + (i as u64) * 1000;
            stdout.push_str(&format!(
                r#"{{"time":{ts_ms},"level":30,"service":"gateway","msg":"proxy ok 10.0.0.{} GET /orders/{} 200 {}ms"}}"#,
                (i % 20) + 1,
                1000 + i,
                i + 2
            ));
            stdout.push('\n');
            line_no += 1;
        }
        stdout.push_str(
            r#"{"time":1712001750000,"level":40,"service":"gateway","msg":"slow upstream","route":"/orders","latency_ms":2450}"#,
        );
        stdout.push('\n');
        line_no += 1;
        let pino_warn_line = line_no;

        // Distinct semantic warning with same msg but different route must NOT merge with /orders!
        stdout.push_str(
            r#"{"time":1712001751000,"level":40,"service":"gateway","msg":"slow upstream","route":"/refunds","latency_ms":3100}"#,
        );
        stdout.push('\n');
        line_no += 1;
        let pino_warn2_line = line_no;

        // 3) Kubernetes klog JSON with float ms timestamps + zerolog/slog fatal on stderr.
        let k8s_start = line_no + 1;
        for i in 1..=30 {
            let ts_ms = 1712001800000.25 + (i as f64) * 500.0;
            stdout.push_str(&format!(
                r#"{{"ts":{ts_ms:.3},"caller":"controller/sync.go:88","service":"k8s","msg":"Synced pod default/web-{i:04}","v":0}}"#
            ));
            stdout.push('\n');
            line_no += 1;
        }
        let k8s_end = line_no;
        stderr.push_str(
            r#"{"time":"2026-04-01T12:05:00Z","level":"FATAL","service":"gateway","msg":"tls cert expired","err":{"message":"x509: certificate has expired","stack":"Error: x509\n  at loadTls (/app/tls.js:18:9)"}}"#,
        );
        stderr.push('\n');

        let raw_len = stdout.len() + stderr.len();
        let out = format(&stdout, &stderr, 8192).expect("structured JSON log burst should fold");
        let reduction = 100.0 * (1.0 - out.len() as f64 / raw_len as f64);
        assert!(
            reduction >= 80.0,
            "expected >= 80% reduction, got {reduction:.1}%\n{out}"
        );

        // Info/debug bursts collapse into ×N templates with Zap float-ts time spans.
        assert!(
            out.contains("×60 [billing] INFO processed invoice inv-<id> in <dur> ("),
            "{out}"
        );
        assert!(
            out.contains("×60 [billing] DEBUG cache lookup key=user-<id> hit ("),
            "{out}"
        );
        assert!(
            out.contains("×40 [gateway] INFO proxy ok <ip> GET /orders/<id> 200 <dur> ("),
            "{out}"
        );
        assert!(
            out.contains("×30 [k8s] INFO Synced pod default/web-<id> (")
                && out.contains(&format!("[stdout:{k8s_start}-{k8s_end}]")),
            "{out}"
        );

        // Error, fatal, and BOTH distinct warnings are pinned verbatim with exact line refs!
        assert!(
            out.contains(&format!(
                "[billing] ERROR stripe charge declined | error=card_declined caller=billing/charge.go:91 req_id=req-9001 [stdout:{zap_err_line}]"
            )),
            "{out}"
        );
        assert!(
            out.contains(&format!(
                "[gateway] WARN slow upstream | route=/orders latency_ms=2450 [stdout:{pino_warn_line}]"
            )),
            "{out}"
        );
        assert!(
            out.contains(&format!(
                "[gateway] WARN slow upstream | route=/refunds latency_ms=3100 [stdout:{pino_warn2_line}]"
            )),
            "{out}"
        );
        assert!(
            out.contains("[gateway] FATAL tls cert expired")
                && out.contains("[stderr:1]")
                && out.contains("at loadTls (/app/tls.js:18:9)"),
            "{out}"
        );
    }

    #[test]
    fn klog_glog_with_timestamps_and_prefixed_pods_folds_info_and_pins_errors_warns() {
        let mut stdout = String::new();
        let mut line_no = 0usize;

        for i in 1..=50 {
            stdout.push_str(&format!(
                "2026-04-01T12:00:{:02}.123456Z I0401 12:00:{:02}.123456 12345 controller.go:88] synced pod default/worker-{i:04} in {i}ms\n",
                i % 60,
                i % 60,
            ));
            line_no += 1;
        }
        stdout.push_str(
            "2026-04-01T12:00:51.000001Z W0401 12:00:51.000001 12345 controller.go:112] retry backoff 4000ms for pod default/db-0\n",
        );
        line_no += 1;
        let warn_line = line_no;

        stdout.push_str(
            "2026-04-01T12:00:52.000002Z E0401 12:00:52.000002 12345 controller.go:140] reconcile failed for pod default/db-0: etcd timeout\n",
        );
        line_no += 1;
        let err_line = line_no;

        let raw_len = stdout.len();
        let out = format(&stdout, "", 8192).expect("timestamped klog should fold");
        let reduction = 100.0 * (1.0 - out.len() as f64 / raw_len as f64);
        assert!(
            reduction >= 80.0,
            "expected >= 80% reduction, got {reduction:.1}%\n{out}"
        );
        assert!(
            out.contains(&format!(
                "ERROR controller.go:140] reconcile failed for pod default/db-0: etcd timeout [stdout:{err_line}]"
            )),
            "{out}"
        );
        assert!(
            out.contains(&format!(
                "WARN controller.go:112] retry backoff 4000ms for pod default/db-0 [stdout:{warn_line}]"
            )),
            "{out}"
        );
        assert!(
            out.contains("×50 INFO controller.go:<num>] synced pod default/worker-<id> in <dur>"),
            "{out}"
        );
    }

    #[test]
    fn json_syslog_priority_slog_nested_docker_and_all_hex_ipv6_uuid() {
        let mut stdout = String::new();
        // Routine burst so `format` compacts and proves errors stay pinned rather than collapsed.
        for i in 1..=30 {
            stdout.push_str(&format!(
                r#"{{"ts":"2026-04-01T12:00:{:02}Z","priority":6,"msg":"heartbeat tick {i}"}}"#,
                i % 60
            ));
            stdout.push('\n');
        }
        // RFC 5424 syslog priority 3 (Error) & 4 (Warning).
        stdout.push_str(r#"{"priority":3,"msg":"syslog disk full"}"#);
        stdout.push('\n');
        stdout.push_str(r#"{"priority":4,"msg":"syslog high latency"}"#);
        stdout.push('\n');
        // Go slog extended level `"ERROR+4"`.
        stdout.push_str(r#"{"level":"ERROR+4","msg":"slog critical db loss"}"#);
        stdout.push('\n');
        // Stringified numeric Pino level `"50"`.
        stdout.push_str(r#"{"level":"50","msg":"stringified pino failure"}"#);
        stdout.push('\n');
        // Nested ECS `{"log":{"level":"error"}}` and object `{"level":{"name":"ERROR"}}`.
        stdout.push_str(r#"{"log":{"level":"error"},"message":"ecs nested upstream timeout"}"#);
        stdout.push('\n');
        stdout.push_str(r#"{"level":{"name":"ERROR"},"msg":"object level failure"}"#);
        stdout.push('\n');
        // Short single-letter level `"E"` + unrecognized string level with plain ERROR message.
        stdout.push_str(r#"{"level":"E","msg":"short level error"}"#);
        stdout.push('\n');
        stdout.push_str(r#"{"level":"custom","msg":"ERROR unrecognized level still classified"}"#);
        stdout.push('\n');
        // Docker `json-file` driver (`"log"` field) + OpenTelemetry (`"body"` field) + synthesized summary.
        stdout.push_str(
            r#"{"log":"ERROR docker container OOM\n","stream":"stderr","time":"2026-04-01T12:01:00Z"}"#,
        );
        stdout.push('\n');
        stdout.push_str(r#"{"body":"ERROR otel exporter rejected span"}"#);
        stdout.push('\n');
        stdout.push_str(r#"{"detail":"FATAL: synthesized payload crash"}"#);
        stdout.push('\n');

        let out = format(&stdout, "", 8192).expect("structured JSON logs should compact");
        assert!(out.contains("×30 INFO heartbeat tick <num>"), "{out}");
        assert!(out.contains("ERROR syslog disk full"), "{out}");
        assert!(out.contains("WARN syslog high latency"), "{out}");
        assert!(out.contains("ERROR+4 slog critical db loss"), "{out}");
        assert!(out.contains("ERROR stringified pino failure"), "{out}");
        assert!(out.contains("ERROR ecs nested upstream timeout"), "{out}");
        assert!(out.contains("ERROR object level failure"), "{out}");
        assert!(out.contains("ERROR short level error"), "{out}");
        assert!(
            out.contains("ERROR unrecognized level still classified"),
            "{out}"
        );
        assert!(out.contains("docker container OOM"), "{out}");
        assert!(out.contains("otel exporter rejected span"), "{out}");
        assert!(out.contains("synthesized payload crash"), "{out}");

        // All-hex / colon-only IPv6 literals and all-`a-f` UUIDs normalize properly.
        assert_eq!(normalize_chunk("[fe80::cafe]"), "<ip>");
        assert_eq!(normalize_chunk("[dead::cafe]"), "<ip>");
        assert_eq!(normalize_chunk("[::]"), "<ip>");
        assert_eq!(
            normalize_chunk("abcdefab-cdef-abcd-efab-cdefabcdefab"),
            "<id>"
        );
    }

    #[test]
    fn logfmt_high_volume_info_burst_pins_errors_5xx_and_keeps_err_nil_routine() {
        let mut stdout = String::new();
        let mut line_no = 0usize;
        let mut push = |s: &str| {
            stdout.push_str(s);
            stdout.push('\n');
            line_no += 1;
            line_no
        };

        let mut db_err_first = 0usize;
        let mut db_err_last = 0usize;
        let mut status_502_line = 0usize;
        let mut status_500_line = 0usize;
        let mut info_err_line = 0usize;

        for i in 1..=90 {
            let mm = (i / 60) % 60;
            let ss = i % 60;
            push(&format!(
                "time=2026-12-27T10:{mm:02}:{ss:02}.{:03}Z level=INFO msg=\"request handled\" method=GET path=/api/orders/{} status=200 duration={:.1}ms request_id=req_{i:08x}",
                (i * 17) % 1000,
                10000 + i,
                4.2 + (i % 20) as f64 * 0.7
            ));
            if i <= 15 {
                // Benign `err=nil`, `err=<nil>`, `err=""`, and `errors=0` MUST stay Routine (INFO)!
                let benign = match i % 3 {
                    0 => "err=nil errors=0",
                    1 => "err=<nil> errors=0",
                    _ => "err=\"\" errors=0",
                };
                push(&format!(
                    "time=2026-12-27T10:{mm:02}:{ss:02}Z level=INFO msg=\"cache refresh\" {benign} duration={}ms trace_id=tr_{i:06x}",
                    2 + i
                ));
            }
            if i <= 10 {
                // Distinct 404 status must stay separate from 200 and NOT escalate to Error.
                push(&format!(
                    "time=2026-12-27T10:{mm:02}:{ss:02}Z level=INFO msg=\"request handled\" method=GET path=/api/orders/{} status=404 duration=3.1ms request_id=req_nf_{i:04}",
                    70000 + i
                ));
            }
            if i == 25 || i == 75 {
                let host_octet = if i == 25 { 5 } else { 9 };
                let l = push(&format!(
                    "ts=2026-12-27T10:{mm:02}:{ss:02}Z caller=main.go:42 level=error msg=\"db timeout\" err=\"context deadline exceeded\" host=10.0.0.{host_octet}"
                ));
                if db_err_first == 0 {
                    db_err_first = l;
                }
                db_err_last = l;
            }
            if i == 40 {
                status_502_line = push(
                    "time=2026-12-27T10:00:40.250Z level=INFO msg=\"request handled\" method=POST path=/api/orders/4421 status=502 duration=312.4ms request_id=req_badgw01",
                );
            }
            if i == 41 {
                // Distinct 500 on same path must NOT merge with 502.
                status_500_line = push(
                    "time=2026-12-27T10:00:41.500Z level=INFO msg=\"request handled\" method=POST path=/api/orders/4422 status=500 duration=88.1ms request_id=req_err500",
                );
            }
            if i == 60 {
                info_err_line = push(
                    "time=2026-12-27T10:01:00Z level=INFO service=billing msg=\"retrying rpc\" err=\"connection reset by peer\" token=[redacted:secret:1d0d]",
                );
            }
        }

        let raw_len = stdout.len();
        let out = format(&stdout, "", 8192).expect("logfmt logs should fold");
        let reduction = 100.0 * (1.0 - out.len() as f64 / raw_len as f64);
        if std::env::var_os("LOGVIEW_BENCH").is_some() {
            println!(
                "BENCH logfmt ({line_no} lines): {raw_len} B -> {} B ({reduction:.1}% reduction, {:.1}×)\n{out}",
                out.len(),
                raw_len as f64 / out.len().max(1) as f64
            );
        }
        assert!(
            reduction >= 80.0,
            "expected >= 80% reduction on logfmt burst, got {reduction:.1}% ({raw_len} -> {} B)\n{out}",
            out.len()
        );

        let err_pos = out.find("Errors & warnings:").expect("errors section");
        let pat_pos = out.find("Routine patterns:").expect("patterns section");
        assert!(err_pos < pat_pos, "{out}");
        let err_section = &out[err_pos..pat_pos];
        let pat_section = &out[pat_pos..];

        // Repeated db timeout error folds across IPs with exact first/last pointers & caller service.
        assert!(
            err_section.contains(&format!(
                "[main.go:42] ERROR db timeout | err=\"context deadline exceeded\" host=10.0.0.5 [stdout:{db_err_first}] [×2, first stdout:{db_err_first}, last stdout:{db_err_last}]"
            )),
            "{out}"
        );
        // 502 and 500 both escalate to Errors and NEVER merge with each other or with 200/404.
        assert!(
            err_section.contains(&format!(
                "INFO request handled | status=502 method=POST path=/api/orders/4421 request_id=req_badgw01 duration=312.4ms [stdout:{status_502_line}]"
            )),
            "{out}"
        );
        assert!(
            err_section.contains(&format!(
                "INFO request handled | status=500 method=POST path=/api/orders/4422 request_id=req_err500 duration=88.1ms [stdout:{status_500_line}]"
            )),
            "{out}"
        );
        // Non-empty `err=` on INFO escalates and preserves redaction marker verbatim.
        assert!(
            err_section.contains(&format!(
                "[billing] INFO retrying rpc | err=\"connection reset by peer\" token=[redacted:secret:1d0d] [stdout:{info_err_line}]"
            )),
            "{out}"
        );

        // `err=nil`, `err=<nil>`, `err=""`, `errors=0` MUST NOT appear in Errors section!
        assert!(!err_section.contains("cache refresh"), "{out}");
        assert!(pat_section.contains("cache refresh err=nil"), "{out}");
        assert!(pat_section.contains("cache refresh err=<nil>"), "{out}");
        assert!(pat_section.contains("cache refresh err=\"\""), "{out}");

        // High-volume INFO 200 burst folds with time span and exact range; 404 stays distinct.
        assert!(
            pat_section.contains(
                "×90 INFO request handled method=GET path=/api/orders/<id> status=200 duration=<dur> request_id=<id> (10:00:01..10:01:30)"
            ),
            "{out}"
        );
        assert!(
            pat_section.contains(
                "×10 INFO request handled method=GET path=/api/orders/<id> status=404 duration=<dur> request_id=<id>"
            ),
            "{out}"
        );
    }

    #[test]
    fn standalone_clf_and_combined_access_logs_fold_200s_and_pin_5xx() {
        let mut stdout = String::new();
        let mut line_no = 0usize;
        let mut push = |s: &str| {
            stdout.push_str(s);
            stdout.push('\n');
            line_no += 1;
            line_no
        };

        let uas = [
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)",
            "curl/8.7.1",
            "Go-http-client/1.1",
            "python-requests/2.32.3",
        ];
        let mut err_502_line = 0usize;
        let mut err_500_line = 0usize;

        for i in 1..=120 {
            let mm = (i / 60) % 60;
            let ss = i % 60;
            let ua = uas[i % uas.len()];
            push(&format!(
                "10.0.0.{} - - [27/Dec/2026:10:{mm:02}:{ss:02} +0000] \"GET /api/orders/{}?page={}&sort=desc HTTP/1.1\" 200 {} \"-\" \"{ua}\"",
                10 + (i % 80),
                9000 + i,
                (i % 9) + 1,
                1400 + i * 7
            ));
            if i <= 15 {
                // UUID + hex segments in path collapse cleanly; 404 stays distinct from 200.
                push(&format!(
                    "10.0.1.{} - bob [27/Dec/2026:10:{mm:02}:{ss:02} +0000] \"GET /api/sessions/550e8400-e29b-41d4-a716-44665544{i:04x}/items/deadbeef{i:04x} HTTP/1.1\" 404 - \"-\" \"{ua}\"",
                    20 + i
                ));
            }
            if i == 50 {
                err_502_line = push(
                    "10.0.0.88 - alice [27/Dec/2026:10:00:50 +0000] \"POST /api/orders/4421 HTTP/1.1\" 502 552 \"-\" \"curl/8.7.1\"",
                );
            }
            if i == 90 {
                err_500_line = push(
                    "10.0.0.91 - - [27/Dec/2026:10:01:30 +0000] \"GET /api/orders/7712?page=1 HTTP/1.1\" 500 318 \"-\" \"Mozilla/5.0 (Macintosh)\"",
                );
            }
        }
        // Preserve redaction markers inside access-log query params and User-Agent.
        let redacted_line = push(
            "10.0.0.55 - - [27/Dec/2026:10:02:01 +0000] \"GET /api/auth?token=[redacted:secret:1d0d] HTTP/1.1\" 200 64 \"-\" \"agent [REDACTED API_KEY 9876]\"",
        );

        let raw_len = stdout.len();
        let out = format(&stdout, "", 8192).expect("standalone access logs should fold");
        let reduction = 100.0 * (1.0 - out.len() as f64 / raw_len as f64);
        if std::env::var_os("LOGVIEW_BENCH").is_some() {
            println!(
                "BENCH access_log ({line_no} lines): {raw_len} B -> {} B ({reduction:.1}% reduction, {:.1}×)\n{out}",
                out.len(),
                raw_len as f64 / out.len().max(1) as f64
            );
        }
        assert!(
            reduction >= 85.0,
            "expected >= 85% reduction on access logs, got {reduction:.1}% ({raw_len} -> {} B)\n{out}",
            out.len()
        );

        let err_pos = out.find("Errors & warnings:").expect("errors section");
        let pat_pos = out.find("Routine patterns:").expect("patterns section");
        assert!(err_pos < pat_pos, "{out}");
        let err_section = &out[err_pos..pat_pos];
        let pat_section = &out[pat_pos..];

        // Both 5xx errors pinned verbatim in Errors with exact line pointers; never merged!
        assert!(
            err_section.contains(&format!(
                "10.0.0.88 - alice [27/Dec/2026:10:00:50 +0000] \"POST /api/orders/4421 HTTP/1.1\" 502 552 \"-\" \"curl/8.7.1\" [stdout:{err_502_line}]"
            )),
            "{out}"
        );
        assert!(
            err_section.contains(&format!(
                "10.0.0.91 - - [27/Dec/2026:10:01:30 +0000] \"GET /api/orders/7712?page=1 HTTP/1.1\" 500 318 \"-\" \"Mozilla/5.0 (Macintosh)\" [stdout:{err_500_line}]"
            )),
            "{out}"
        );

        // 120 × 200 requests fold across IPs, numeric IDs, query params, bytes, and User-Agents.
        assert!(
            pat_section.contains("×120 <ip> GET /api/orders/<id>?<q> 200 (10:00:01..10:02:00)"),
            "{out}"
        );
        // 404 requests stay distinct and fold UUIDs + hex tokens cleanly.
        assert!(
            pat_section.contains("×15 <ip> GET /api/sessions/<id>/items/<id> 404"),
            "{out}"
        );
        // Redaction markers in query string & UA are never dropped or mangled.
        assert!(
            out.contains("[redacted:secret:1d0d]")
                && out.contains("[REDACTED API_KEY 9876]")
                && out.contains(&format!("[stdout:{redacted_line}]")),
            "{out}"
        );

        // Envoy timestamped access log burst also folds cleanly and pins 503.
        let mut envoy = String::new();
        for i in 1..=40 {
            envoy.push_str(&format!(
                "[2026-12-27T10:00:{:02}.123Z] \"GET /v1/orders/{} HTTP/1.1\" 200 - 0 {} 12 10 \"10.0.0.{}\" \"curl/8.7.1\" \"req-{i:04}\" \"api:8080\"\n",
                i % 60,
                1000 + i,
                500 + i,
                i % 20
            ));
        }
        envoy.push_str(
            "[2026-12-27T10:00:45.000Z] \"POST /v1/orders/9999 HTTP/1.1\" 503 UF 0 95 501 500 \"10.0.0.9\" \"curl/8.7.1\" \"req-9999\" \"api:8080\"\n",
        );
        let envoy_out = format(&envoy, "", 8192).expect("envoy access logs should fold");
        assert!(
            envoy_out.contains("POST /v1/orders/9999 HTTP/1.1\" 503")
                && envoy_out.contains("[stdout:41]"),
            "{envoy_out}"
        );
        assert!(
            envoy_out.contains("×40 GET /v1/orders/<id> 200"),
            "{envoy_out}"
        );
    }

    #[test]
    fn ten_runtime_stack_frames_dotnet_ruby_php_elixir_attach_to_error_blocks() {
        let routine_section = |out: &str| -> String {
            let after = out
                .split("Routine patterns:")
                .nth(1)
                .expect("routine section");
            after.split("Recent:").next().unwrap_or(after).to_owned()
        };

        // 1. .NET / C# (timestamped, divider line, inner exception, and back-to-back second error).
        let mut dotnet = String::new();
        for i in 1..=30 {
            dotnet.push_str(&format!(
                "2026-12-27T10:00:{:02}Z info: MyApp.OrderWorker[0] processed order {i} in {i}ms\n",
                i % 60
            ));
        }
        dotnet.push_str("2026-12-27T10:00:31Z Unhandled exception. System.InvalidOperationException: Sequence contains no elements\n");
        dotnet.push_str(
            "2026-12-27T10:00:31Z    at System.Linq.ThrowHelper.ThrowNoElementsException()\n",
        );
        dotnet.push_str("2026-12-27T10:00:31Z    at MyApp.Services.OrderService.Create(Order order) in /workspace/src/OrderService.cs:line 42\n");
        dotnet.push_str("2026-12-27T10:00:31Z --- End of stack trace from previous location ---\n");
        dotnet.push_str("2026-12-27T10:00:31Z    at Microsoft.AspNetCore.Routing.EndpointMiddleware.Invoke(HttpContext httpContext)\n");
        dotnet.push_str("2026-12-27T10:00:32Z fail: Microsoft.AspNetCore.Diagnostics.ExceptionHandlerMiddleware[1]\n");
        dotnet.push_str("2026-12-27T10:00:32Z  ---> System.Data.SqlClient.SqlException: Execution Timeout Expired\n");
        dotnet.push_str("2026-12-27T10:00:32Z    at MyApp.Data.Repo.Query(String sql) in /workspace/src/Repo.cs:line 88\n");

        let dotnet_out = format(&dotnet, "", 8192).expect(".NET log should fold");
        let pat_part = routine_section(&dotnet_out);
        assert!(
            dotnet_out.contains("2 errors · 1 routine pattern"),
            "{dotnet_out}"
        );
        assert!(dotnet_out.contains("[stdout:31-35]"), "{dotnet_out}");
        assert!(dotnet_out.contains("[stdout:36-38]"), "{dotnet_out}");
        assert!(
            dotnet_out.contains("--- End of stack trace from previous location ---"),
            "{dotnet_out}"
        );
        assert!(
            dotnet_out.contains("OrderService.cs:line 42"),
            "{dotnet_out}"
        );
        assert!(dotnet_out.contains("Repo.cs:line 88"), "{dotnet_out}");
        assert!(
            !pat_part.contains("OrderService.cs")
                && !pat_part.contains("EndpointMiddleware")
                && !pat_part.contains("End of stack trace"),
            "frames leaked into routine patterns:\n{dotnet_out}"
        );

        // 2. Ruby / Rails (both unindented Rails frames and `\tfrom` Ruby 3.4 single-quoted frames).
        let mut ruby = String::new();
        for i in 1..=30 {
            ruby.push_str(&format!(
                "2026-12-27T10:00:{:02}Z INFO Completed 200 OK in {i}ms (Views: 0.4ms)\n",
                i % 60
            ));
        }
        ruby.push_str("2026-12-27T10:00:31Z ERROR NoMethodError (undefined method `amount' for nil:NilClass):\n");
        ruby.push_str("2026-12-27T10:00:31Z app/services/billing_service.rb:42:in `charge'\n");
        ruby.push_str("2026-12-27T10:00:31Z app/controllers/orders_controller.rb:18:in 'create'\n");
        ruby.push_str("2026-12-27T10:00:31Z \tfrom /usr/local/bundle/gems/actionpack-7.1.3/lib/action_controller/metal/basic_implicit_render.rb:6:in 'send_action'\n");

        let ruby_out = format(&ruby, "", 8192).expect("Ruby log should fold");
        let ruby_pat = routine_section(&ruby_out);
        assert!(
            ruby_out.contains("1 error · 1 routine pattern"),
            "{ruby_out}"
        );
        assert!(ruby_out.contains("[stdout:31-34]"), "{ruby_out}");
        assert!(ruby_out.contains("billing_service.rb:42"), "{ruby_out}");
        assert!(
            ruby_out.contains("basic_implicit_render.rb:6"),
            "{ruby_out}"
        );
        assert!(
            !ruby_pat.contains(".rb:") && !ruby_pat.contains("send_action"),
            "Ruby frames leaked into routine patterns:\n{ruby_out}"
        );

        // 3. PHP / Laravel / Symfony (unindented `#N`, `[internal function]`, `#N {main}`, `thrown in`, redaction marker, + 25-frame head+tail cap).
        let mut php = String::new();
        for i in 1..=30 {
            php.push_str(&format!(
                "[2026-12-27 10:00:{:02}] production.INFO: handled webhook id=wh_{i:04} in {i}ms\n",
                i % 60
            ));
        }
        php.push_str("PHP Fatal error:  Uncaught RuntimeException: Database connection failed in /var/www/app/Services/OrderService.php:42\n");
        php.push_str("Stack trace:\n");
        php.push_str("#0 /var/www/app/Auth.php(19): App\\Auth::verify('[redacted:secret:1d0d]')\n");
        for i in 1..=22 {
            php.push_str(&format!(
                "#{i} /var/www/vendor/laravel/framework/src/Illuminate/Pipeline/Layer{i}.php({}): Illuminate\\Pipeline\\Pipeline->then()\n",
                100 + i
            ));
        }
        php.push_str("#23 [internal function]: Illuminate\\Routing\\Router->dispatch()\n");
        php.push_str("#24 {main}\n");
        php.push_str("  thrown in /var/www/app/Services/OrderService.php on line 42\n");
        // Back-to-back second PHP error must NOT be swallowed by the first block!
        php.push_str(
            "PHP Fatal error:  Uncaught TypeError: Invalid tax rate in /var/www/app/Tax.php:9\n",
        );
        php.push_str("Stack trace:\n");
        php.push_str("#0 /var/www/app/Tax.php(9): App\\Tax::rate()\n");
        php.push_str("#1 {main}\n");

        let php_out = format(&php, "", 8192).expect("PHP log should fold");
        let php_pat = routine_section(&php_out);
        assert!(
            php_out.contains("2 errors · 1 routine pattern"),
            "{php_out}"
        );
        assert!(php_out.contains("[stdout:31-58]"), "{php_out}");
        assert!(php_out.contains("[stdout:59-62]"), "{php_out}");
        assert!(php_out.contains("[redacted:secret:1d0d]"), "{php_out}");
        assert!(php_out.contains("#24 {main}"), "{php_out}");
        assert!(
            php_out.contains("frame(s) omitted [stdout:31-58]"),
            "{php_out}"
        );
        assert!(
            php_out.contains("Uncaught TypeError: Invalid tax rate"),
            "{php_out}"
        );
        assert!(
            !php_pat.contains(".php(")
                && !php_pat.contains("{main}")
                && !php_pat.contains("thrown in"),
            "PHP frames leaked into routine patterns:\n{php_out}"
        );

        // 4. Elixir / OTP (GenServer terminating + `** (RuntimeError)` + `(app ver)` frames, timestamped).
        let mut elixir = String::new();
        for i in 1..=30 {
            elixir.push_str(&format!(
                "2026-12-27T10:00:{:02}Z [info] Sent 200 in {i}ms\n",
                i % 60
            ));
        }
        elixir.push_str("2026-12-27T10:00:31Z [error] GenServer MyApp.OrderWorker terminating\n");
        elixir.push_str("2026-12-27T10:00:31Z ** (RuntimeError) payment gateway timeout\n");
        elixir.push_str("2026-12-27T10:00:31Z     (my_app 0.1.0) lib/my_app/orders.ex:42: MyApp.Orders.create/1\n");
        elixir.push_str("2026-12-27T10:00:31Z     (plug 1.16.1) lib/plug/router.ex:246: Plug.Router.dispatch/2\n");
        elixir.push_str("2026-12-27T10:00:31Z     (stdlib 5.2) :gen_server.call/3\n");

        let elixir_out = format(&elixir, "", 8192).expect("Elixir log should fold");
        let elixir_pat = routine_section(&elixir_out);
        assert!(
            elixir_out.contains("1 error · 1 routine pattern"),
            "{elixir_out}"
        );
        assert!(elixir_out.contains("[stdout:31-35]"), "{elixir_out}");
        assert!(
            elixir_out.contains("** (RuntimeError) payment gateway timeout"),
            "{elixir_out}"
        );
        assert!(
            elixir_out.contains("(my_app 0.1.0) lib/my_app/orders.ex:42"),
            "{elixir_out}"
        );
        assert!(
            elixir_out.contains("(stdlib 5.2) :gen_server.call/3"),
            "{elixir_out}"
        );
        assert!(
            !elixir_pat.contains("orders.ex")
                && !elixir_pat.contains("Plug.Router")
                && !elixir_pat.contains("gen_server"),
            "Elixir frames leaked into routine patterns:\n{elixir_out}"
        );
    }

    #[test]
    fn fail_closed_on_code_assignments_prose_and_non_access_text() {
        // Strict `logfmt` rejects code assignments, shell env vars, numeric levels, and prose.
        for bad_logfmt in [
            "let x = 1; level = 2",
            "const level = \"info\"; const msg = \"ok\";",
            "level=2 count=5",
            "level=high msg=\"alert\"",
            "time=5 msg=\"elapsed\"",
            "t=123 msg=hello",
            "PATH=/usr/bin HOME=/root SHELL=/bin/zsh",
            "The user said \"level=info msg=hello\" yesterday",
            "INFO GET /health 200 1.2ms req_id=req-0001",
            "level=info",
            "level=info msg=\"unclosed quote",
            "level=info msg=\"ok\"trailing",
            "foo(level=info, msg=bar)",
        ] {
            assert!(
                try_parse_logfmt_log(bad_logfmt).is_none(),
                "false positive logfmt on: {bad_logfmt:?}"
            );
        }

        // Strict CLF / Combined access-log parser rejects prose, code, bad timestamps, bad status/verb.
        for bad_access in [
            "Alice said \"GET /api/orders/1 HTTP/1.1\" 200 times",
            "let resp = \"GET /api HTTP/1.1\";",
            "10.0.0.1 - - [not-a-timestamp] \"GET / HTTP/1.1\" 200 10",
            "10.0.0.1 - - [27/Dec/2026:10:00:01 +0000] \"GET / HTTP/1.1\" 999 10",
            "10.0.0.1 - - [27/Dec/2026:10:00:01 +0000] \"BREW /coffee HTTP/1.1\" 200 10",
            "10.0.0.1 - - [27/Dec/2026:10:00:01 +0000] \"GET relative/path HTTP/1.1\" 200 10",
            "extra 10.0.0.1 - - [27/Dec/2026:10:00:01 +0000] \"GET / HTTP/1.1\" 200 10",
            "\"GET /api/orders/1 HTTP/1.1\" 200 500",
        ] {
            assert!(
                try_parse_access_log(bad_access, None).is_none(),
                "false positive access log on: {bad_access:?}"
            );
        }

        // Valid strict logfmt & CLF lines DO parse.
        assert!(try_parse_logfmt_log(
            "time=2026-12-27T10:00:01.123Z level=INFO msg=\"request handled\" method=GET path=/api/orders/12345 status=200"
        ).is_some());
        assert!(
            try_parse_logfmt_log(
                "ts=2026-12-27T10:00:02Z caller=main.go:42 msg=\"listening\" addr=:9090"
            )
            .is_some()
        );
        assert!(try_parse_access_log(
            "10.0.0.42 - - [27/Dec/2026:10:00:01 +0000] \"GET /api/orders/9912?page=2 HTTP/1.1\" 200 1842 \"-\" \"Mozilla/5.0\"",
            None
        ).is_some());

        // Unique source-code / prose blocks under max_bytes return None (no spurious folding).
        let code_block = [
            "let alpha = compute_alpha(1);",
            "let beta = compute_beta(2);",
            "let level = \"debug\";",
            "const msg = \"hello world\";",
            "if alpha > beta { return Ok(level); }",
            "for item in collection.iter() {",
            "    println!(\"{item:?}\");",
            "}",
            "fn helper(status: u16) -> bool { status == 200 }",
            "struct Config { host: String, port: u16 }",
        ]
        .join("\n")
            + "\n";
        assert_eq!(format(&code_block, "", 8192), None);
    }

    #[test]
    fn rust_tracing_subscriber_and_env_logger_fold_info_and_pin_errors_warns_ahead() {
        let mut stdout = String::new();
        let mut line_no = 0usize;
        let mut push = |s: &str| {
            stdout.push_str(s);
            stdout.push('\n');
            line_no += 1;
            line_no
        };

        for i in 1..=80 {
            let mm = (i / 60) % 60;
            let ss = i % 60;
            push(&format!(
                "2026-12-27T10:{mm:02}:{ss:02}.{i:06}Z  INFO request{{req_id=req-{i:04}}}: orders_svc::http: handled GET /api/orders/{} status=200 latency_ms={:.1}",
                1000 + i,
                1.2 + (i % 9) as f64 * 0.3
            ));
            push(&format!(
                "2026-12-27T10:{mm:02}:{ss:02}.{i:06}Z DEBUG orders_svc::cache: cache hit key=ord_{i:04} ttl=300s"
            ));
            if i <= 30 {
                push(&format!(
                    "[2026-12-27T10:{mm:02}:{ss:02}Z INFO  orders_svc::worker] synced batch id={i} elapsed={}ms",
                    5 + i
                ));
            }
        }
        let warn_line = push(
            "2026-12-27T10:01:21.000100Z  WARN orders_svc::cache: hit ratio degraded ratio=0.41",
        );
        let err_5xx_line = push(
            "2026-12-27T10:01:22.000200Z  INFO orders_svc::http: handled POST /api/orders/999 status=503 latency_ms=502.4",
        );
        let env_err_line = push(
            "[2026-12-27T10:01:23Z ERROR orders_svc::db] connection pool exhausted pool=primary",
        );
        let err_trace_start = push(
            "2026-12-27T10:01:24.000300Z ERROR orders_svc::billing: panic: integer overflow in tax calc",
        );
        push("stack backtrace:");
        push("   0: orders_svc::billing::calc_tax");
        let err_trace_end = push("             at ./src/billing.rs:42:9");

        let raw_len = stdout.len();
        let out = format(&stdout, "", 8192).expect("Rust tracing/env_logger log should fold");
        let reduction = 100.0 * (1.0 - out.len() as f64 / raw_len as f64);
        if std::env::var_os("JUSTLESS_VIEW_BENCH").is_some() {
            println!(
                "BENCH logview_rust_tracing_env_logger: {raw_len} B -> {} B ({reduction:.1}%)",
                out.len()
            );
        }
        assert!(
            reduction >= 80.0,
            "expected >= 80% reduction, got {reduction:.1}% ({raw_len} -> {} B)\n{out}",
            out.len()
        );

        let err_pos = out.find("Errors & warnings:").expect("errors section");
        let pat_pos = out.find("Routine patterns:").expect("routine section");
        assert!(err_pos < pat_pos, "{out}");
        let err_section = &out[err_pos..pat_pos];
        let pat_section = &out[pat_pos..];

        // ERROR / 5xx / panic+backtrace pinned ahead of WARN, and ALL pinned ahead of INFO/DEBUG!
        let pos_5xx = err_section
            .find(&format!("[stdout:{err_5xx_line}]"))
            .expect("5xx error pinned");
        let pos_env_err = err_section
            .find(&format!("[stdout:{env_err_line}]"))
            .expect("env_logger error pinned");
        let pos_trace = err_section
            .find(&format!("[stdout:{err_trace_start}-{err_trace_end}]"))
            .expect("tracing error + backtrace pinned");
        let pos_warn = err_section
            .find(&format!("[stdout:{warn_line}]"))
            .expect("tracing warn pinned");
        assert!(
            pos_5xx < pos_warn && pos_env_err < pos_warn && pos_trace < pos_warn,
            "{out}"
        );
        assert!(
            err_section.contains("[orders_svc::db] ERROR connection pool exhausted"),
            "{out}"
        );
        assert!(
            err_section.contains("orders_svc::billing::calc_tax"),
            "{out}"
        );

        // Routine tracing INFO/DEBUG & env_logger INFO folded cleanly!
        assert!(
            pat_section.contains("×80 [orders_svc::http] INFO request{req_id=<id>}: handled GET /api/orders/<id> status=200"),
            "{out}"
        );
        assert!(
            pat_section.contains("×80 [orders_svc::cache] DEBUG cache hit key=ord_<id>"),
            "{out}"
        );
        assert!(
            pat_section.contains("×30 [orders_svc::worker] INFO synced batch id=<num>"),
            "{out}"
        );
    }

    #[test]
    fn python_uvicorn_gunicorn_logging_and_structlog_fold_health_and_pin_4xx_5xx_errors_tracebacks()
    {
        let mut stdout = String::new();
        let mut line_no = 0usize;
        let mut push = |s: &str| {
            stdout.push_str(s);
            stdout.push('\n');
            line_no += 1;
            line_no
        };

        for i in 1..=70 {
            let mm = (i / 60) % 60;
            let ss = i % 60;
            push(&format!(
                "INFO:     127.0.0.1:{} - \"GET /health HTTP/1.1\" 200 OK",
                50000 + i
            ));
            push(&format!(
                "INFO:     10.0.0.{}:{} - \"GET /ready HTTP/1.1\" 204 No Content",
                (i % 20) + 1,
                40000 + i
            ));
            if i <= 30 {
                push(&format!(
                    "[2026-12-27 10:{mm:02}:{ss:02} +0000] [{}] [INFO] Worker heartbeat ok",
                    12000 + (i % 4)
                ));
                push(&format!(
                    "2026-12-27T10:{mm:02}:{ss:02}.123456Z [info     ] order_synced                   order_id={} latency_ms={i}.4",
                    8000 + i
                ));
                push(&format!(
                    "2026-12-27 10:{mm:02}:{ss:02},123 - app.orders - INFO - processed order {}",
                    9000 + i
                ));
            }
        }
        let uv_404_line =
            push("INFO:     10.0.0.9:51123 - \"GET /api/orders/9999 HTTP/1.1\" 404 Not Found");
        let uv_422_line = push(
            "INFO:     10.0.0.9:51124 - \"POST /api/orders HTTP/1.1\" 422 Unprocessable Entity",
        );
        let uv_500_line = push(
            "INFO:     10.0.0.9:51125 - \"POST /api/orders HTTP/1.1\" 500 Internal Server Error",
        );
        let gunicorn_crit_line =
            push("[2026-12-27 10:01:15 +0000] [12001] [CRITICAL] WORKER TIMEOUT (pid:12001)");
        let structlog_err_line = push(
            "2026-12-27T10:01:16.000000Z [error    ] payment_failed                 order_id=9999 err='card declined'",
        );
        let py_chain_start =
            push("2026-12-27 10:01:17,000 - app.orders - ERROR - unhandled order failure");
        push("Traceback (most recent call last):");
        push("  File \"/app/db.py\", line 14, in exec");
        push("    cur.execute(sql)");
        push("ValueError: invalid order state");
        push("");
        push("The above exception was the direct cause of the following exception:");
        push("");
        push("Traceback (most recent call last):");
        push("  File \"/app/api.py\", line 42, in create_order");
        push("    exec(sql)");
        let py_chain_end = push("RuntimeError: order creation aborted");

        let raw_len = stdout.len();
        let out =
            format(&stdout, "", 8192).expect("Python uvicorn/gunicorn/structlog log should fold");
        let reduction = 100.0 * (1.0 - out.len() as f64 / raw_len as f64);
        if std::env::var_os("JUSTLESS_VIEW_BENCH").is_some() {
            println!(
                "BENCH logview_python_uvicorn_gunicorn_structlog: {raw_len} B -> {} B ({reduction:.1}%)",
                out.len()
            );
        }
        assert!(
            reduction >= 80.0,
            "expected >= 80% reduction, got {reduction:.1}% ({raw_len} -> {} B)\n{out}",
            out.len()
        );

        let err_pos = out.find("Errors & warnings:").expect("errors section");
        let pat_pos = out.find("Routine patterns:").expect("patterns section");
        assert!(err_pos < pat_pos, "{out}");
        let err_section = &out[err_pos..pat_pos];
        let pat_section = &out[pat_pos..];

        // 5xx, CRITICAL, structlog ERROR, chained traceback (kept across blank lines!), AND 4xx warnings pinned!
        let pos_500 = err_section
            .find(&format!("[stdout:{uv_500_line}]"))
            .expect("uvicorn 500 pinned");
        let pos_crit = err_section
            .find(&format!("[stdout:{gunicorn_crit_line}]"))
            .expect("gunicorn CRITICAL pinned");
        let pos_sl = err_section
            .find(&format!("[stdout:{structlog_err_line}]"))
            .expect("structlog ERROR pinned");
        let pos_chain = err_section
            .find(&format!("[stdout:{py_chain_start}-{py_chain_end}]"))
            .expect("chained Python traceback stays intact across blank lines");
        let pos_404 = err_section
            .find(&format!("[stdout:{uv_404_line}]"))
            .expect("uvicorn 404 pinned");
        let pos_422 = err_section
            .find(&format!("[stdout:{uv_422_line}]"))
            .expect("uvicorn 422 pinned");
        // Errors (500, CRITICAL, ERROR, traceback) appear strictly ahead of 4xx Warnings!
        assert!(
            pos_500 < pos_404 && pos_crit < pos_404 && pos_sl < pos_404 && pos_chain < pos_422,
            "{out}"
        );
        assert!(
            err_section.contains("ValueError: invalid order state"),
            "{out}"
        );
        assert!(
            err_section.contains("The above exception was the direct cause"),
            "{out}"
        );
        assert!(
            err_section.contains("RuntimeError: order creation aborted"),
            "{out}"
        );

        // Repetitive 200/204 health-checks, gunicorn info, structlog info, and python logging info all folded!
        assert!(
            pat_section.contains("×70 INFO <ip> - \"GET /health HTTP/1.1\" 200 OK"),
            "{out}"
        );
        assert!(
            pat_section.contains("×70 INFO <ip> - \"GET /ready HTTP/1.1\" 204 No Content"),
            "{out}"
        );
        assert!(
            pat_section.contains("×30 [<id>] [INFO] Worker heartbeat ok"),
            "{out}"
        );
        assert!(
            pat_section.contains("×30 INFO order_synced order_id=<num>"),
            "{out}"
        );
        assert!(
            pat_section.contains("×30 [app.orders] INFO processed order <num>"),
            "{out}"
        );
    }

    #[test]
    fn bunyan_serilog_clef_and_otel_json_parity_fold_routine_and_pin_errors() {
        let mut stdout = String::new();
        let mut line_no = 0usize;
        let mut push = |s: &str| {
            stdout.push_str(s);
            stdout.push('\n');
            line_no += 1;
            line_no
        };

        // 1. Bunyan JSON burst + error
        for i in 1..=35 {
            push(&format!(
                r#"{{"name":"orders-api","hostname":"prod-1","pid":42,"level":30,"msg":"handled order {i}","time":"2026-12-27T10:00:{:02}.123Z","v":0}}"#,
                i % 60
            ));
        }
        let bunyan_err = push(
            r#"{"name":"orders-api","hostname":"prod-1","pid":42,"level":50,"msg":"redis disconnect","err":{"message":"ECONNRESET","stack":"Error: ECONNRESET\n  at Socket.onError (/app/redis.js:18:7)"},"time":"2026-12-27T10:00:40.000Z","v":0}"#,
        );

        // 2. Serilog CLEF burst (`@t`, `@l: Information`, `@m`, `SourceContext`) + `@l: Error` with `@x`
        for i in 1..=35 {
            push(&format!(
                r#"{{"@t":"2026-12-27T10:01:{:02}.0000000Z","@mt":"Processed invoice {{Id}}","@m":"Processed invoice {i}","@l":"Information","SourceContext":"Billing.Worker","Id":{i}}}"#,
                i % 60
            ));
        }
        let serilog_err = push(
            r#"{"@t":"2026-12-27T10:01:40.0000000Z","@m":"Failed to settle invoice 99","@l":"Error","@x":"System.TimeoutException: Gateway timeout\n   at Billing.Gateway.Settle()","SourceContext":"Billing.Worker"}"#,
        );

        // 3. OpenTelemetry OTLP JSON burst (`timeUnixNano`, `SeverityNumber: 9`, `Resource`, `Body`) + `SeverityNumber: 17` / `503`
        for i in 1..=35 {
            let ns = 1_766_829_600_000_000_000u64 + (i as u64) * 1_000_000_000;
            push(&format!(
                r#"{{"timeUnixNano":"{ns}","severityNumber":9,"body":{{"stringValue":"synced span batch {i}"}},"resource":{{"attributes":[{{"key":"service.name","value":{{"stringValue":"otel-ingest"}}}}]}}}}"#
            ));
        }
        let otel_err = push(
            r#"{"timeUnixNano":"1766829640000000000","severityText":"ERROR2","severityNumber":18,"body":{"stringValue":"exporter dropped batch"},"resource":{"service.name":"otel-ingest"},"attributes":{"http.response.status_code":503,"exception.stacktrace":"TimeoutError: deadline exceeded\n  at export (/app/otel.js:55:9)"}}"#,
        );

        let raw_len = stdout.len();
        let out = format(&stdout, "", 8192).expect("Bunyan/Serilog/OTel JSON should fold");
        let reduction = 100.0 * (1.0 - out.len() as f64 / raw_len as f64);
        if std::env::var_os("JUSTLESS_VIEW_BENCH").is_some() {
            println!(
                "BENCH logview_bunyan_serilog_otel: {raw_len} B -> {} B ({reduction:.1}%)",
                out.len()
            );
        }
        assert!(
            reduction >= 80.0,
            "expected >= 80% reduction, got {reduction:.1}% ({raw_len} -> {} B)\n{out}",
            out.len()
        );

        assert!(
            out.contains(&format!("[stdout:{bunyan_err}]"))
                && out.contains("[orders-api] ERROR redis disconnect"),
            "{out}"
        );
        assert!(
            out.contains(&format!("[stdout:{serilog_err}]"))
                && out.contains("[Billing.Worker] ERROR Failed to settle invoice 99")
                && out.contains("Billing.Gateway.Settle()"),
            "{out}"
        );
        assert!(
            out.contains(&format!("[stdout:{otel_err}]"))
                && out.contains("[otel-ingest] ERROR exporter dropped batch")
                && out.contains("http.response.status_code=503"),
            "{out}"
        );
        assert!(
            out.contains("×35 [orders-api] INFO handled order <num>"),
            "{out}"
        );
        assert!(
            out.contains("×35 [Billing.Worker] INFO Processed invoice <num>"),
            "{out}"
        );
        assert!(
            out.contains("×35 [otel-ingest] INFO synced span batch <num>"),
            "{out}"
        );
    }

    #[test]
    fn k8s_controller_runtime_go_zap_zerolog_slog_embedded_stacks_and_anyhow_chains() {
        let mut stdout = String::new();
        let mut line_no = 0usize;
        let mut push = |line: &str| -> usize {
            stdout.push_str(line);
            stdout.push('\n');
            line_no += 1;
            line_no
        };

        // 1. Kubernetes `controller-runtime` (Zap JSON) routine reconciles across 40 distinct
        //    object `"name"` values (`ord-001`..`ord-040`) MUST group under `"controller": "order"`,
        //    never creating 40 separate services!
        for i in 1..=40 {
            push(&format!(
                r#"{{"level":"info","ts":"2026-12-27T10:00:{:02}Z","msg":"Successfully reconciled resource","controller":"order","controllerGroup":"app.example.io","controllerKind":"Order","namespace":"prod","name":"ord-{i:03}","reconcileID":"11111111-2222-3333-4444-{i:012}"}}"#,
                i % 60
            ));
        }

        // Two controller-runtime errors with different `reconcileID`s and a deep multi-line
        // `\n\t`-embedded Go `stacktrace` where the user's `OrderReconciler.Reconcile` frame
        // sits behind 5 controller-runtime / client-go frames and above 4 runtime frames.
        let cr_stack = concat!(
            r#"sigs.k8s.io/controller-runtime/pkg/internal/controller.(*Controller[...]).reconcileHandler\n\t/go/pkg/mod/sigs.k8s.io/controller-runtime@v0.19.0/pkg/internal/controller/controller.go:316\n"#,
            r#"sigs.k8s.io/controller-runtime/pkg/internal/controller.(*Controller[...]).processNextWorkItem\n\t/go/pkg/mod/sigs.k8s.io/controller-runtime@v0.19.0/pkg/internal/controller/controller.go:263\n"#,
            r#"sigs.k8s.io/controller-runtime/pkg/internal/controller.(*Controller[...]).Start.func2.2\n\t/go/pkg/mod/sigs.k8s.io/controller-runtime@v0.19.0/pkg/internal/controller/controller.go:224\n"#,
            r#"k8s.io/apimachinery/pkg/util/wait.BackoffUntil.func1\n\t/go/pkg/mod/k8s.io/apimachinery@v0.31.0/pkg/util/wait/backoff.go:226\n"#,
            r#"github.com/acme/operator/internal/controller.(*OrderReconciler).Reconcile\n\t/workspace/internal/controller/order_controller.go:88\n"#,
            r#"net/http.HandlerFunc.ServeHTTP\n\t/usr/local/go/src/net/http/server.go:2220\n"#,
            r#"runtime.doInit1\n\t/usr/local/go/src/runtime/proc.go:7290\n"#,
            r#"runtime.main\n\t/usr/local/go/src/runtime/proc.go:272\n"#,
            r#"runtime.goexit\n\t/usr/local/go/src/runtime/asm_amd64.s:1695"#
        );
        let cr_err1 = push(&format!(
            r#"{{"level":"error","ts":"2026-12-27T10:01:01Z","msg":"Reconciler error","controller":"order","controllerGroup":"app.example.io","controllerKind":"Order","namespace":"prod","name":"ord-041","reconcileID":"req-alpha-1","error":"failed to sync pod: connection refused","stacktrace":"{cr_stack}"}}"#
        ));
        let cr_err2 = push(&format!(
            r#"{{"level":"error","ts":"2026-12-27T10:01:02Z","msg":"Reconciler error","controller":"order","controllerGroup":"app.example.io","controllerKind":"Order","namespace":"prod","name":"ord-042","reconcileID":"req-beta-2","error":"failed to sync pod: connection refused","stacktrace":"{cr_stack}"}}"#
        ));

        // 2. Go `zap` error with `errorVerbose` multi-line stack + float epoch `ts`.
        let zap_err = push(
            r#"{"level":"dpanic","ts":1735293665.123,"logger":"payments","caller":"pay/charge.go:77","msg":"ledger invariant broken","error":"negative balance","errorVerbose":"negative balance\ngithub.com/acme/pay.Charge\n\t/workspace/pay/charge.go:77"}"#,
        );

        // 3. Go `zerolog` JSON with structured array `"stack": [{"func":...,"source":...,"line":...}]`.
        let zerolog_err = push(
            r#"{"level":"error","service":"ledger","time":"2026-12-27T10:01:06Z","error":"pq: deadlock detected","stack":[{"func":"github.com/acme/ledger.Commit","source":"/workspace/ledger/tx.go","line":"142"},{"func":"runtime.goexit","source":"/usr/local/go/src/runtime/asm_amd64.s","line":"1695"}],"message":"transaction aborted"}"#,
        );

        // 4. Go `slog` JSON with `"source": {"function":...,"file":...,"line":...}` + multi-line `"stack"`.
        let slog_err = push(
            r#"{"time":"2026-12-27T10:01:07.500Z","level":"ERROR","service":"ingest","source":{"function":"main.handleBatch","file":"/workspace/cmd/ingest/main.go","line":93},"msg":"batch ingest failed","err":"context deadline exceeded","stack":"main.handleBatch\n\t/workspace/cmd/ingest/main.go:93"}"#,
        );

        let out = format(&stdout, "", 8192).expect("Go/K8s JSON log stream should fold");
        // Routine controller-runtime reconciles must fold into 1 pattern under `[order]`, NOT 40 services!
        assert!(
            out.contains("×40 [order] INFO Successfully reconciled resource"),
            "{out}"
        );
        assert!(
            !out.contains("ord-001") && !out.contains("40 services"),
            "object names must not explode services:\n{out}"
        );
        // Identical controller-runtime reconciler errors dedup across reconcileID (`×2`) while
        // pinning the user's `OrderReconciler.Reconcile` frame and folding controller-runtime/runtime!
        assert!(
            out.contains(&format!("[stdout:{cr_err1}]"))
                && out.contains(&format!("last stdout:{cr_err2}")),
            "{out}"
        );
        assert!(
            out.contains("OrderReconciler).Reconcile") && out.contains("order_controller.go:88"),
            "user controller frame must be pinned:\n{out}"
        );
        assert!(
            out.contains("runtime/dependency frames"),
            "external Go runtime/controller-runtime frames should fold:\n{out}"
        );
        // Zap `errorVerbose`, zerolog array `stack`, and slog `source` + `stack` all preserved!
        assert!(
            out.contains(&format!("[stdout:{zap_err}]"))
                && out.contains("[payments] DPANIC ledger invariant broken")
                && out.contains("pay/charge.go:77"),
            "{out}"
        );
        assert!(
            out.contains(&format!("[stdout:{zerolog_err}]"))
                && out.contains("[ledger] ERROR transaction aborted")
                && out.contains("github.com/acme/ledger.Commit")
                && out.contains("/workspace/ledger/tx.go:142"),
            "{out}"
        );
        assert!(
            out.contains(&format!("[stdout:{slog_err}]"))
                && out.contains("[ingest] ERROR batch ingest failed")
                && out.contains("source=main.go:93")
                && out.contains("main.handleBatch"),
            "{out}"
        );

        // 5. Plain-text Rust `anyhow` error with blank lines before `Caused by:` and
        //    `Stack backtrace:` stays unified inside ONE error block!
        let mut anyhow_log = String::new();
        for i in 1..=20 {
            let _ = writeln!(
                anyhow_log,
                "2026-12-27T10:00:{:02}Z INFO worker processed job {i}",
                i % 60
            );
        }
        anyhow_log.push_str(concat!(
            "Error: failed to run migration\n",
            "\n",
            "Caused by:\n",
            "    0: migration 20261227_init failed\n",
            "    1: relation \"orders\" already exists\n",
            "\n",
            "Stack backtrace:\n",
            "   0: migrate::run\n",
            "             at src/migrate.rs:31:12\n",
        ));
        let a_out = format(&anyhow_log, "", 4096).expect("anyhow log should fold");
        assert!(a_out.contains("Error: failed to run migration"), "{a_out}");
        assert!(a_out.contains("Caused by:"), "{a_out}");
        assert!(
            a_out.contains("1: relation \"orders\" already exists"),
            "{a_out}"
        );
        assert!(a_out.contains("[stdout:21-29]"), "{a_out}");
    }

    #[test]
    fn scale_10000_line_linear_time_with_multi_service_errors_and_blank_runs() {
        // Build a 10,000+ line adversarial log combining:
        // - 8,500 routine JSON/text lines across 5 services
        // - 500 distinct services emitting open ERROR lines (tests O(1) open_blocks map!)
        // - 1,000 consecutive blank lines immediately after an open Python traceback
        //   (tests O(1) bounded `keep_open_across_blank` lookahead!)
        let mut stdout = String::with_capacity(900_000);
        let mut line_no = 0usize;
        for i in 0..8_500 {
            let svc = match i % 5 {
                0 => "api",
                1 => "worker",
                2 => "auth",
                3 => "billing",
                _ => "search",
            };
            let _ = writeln!(
                stdout,
                r#"{{"ts":"2026-12-27T10:{:02}:{:02}Z","level":"info","service":"{svc}","msg":"handled request req-{i:06} in {}ms"}}"#,
                (i / 60) % 60,
                i % 60,
                5 + (i % 40)
            );
            line_no += 1;
        }
        for s in 0..500 {
            let _ = writeln!(
                stdout,
                "svc-{s:03} | 2026-12-27T11:00:00Z ERROR upstream timeout on shard {s}"
            );
            line_no += 1;
        }
        let py_start = line_no + 1;
        stdout.push_str("Traceback (most recent call last):\n");
        stdout.push_str("  File \"/app/worker.py\", line 42, in run\n");
        stdout.push_str("    raise RuntimeError(\"boom\")\n");
        stdout.push_str("RuntimeError: boom\n");
        line_no += 4;
        for _ in 0..1_000 {
            stdout.push('\n');
            line_no += 1;
        }
        assert!(line_no >= 10_000);

        let started = std::time::Instant::now();
        let out = format(&stdout, "", 8192).expect("10,000-line log should fold");
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "10,000-line log folding took {:?} (expected linear time)",
            elapsed
        );
        assert!(out.len() <= 8192, "len={}", out.len());
        assert!(out.contains("10004 log lines"), "{out}");
        assert!(
            out.contains("[stdout:1-") || out.contains("×1700 [api]"),
            "{out}"
        );
        assert!(py_start > 8500);
        // Errors are prioritized first in report and bounded cleanly within max_bytes.
        assert!(out.contains("Errors & warnings:\n"), "{out}");
    }

    #[test]
    fn github_actions_workflow_logs_fold_groups_and_pin_every_error_and_warning_verbatim() {
        let mut stdout = String::new();
        let mut line_no = 0usize;
        let mut push = |s: &str| {
            stdout.push_str(s);
            stdout.push('\n');
            line_no += 1;
            line_no
        };

        push("2026-12-27T12:00:00.0000001Z ##[group]Run actions/checkout@v4");
        push(
            "2026-12-27T12:00:00.1000000Z ##[command]/usr/bin/git fetch --no-tags --fail-fast origin",
        );
        for i in 1..=25 {
            push(&format!(
                "2026-12-27T12:00:{i:02}.1234567Z Receiving objects: {i}% ({i}/25) in 12ms"
            ));
        }
        push("2026-12-27T12:00:26.0000000Z ##[endgroup]");

        push("2026-12-27T12:00:27.0000000Z ##[group]Run cargo test");
        for i in 1..=60 {
            push(&format!(
                "2026-12-27T12:01:{:02}.5000000Z test suite::case_{i:04} ... ok ({}ms)",
                i % 60,
                2 + (i % 15)
            ));
        }
        let warn1 = push(
            "2026-12-27T12:02:01.1000000Z ::warning file=src/lib.rs,line=12,title=Unused::unused variable `x`",
        );
        let warn2 = push(
            "2026-12-27T12:02:01.2000000Z ::warning file=src/lib.rs,line=88,title=Unused::unused variable `y`",
        );
        let notice_line = push(
            "2026-12-27T12:02:01.3000000Z ::notice title=Cache::Restored cache key cargo-linux-v4",
        );
        let err1 = push(
            "2026-12-27T12:02:02.1000000Z ::error file=src/orders.rs,line=42,col=5::assertion failed: expected 200, got 500",
        );
        let err2 = push(
            "2026-12-27T12:02:02.2000000Z ::error file=src/orders.rs,line=99,col=9::assertion failed: expected 201, got 503",
        );
        let runner_err =
            push("2026-12-27T12:02:03.0000000Z ##[error]Process completed with exit code 1.");
        push("2026-12-27T12:02:03.1000000Z ##[endgroup]");

        let raw_len = stdout.len();
        let out = format(&stdout, "", 8192).expect("GHA workflow log should fold");
        let reduction = 100.0 * (1.0 - out.len() as f64 / raw_len as f64);
        assert!(
            reduction >= 70.0,
            "expected >=70% reduction on GHA logs, got {reduction:.1}% ({raw_len} -> {} B)\n{out}",
            out.len()
        );

        // Every `::error`, `##[error]`, and `::warning` is pinned verbatim with exact `[stdout:N]`
        // and distinct line numbers / messages are NEVER merged into one another!
        assert!(
            out.contains(&format!(
                "[Run cargo test] ::error file=src/orders.rs,line=42,col=5::assertion failed: expected 200, got 500 [stdout:{err1}]"
            )),
            "{out}"
        );
        assert!(
            out.contains(&format!(
                "[Run cargo test] ::error file=src/orders.rs,line=99,col=9::assertion failed: expected 201, got 503 [stdout:{err2}]"
            )),
            "{out}"
        );
        assert!(
            out.contains(&format!(
                "[Run cargo test] ##[error]Process completed with exit code 1. [stdout:{runner_err}]"
            )),
            "{out}"
        );
        assert!(
            out.contains(&format!(
                "[Run cargo test] ::warning file=src/lib.rs,line=12,title=Unused::unused variable `x` [stdout:{warn1}]"
            )),
            "{out}"
        );
        assert!(
            out.contains(&format!(
                "[Run cargo test] ::warning file=src/lib.rs,line=88,title=Unused::unused variable `y` [stdout:{warn2}]"
            )),
            "{out}"
        );
        // `::notice` stays routine (never misclassified as error) and `##[command]` with `--fail-fast` stays routine.
        assert!(out.contains(&format!("[stdout:{notice_line}]")), "{out}");
        assert!(out.contains("3 errors · 2 warnings"), "{out}");
        assert!(
            out.contains("×60 [Run cargo test] test suite::case_<id> ... ok (<dur>)"),
            "{out}"
        );
        assert!(
            out.contains("×25 [Run actions/checkout@v4] Receiving objects:"),
            "{out}"
        );
        let before_recent = out.split("Recent:").next().unwrap_or(&out);
        assert!(
            !before_recent.contains("##[endgroup]"),
            "endgroup markers must not spam patterns:\n{out}"
        );

        // Also test `gh run view --log` tab-delimited `<job>\t<step>\t<ISO8601_ts>` format.
        let mut gh_log = String::new();
        for i in 1..=30 {
            let _ = writeln!(
                gh_log,
                "ci-build\tRun tests\t2026-12-27T12:00:{:02}.1000000Z running test case_00{i:02} ok",
                i % 60
            );
        }
        gh_log.push_str(
            "ci-build\tRun tests\t2026-12-27T12:00:31.2000000Z ::error file=src/api.rs,line=17::panic in handler\n",
        );
        let gh_out = format(&gh_log, "", 4096).expect("gh run view --log should fold");
        assert!(
            gh_out.contains(
                "[ci-build/Run tests] ::error file=src/api.rs,line=17::panic in handler [stdout:31]"
            ),
            "{gh_out}"
        );
        assert!(
            gh_out.contains("×30 [ci-build/Run tests] running test"),
            "{gh_out}"
        );
    }

    #[test]
    fn klog_multi_source_severity_and_10k_scale_pins_e_f_w_and_folds_i() {
        let mut stdout = String::with_capacity(950_000);
        let mut line_no = 0usize;
        let mut warn_line = 0usize;
        let mut err_line = 0usize;
        let mut fatal_start = 0usize;
        let mut fatal_end = 0usize;

        for i in 1..=5_000 {
            let sec = i % 60;
            let min = (i / 60) % 60;
            let _ = writeln!(
                stdout,
                "I1227 12:{min:02}:{sec:02}.123456 1 controller.go:42] Reconciled pod default/web-{i:04} in {}ms",
                3 + (i % 19)
            );
            line_no += 1;
            let _ = writeln!(
                stdout,
                "I1227 12:{min:02}:{sec:02}.223456 1 leaderelection.go:258] successfully renewed lease kube-system/controller-manager"
            );
            line_no += 1;
            if i == 1_200 {
                stdout.push_str(
                    "W1227 12:20:00.000100 1 reflector.go:535] watch of *v1.Pod ended with: too old resource version\n",
                );
                line_no += 1;
                warn_line = line_no;
            }
            if i == 2_500 {
                stdout.push_str(
                    "E1227 12:41:40.000200 1 controller.go:108] failed to sync deployment prod/billing: etcdserver: request timed out\n",
                );
                line_no += 1;
                err_line = line_no;
            }
            if i == 4_200 {
                stdout.push_str(
                    "F1227 12:55:00.000300 1 main.go:77] lost leader election lease; terminating controller\n",
                );
                line_no += 1;
                fatal_start = line_no;
                stdout.push_str("goroutine 1 [running]:\n");
                stdout.push_str("main.runController()\n");
                stdout.push_str("\t/app/cmd/controller/main.go:77 +0x1a4\n");
                line_no += 3;
                fatal_end = line_no;
            }
        }
        assert!(line_no > 10_000);

        let started = std::time::Instant::now();
        let out = format(&stdout, "", 8192).expect("10k-line klog should fold");
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "10k klog took {elapsed:?} (expected O(N))"
        );
        let reduction = 100.0 * (1.0 - out.len() as f64 / stdout.len() as f64);
        assert!(
            reduction >= 98.0,
            "expected >=98% reduction on 10k klog, got {reduction:.1}% ({} -> {} B)\n{out}",
            stdout.len(),
            out.len()
        );
        // E, F (with attached Go stacktrace), and W all pinned verbatim with exact line refs!
        assert!(
            out.contains(&format!(
                "ERROR controller.go:108] failed to sync deployment prod/billing: etcdserver: request timed out [stdout:{err_line}]"
            )),
            "{out}"
        );
        assert!(
            out.contains(&format!(
                "FATAL main.go:77] lost leader election lease; terminating controller [stdout:{fatal_start}-{fatal_end}]"
            )),
            "{out}"
        );
        assert!(out.contains("/app/cmd/controller/main.go:77"), "{out}");
        assert!(
            out.contains(&format!(
                "WARN reflector.go:535] watch of *v1.Pod ended with: too old resource version [stdout:{warn_line}]"
            )),
            "{out}"
        );
        // Routine `I` lines cleanly grouped per source file (`controller.go` vs `leaderelection.go`).
        assert!(
            out.contains(
                "×5000 INFO controller.go:<num>] Reconciled pod default/web-<id> in <dur>"
            ),
            "{out}"
        );
        assert!(out.contains("×5000 INFO leaderelection.go:<num>] successfully renewed lease kube-system/controller-manager"), "{out}");
    }

    #[test]
    fn split_date_time_rejects_multibyte_utf8_time_without_panicking() {
        assert_eq!(
            split_date_time("2026-11-25 10:00:01"),
            Some(("2026-11-25", "10:00:01"))
        );
        assert_eq!(
            split_date_time("Nov 25 12:34:56.789"),
            Some(("Nov 25", "12:34:56"))
        );
        // Byte 8 falls inside the 2-byte UTF-8 sequence `é` (`0xC3 0xA9`).
        assert_eq!(split_date_time("2026-11-25 12:34:5é"), None);
        assert_eq!(split_date_time("2026-11-25 12:34:é5"), None);
        assert_eq!(split_date_time("Nov 25 ab:cd:ef"), None);
    }
}
