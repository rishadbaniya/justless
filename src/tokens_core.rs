//! Measured byte-to-token conversion ratios and content-type classifier.
//!
//! Pure Layer 0 core split out of [`crate::tokens`] so lower layers (run
//! history, statusline, hooks) never depend on session transcript scanners.
use std::fmt::Write as _;
use std::io::Read;
use std::path::Path;

use serde_json::{Value, json};

/// The model whose token counts the ratios come from.
pub(crate) const MODEL: &str = "claude-sonnet-5-5";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Content {
    Code,
    Json,
    Prose,
    Logs,
}

/// One content type's measurement: `bytes` of UTF-8 in `samples` pieces of
/// `sources` files or command outputs counted as `tokens`.
struct Calibration {
    name: &'static str,
    sources: u32,
    samples: u32,
    bytes: u64,
    tokens: u64,
}

/// Measured on 2026-11-19 at commit e7d0926 with `MODEL`, the per-request
/// overhead subtracted. Indexed by [`Content`].
const CALIBRATION: [Calibration; 4] = [
    Calibration {
        name: "code",
        sources: 152,
        samples: 152,
        bytes: 1_499_977,
        tokens: 584_751,
    },
    Calibration {
        name: "json",
        sources: 10,
        samples: 13,
        bytes: 123_392,
        tokens: 55_462,
    },
    Calibration {
        name: "prose",
        sources: 15,
        samples: 22,
        bytes: 267_944,
        tokens: 96_407,
    },
    Calibration {
        name: "logs",
        sources: 33,
        samples: 34,
        bytes: 139_440,
        tokens: 63_191,
    },
];

const _: () = {
    let mut i = 0;
    while i < CALIBRATION.len() {
        let c = &CALIBRATION[i];
        assert!(c.bytes > 0 && c.tokens > 0 && c.tokens <= c.bytes);
        i += 1;
    }
};

impl Content {
    const ALL: [Content; 4] = [Content::Code, Content::Json, Content::Prose, Content::Logs];

    #[inline]
    const fn calibration(self) -> &'static Calibration {
        &CALIBRATION[self as usize]
    }

    #[inline]
    pub(crate) const fn name(self) -> &'static str {
        self.calibration().name
    }

    #[inline]
    pub(crate) const fn bytes_per_token(self) -> f64 {
        let c = self.calibration();
        c.bytes as f64 / c.tokens as f64
    }

    /// Estimated tokens in `bytes` of this content, rounded up.
    /// Exact integer ceiling arithmetic in `u128` avoids overflow and
    /// floating-point precision loss across all `u64` byte sizes.
    #[inline]
    pub(crate) const fn tokens(self, bytes: u64) -> u64 {
        if bytes == 0 {
            return 0;
        }
        let c = self.calibration();
        let tokens = (bytes as u128 * c.tokens as u128).div_ceil(c.bytes as u128);
        if tokens > u64::MAX as u128 {
            u64::MAX
        } else {
            tokens as u64
        }
    }

    /// [`Content::tokens`] for net savings, which can be negative.
    #[inline]
    pub(crate) const fn tokens_signed(self, bytes: i64) -> i64 {
        let raw = self.tokens(bytes.unsigned_abs());
        let tokens = if raw > i64::MAX as u64 {
            i64::MAX
        } else {
            raw as i64
        };
        if bytes < 0 { -tokens } else { tokens }
    }
}

/// How reports describe the estimate.
pub(crate) fn method() -> String {
    let mut out = format!("UTF-8 bytes / bytes per token by content type, measured with {MODEL}: ");
    for (i, c) in Content::ALL.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        let _ = write!(out, "{} {:.2}", c.name(), c.bytes_per_token());
    }
    out
}

/// Saved bytes by content type, and the tokens they are estimated to be. A run
/// whose preview outgrew its output subtracts from its type's savings, as it
/// does from the byte totals.
#[derive(Default)]
pub(crate) struct Estimate {
    saved: [i64; 4],
    net: [i64; 4],
}

impl Estimate {
    pub(crate) fn add(&mut self, content: Content, saved: i64, net: i64) {
        let i = content as usize;
        self.saved[i] = self.saved[i].saturating_add(saved);
        self.net[i] = self.net[i].saturating_add(net);
    }

    /// Adds another estimate's bytes, as when several projects' totals are summed.
    pub(crate) fn merge(&mut self, other: &Estimate) {
        for c in Content::ALL {
            self.add(c, other.saved[c as usize], other.net[c as usize]);
        }
    }

    pub(crate) fn saved_tokens(&self) -> u64 {
        let mut total = 0i128;
        for c in Content::ALL {
            total += i128::from(c.tokens_signed(self.saved[c as usize]));
        }
        if total <= 0 {
            0
        } else {
            u64::try_from(total).unwrap_or(u64::MAX)
        }
    }

    pub(crate) fn net_tokens(&self) -> i64 {
        let mut total = 0i128;
        for c in Content::ALL {
            total += i128::from(c.tokens_signed(self.net[c as usize]));
        }
        total.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
    }

    /// Each type's bytes and calibration, so a reader can redo the arithmetic.
    pub(crate) fn json(&self) -> Value {
        let mut types = serde_json::Map::new();
        for c in Content::ALL {
            let cal = c.calibration();
            types.insert(
                c.name().to_owned(),
                json!({
                    "saved_bytes": self.saved[c as usize],
                    "net_saved_bytes": self.net[c as usize],
                    "bytes_per_token": (c.bytes_per_token() * 1000.0).round() / 1000.0,
                    "sample_sources": cal.sources,
                    "samples": cal.samples,
                    "sample_bytes": cal.bytes,
                    "sample_tokens": cal.tokens,
                }),
            );
        }
        Value::Object(types)
    }

    /// The ratios applied, most saved bytes first, such as
    /// `2.21 bytes per token for logs, 2.57 for code`.
    pub(crate) fn basis(&self) -> String {
        let mut used = [Content::Logs; 4];
        let mut count = 0usize;
        for c in Content::ALL {
            if self.saved[c as usize] > 0 || self.net[c as usize] != 0 {
                used[count] = c;
                count += 1;
            }
        }
        if count == 0 {
            count = 1;
        }
        let slice = &mut used[..count];
        slice.sort_by_key(|&c| std::cmp::Reverse(self.saved[c as usize]));
        let mut out = String::with_capacity(count * 24);
        for (i, c) in slice.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            let unit = if i == 0 { " bytes per token" } else { "" };
            let _ = write!(out, "{:.2}{unit} for {}", c.bytes_per_token(), c.name());
        }
        out
    }
}

/// Bytes of a run's archived streams read to decide its content type.
pub(crate) const SNIFF: u64 = 8192;

/// The content type of a run's output, from the start of its archived stdout and
/// then stderr. Without an archive, command output counts as logs.
pub(crate) fn run_content(directory: &Path) -> Content {
    let mut sample = [0u8; SNIFF as usize];
    let mut len = 0usize;
    for stream in ["stdout", "stderr"] {
        if len >= sample.len() {
            break;
        }
        let Ok(mut file) = crate::text::open_regular(&directory.join(stream)) else {
            continue;
        };
        while len < sample.len() {
            match file.read(&mut sample[len..]) {
                Ok(0) => break,
                Ok(n) => len += n,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    }
    classify(&sample[..len])
}

/// JSON when the text opens a JSON value; code when two lines in five look like
/// source or a patch; prose when half read as sentences or Markdown; else logs.
/// A line that starts with a location or a level, as compilers and linters
/// print them, counts as neither code nor prose.
pub(crate) fn classify(sample: &[u8]) -> Content {
    if sample.is_empty() {
        return Content::Logs;
    }
    let text = String::from_utf8_lossy(sample);
    let trimmed = text.trim_start();
    if trimmed.starts_with(['{', '[']) {
        let mut values =
            serde_json::Deserializer::from_str(trimmed).into_iter::<serde::de::IgnoredAny>();
        match values.next() {
            Some(Ok(_)) => return Content::Json,
            // The sample ends inside the first value.
            Some(Err(error)) if error.is_eof() => return Content::Json,
            _ => {}
        }
    }
    let (mut lines, mut code, mut prose) = (0usize, 0usize, 0usize);
    for line in text.lines().take(300) {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        lines += 1;
        if log_line(line) {
            continue;
        } else if markdown_line(line) {
            prose += 1;
        } else if code_line(line) {
            code += 1;
        } else if prose_line(line) {
            prose += 1;
        }
    }
    if lines > 0 && code * 5 >= lines * 2 {
        Content::Code
    } else if lines > 0 && prose * 2 >= lines {
        Content::Prose
    } else {
        Content::Logs
    }
}

/// `src/lib.rs:1:21`, `error[E0308]:`, `warning:`, `[INFO]`, ` --> `, `= note:` or
/// a numbered source line under a diagnostic, `12 | let x = 1;`.
fn log_line(line: &str) -> bool {
    const LEVELS: [&str; 10] = [
        "error", "warning", "warn", "note", "help", "info", "debug", "trace", "fatal", "panic",
    ];
    let mut words = line.split_whitespace();
    let first = words.next().unwrap_or("");
    let is_level = (first.ends_with([':', ']']) || first.starts_with('[')) && {
        let level = first
            .trim_start_matches('[')
            .split([':', '[', ']'])
            .next()
            .unwrap_or("");
        LEVELS.iter().any(|l| level.eq_ignore_ascii_case(l))
    };
    first
        .split(':')
        .nth(1)
        .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
        || is_level
        || ["-->", "=", "^"].contains(&first)
        // A diagnostic's gutter, not a Markdown table row.
        || (first == "|" && !line.ends_with('|'))
        || (!first.is_empty()
            && first.bytes().all(|b| b.is_ascii_digit())
            && words.next() == Some("|"))
}

fn code_line(line: &str) -> bool {
    const STARTS: [&str; 34] = [
        "fn ",
        "pub ",
        "let ",
        "use ",
        "impl ",
        "struct ",
        "enum ",
        "mod ",
        "match ",
        "def ",
        "class ",
        "import ",
        "from ",
        "return ",
        "const ",
        "function ",
        "var ",
        "if ",
        "for ",
        "while ",
        "else ",
        "end ",
        "#include",
        "package ",
        "func ",
        "local ",
        "//",
        "/*",
        "#[",
        "#!",
        "diff --git",
        "@@ ",
        "+++ ",
        "--- ",
    ];
    if ["end", "else", "fi", "done", "esac"].contains(&line)
        || line.ends_with(" then")
        || line.ends_with(" do")
    {
        return true;
    }
    let mut words = line.split_whitespace();
    let first = words.next().unwrap_or("");
    // An assignment such as `name = "justless"` or `total := 0`.
    let assignment = first
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
        && matches!(words.next(), Some("=" | ":="));
    line.ends_with(['{', '}', ';', '(', ')', ',', '['])
        || assignment
        || (line.starts_with('[') && line.ends_with(']'))
        || STARTS.iter().any(|start| line.starts_with(start))
}

/// A Markdown heading, list item, quote or table row. A removed patch line such
/// as `-    let x = 1;` is not a list item.
fn markdown_line(line: &str) -> bool {
    if line.len() > 1 && line.starts_with('|') && line.ends_with('|') {
        return true;
    }
    ["#### ", "### ", "## ", "# ", "- ", "* ", "> "]
        .iter()
        .find_map(|start| line.strip_prefix(start))
        .is_some_and(|body| !body.starts_with(char::is_whitespace) && !body.is_empty())
}

/// A line of at least six words whose other characters are mostly letters.
fn prose_line(line: &str) -> bool {
    let (mut words, mut visible, mut letters) = (0usize, 0usize, 0usize);
    let mut in_word = false;
    for c in line.chars() {
        if c.is_whitespace() {
            in_word = false;
        } else {
            if !in_word {
                words += 1;
                in_word = true;
            }
            visible += 1;
            if c.is_alphabetic() {
                letters += 1;
            }
        }
    }
    words >= 6 && letters.saturating_mul(10) >= visible.saturating_mul(7)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(path: &str) -> Vec<u8> {
        let mut bytes = std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join(path)).unwrap();
        bytes.truncate(SNIFF as usize);
        bytes
    }

    #[test]
    fn estimates_use_each_types_measured_ratio() {
        assert_eq!(Content::Code.tokens(1_499_977), 584_751);
        assert_eq!(Content::Logs.tokens(1), 1);
        assert_eq!(Content::Prose.tokens_signed(-267_944), -96_407);
        let mut estimate = Estimate::default();
        estimate.add(Content::Logs, 139_440, -139_440);
        estimate.add(Content::Json, 123_392, 0);
        assert_eq!(estimate.saved_tokens(), 63_191 + 55_462);
        assert_eq!(estimate.net_tokens(), -63_191);
        assert_eq!(
            estimate.basis(),
            "2.21 bytes per token for logs, 2.22 for json"
        );
        assert!(method().ends_with("code 2.57, json 2.22, prose 2.78, logs 2.21"));
    }

    #[test]
    fn classifies_fixture_sources_documents_data_and_tool_output() {
        for path in [
            "fixtures/lookup/src/net/retry.rs",
            "fixtures/mixed/frontend/orders.ts",
            "fixtures/mixed/backend/orders.py",
            "fixtures/failing/src/pricing.rs",
        ] {
            assert_eq!(classify(&read(path)), Content::Code, "{path}");
        }
        for path in [
            "fixtures/affected/docs/pricing.md",
            "fixtures/lookup/docs/operations.md",
        ] {
            assert_eq!(classify(&read(path)), Content::Prose, "{path}");
        }
        for path in [
            "fixtures/lookup/package-lock.json",
            "fixtures/affected/ledger/fixtures/rates.json",
        ] {
            assert_eq!(classify(&read(path)), Content::Json, "{path}");
        }
        for path in ["mypy.txt", "ruff.txt", "golangci.txt", "cargo_targets.txt"] {
            let path = format!("fixtures/lint/{path}");
            assert_eq!(classify(&read(&path)), Content::Logs, "{path}");
        }
        assert_eq!(classify(b"[1, 2"), Content::Json);
        assert_eq!(classify(b"[justless run-abc] exit 0\n"), Content::Logs);
        // Search matches start with a location, even over source.
        assert_eq!(classify(b"src/a.rs:3:    let x = f(y);\n"), Content::Logs);
        assert_eq!(classify(b""), Content::Logs);
    }

    #[test]
    fn byte_token_conversions_handle_zero_one_multi_gb_and_extremes_without_overflow() {
        const GIB: u64 = 1 << 30;
        let samples = [
            0u64,
            1,
            2,
            3,
            4096,
            GIB,
            4 * GIB,
            64 * GIB,
            1u64 << 53,
            i64::MAX as u64,
            u64::MAX,
        ];
        for content in Content::ALL {
            let cal = content.calibration();
            assert!(content.bytes_per_token().is_finite() && content.bytes_per_token() > 1.0);
            assert_eq!(content.tokens(0), 0);
            assert_eq!(content.tokens(1), 1);
            assert_eq!(content.tokens_signed(0), 0);
            assert_eq!(content.tokens_signed(1), 1);
            assert_eq!(content.tokens_signed(-1), -1);

            let mut prev = 0u64;
            for bytes in samples {
                let expected = u64::try_from(
                    (u128::from(bytes) * u128::from(cal.tokens)).div_ceil(u128::from(cal.bytes)),
                )
                .unwrap();
                let got = content.tokens(bytes);
                assert_eq!(got, expected, "{:?} at {bytes} bytes", content);
                assert!(got >= prev, "{:?} must be monotonic at {bytes}", content);
                prev = got;
            }

            for signed in [0i64, 1, 4 * GIB as i64, 64 * GIB as i64, i64::MAX] {
                let pos = content.tokens_signed(signed);
                let neg = content.tokens_signed(-signed);
                assert_eq!(pos, -neg, "{:?} symmetry at {signed}", content);
            }
            let min_tokens = content.tokens_signed(i64::MIN);
            assert!(min_tokens < 0);
            assert_eq!(
                min_tokens.unsigned_abs(),
                content.tokens(i64::MIN.unsigned_abs())
            );
        }

        // Huge opposing estimates across content types cancel cleanly in i128
        // without premature i64 saturation.
        let mut estimate = Estimate::default();
        estimate.add(Content::Code, i64::MAX, i64::MAX);
        estimate.add(Content::Logs, i64::MAX, i64::MAX);
        estimate.add(Content::Json, i64::MAX, i64::MAX);
        estimate.add(Content::Prose, -i64::MAX, -i64::MAX);
        let expected_net = i128::from(Content::Code.tokens_signed(i64::MAX))
            + i128::from(Content::Logs.tokens_signed(i64::MAX))
            + i128::from(Content::Json.tokens_signed(i64::MAX))
            + i128::from(Content::Prose.tokens_signed(-i64::MAX));
        assert_eq!(estimate.net_tokens(), expected_net as i64);
        assert_eq!(estimate.saved_tokens(), expected_net as u64);
    }
}
