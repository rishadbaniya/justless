//! Structured streaming parsers and compactors for polyglot test runners:
//! Pytest, Python `unittest`, Go `go test`, .NET `dotnet test`, Maven Surefire/
//! Failsafe, Gradle, Swift (`XCTest` and Swift Testing), CTest, Elixir
//! `mix test`, `deno test`, Flutter/Dart (`flutter test`, `dart test`),
//! Bazel (`bazel test`), Ruby Minitest (`rails test`, `rake test`,
//! `ruby -Itest`), Zig (`zig test`, `zig build test`), and Mocha (`mocha`).
//!
//! Each runner is parsed by a dedicated streaming sub-scanner across both
//! `stdout` and `stderr`, emitting exact 1-based inclusive `[stdout:A-B]` /
//! `[stderr:A-B]` line pointers, root-cause deduplication (normalizing volatile
//! hex addresses, ephemeral tempdirs, UUIDs, timestamps, and durations), and
//! parametrized test family folding.
//!
//! Reports are strictly fail-closed:
//! - A nonzero exit code with zero parsed failures/errors/races/panics returns `None`.
//! - Any contradiction between reported failure counts and parsed failures returns `None`.
//! - Output is never replaced unless strictly smaller than the raw stream(s) it covers
//!   and within `budget`.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::LazyLock;

use regex::Regex;

use crate::summary::{Item, short};
use justless_core::text::{Stream, source_digest};
use justless_core::view_util::{LineRange, OtherLines, StreamRangeTag, strip_ansi_cow};

/// Diagnostics of `other` stream text kept in a report.
const KEPT_DIAGNOSTICS: usize = 8;
/// Hard cap on distinct failures tracked in memory; exceeding this fails closed.
const FAILURE_LIMIT: usize = 2048;
/// Maximum excerpt lines retained per failure block.
const MAX_EXCERPT: usize = 4;
/// Maximum buffered pre-failure log lines per active test (Go `-v`, Swift).
const MAX_BUFFERED_TEST_LINES: usize = 64;
/// Maximum concurrent active tests buffered before dropping oldest tracking.
const MAX_ACTIVE_TESTS: usize = 512;

// ---------------------------------------------------------------------------
// Shared Normalization & Pattern Regexes
// ---------------------------------------------------------------------------

static VOLATILE_TS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?-u)[0-9]{4}-[0-9]{2}-[0-9]{2}[T ][0-9]{2}:[0-9]{2}:[0-9]{2}(?:\.[0-9]+)?(?:Z|[+-][0-9]{2}:?[0-9]{2})?")
        .expect("volatile timestamp pattern")
});
static VOLATILE_UUID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i-u)\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b")
        .expect("volatile uuid pattern")
});
static VOLATILE_HEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i-u)\b0x[0-9a-f]{6,}\b").expect("volatile hex pattern"));
static VOLATILE_OFFSET: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i-u)\+0x[0-9a-f]+\b").expect("volatile offset pattern"));
static VOLATILE_TIME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b[0-9]+(?:\.[0-9]+)?\s*(?:ns|us|µs|ms|s|sec|seconds?)\b")
        .expect("volatile time pattern")
});
static VOLATILE_GOROUTINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?-u)\bgoroutine [0-9]+\b").expect("volatile goroutine pattern"));
static EPHEMERAL_PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?:",
        r"(?:/private)?/var/folders/[^/\s\x22'`,;)}\]:]+/[^/\s\x22'`,;)}\]:]+/T/(?:[^/\s\x22'`,;)}\]:]+/)*?\.?[A-Za-z0-9._-]+",
        r"|/(?:var/)?tmp/(?:pytest-of-[^/\s\x22'`,;)}\]:]+/)?(?:[^/\s\x22'`,;)}\]:]+/)*?(?:[A-Za-z0-9_-]+[-_])?(?:tmp|Test)[A-Za-z0-9._-]+",
        r"|/(?:var/)?tmp/\.?tmp[A-Za-z0-9._-]+",
        r"|[A-Za-z]:\\Users\\[^\\\s\x22'`,;)}\]:]+\\AppData\\Local\\Temp\\(?:[^\\\s\x22'`,;)}\]:]+\\)*?\.?[A-Za-z0-9._-]+",
        r")",
    ))
    .expect("ephemeral path pattern")
});

// Pytest regexes
static PYTEST_LOC_ERR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^([^\s:]+\.py):(\d+):\s+(.+)$").expect("pytest location error pattern")
});
static PYTEST_BARE_LOC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^([^\s:]+\.py):(\d+)\s*$").expect("pytest bare location pattern")
});
static PYTEST_FIXTURE_FILE_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^file\s+([^\s,]+\.py),\s+line\s+(\d+)\s*$")
        .expect("pytest fixture file line pattern")
});
static PYTEST_FILE_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"^\s*File "([^"]+)", line (\d+)(?:, in .*)?$"#).expect("python file line pattern")
});
static PYTEST_SUMMARY_COUNT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(\d+)\s+(failed|passed|errors?|skipped|xfailed|xpassed|deselected|warnings?)\b")
        .expect("pytest summary count pattern")
});
static PYTEST_SUMMARY_TIME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bin\s+\d+(?:\.\d+)?s\b").expect("pytest summary time pattern"));

// Unittest regexes
static UNITTEST_RAN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^Ran (\d+) tests? in \d+(?:\.\d+)?s$").expect("unittest ran pattern")
});
static UNITTEST_FAILED_FIELD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(failures|errors|unexpected successes)=(\d+)").expect("unittest failed field")
});

// Go regexes
static GO_FILE_LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"([^\s:]+\.go:\d+(?::\d+)?)").expect("go file location pattern"));

// Dotnet regexes
static DOTNET_STACK_LOC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\bin\s+(.+?):line\s+(\d+)\s*$").expect("dotnet stack location pattern")
});
static DOTNET_SUMMARY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(Passed!|Failed!)\s+-\s+Failed:\s*(\d+),\s*Passed:\s*(\d+),\s*Skipped:\s*(\d+),\s*Total:\s*(\d+)")
        .expect("dotnet summary pattern")
});

// Maven regexes
static MAVEN_TOTALS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"Tests run:\s*(\d+),\s*Failures:\s*(\d+),\s*Errors:\s*(\d+),\s*Skipped:\s*(\d+)")
        .expect("maven totals pattern")
});
static JAVA_FRAME_LOC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*at\s+(?:[A-Za-z0-9_.$@-]+/+)?([A-Za-z_][\w$.<>-]*)\(([^():]+\.(?:java|kt|scala|groovy):\d+)\)")
        .expect("java frame loc pattern")
});

// Gradle regexes
static GRADLE_COMPLETED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(\d+) tests? completed,\s*(\d+) failed(?:,\s*(\d+) skipped)?$")
        .expect("gradle completed pattern")
});
static GRADLE_INLINE_LOC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\bat\s+([^\s()]+\.(?:java|kt|scala|groovy):\d+)").expect("gradle inline loc")
});

// Swift regexes
static SWIFT_XCTEST_CASE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^Test Case '([^']+)' (started|passed|failed)").expect("swift xctest case pattern")
});
static SWIFT_XCTEST_DIAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(.+?\.swift:\d+(?::\d+)?):\s+error:\s+(.+?)\s*:\s*(.+)$")
        .expect("swift xctest diagnostic pattern")
});
static SWIFT_XCTEST_EXECUTED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^Executed (\d+) tests?,\s+with (\d+) failures?").expect("swift executed pattern")
});
static SWIFT_TESTING_ISSUE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"^✘\s+(?:Test (?:"([^"]+)"|(\S+))|Passing .+ to (?:"([^"]+)"|(\S+)))\s+recorded an issue(?: with \d+ arguments? .+)?\s+at\s+([^\s:]+:\d+(?::\d+)?):\s*(.+)$"#)
        .expect("swift testing issue pattern")
});
static SWIFT_TESTING_FAIL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"^✘\s+Test (?:"([^"]+)"|(\S+))(?: with \d+ test cases)? failed after "#)
        .expect("swift testing fail pattern")
});
static SWIFT_TESTING_PASS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"^✔\s+(?:Test (?:"[^"]+"|\S+)(?: with \d+ test cases)?|Passing .+ to (?:"[^"]+"|\S+)) passed after "#)
        .expect("swift testing pass pattern")
});
static SWIFT_TESTING_ARG_FAIL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"^✘\s+Passing .+ to (?:"[^"]+"|\S+) failed after "#)
        .expect("swift testing arg fail pattern")
});
static SWIFT_TESTING_RUN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(✔|✘)\s+Test run with (\d+) tests?(?: in \d+ suites?)?\s+(passed|failed) after .+?with (\d+) issues?\.|^(✔)\s+Test run with (\d+) tests?(?: in \d+ suites?)?\s+passed after ")
        .expect("swift testing run pattern")
});

// CTest regexes
static CTEST_RESULT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*\d+/\d+\s+Test\s+#\s*(\d+):\s+(\S+)\s+\.+\s*(\*\*\*[^*\r\n]+?|Passed)(?:\s+\d+(?:\.\d+)?\s+sec)?\s*$")
        .expect("ctest result pattern")
});
static CTEST_VERBOSE_LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(\d+):\s*(.*)$").expect("ctest verbose line pattern"));
static CTEST_FILE_LOC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"((?:[A-Za-z]:[\\/]|/|\./)?[^\s()'`\x22=:]+?\.(?:c|cc|cpp|cxx|h|hpp|hh|cu|rs|py|go):\d+(?::\d+)?)")
        .expect("ctest file location pattern")
});
static CTEST_TOTAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\d+%\s+tests passed,\s+(\d+)\s+tests? failed out of\s+(\d+)$")
        .expect("ctest total pattern")
});
static CTEST_FAILED_LIST: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*(\d+)\s+-\s+(\S+)\s+\(([^)]+)\)\s*$").expect("ctest failed list pattern")
});

// Mix regexes
static MIX_FAILURE_HEADER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*(\d+)\)\s+(.+)$").expect("mix failure header pattern"));
static MIX_TOTAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:^|,\s*)(\d+)\s+(?:tests?|doctests?|properties|property),\s+(\d+)\s+failures?")
        .expect("mix total pattern")
});
static MIX_LOC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^([^\s:]+\.exs?:\d+)(?::\s|$)").expect("mix file location pattern")
});
static MIX_INLINE_LOC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"([^\s:()]+\.exs?:\d+)(?::\s|$)").expect("mix inline file location pattern")
});

// Deno regexes
static DENO_TOTAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(ok|FAILED)\s*\|\s*(\d+)\s+passed(?:\s*\([^)]*\))?\s*\|\s*(\d+)\s+failed")
        .expect("deno total pattern")
});
static DENO_FILE_LOC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:file://)?((?:[A-Za-z]:[\\/]|/|\./)?[^\s()'`\x22]+?\.(?:ts|tsx|js|jsx|mjs|mts):\d+(?::\d+)?)")
        .expect("deno file loc pattern")
});

// Dart / Flutter test regexes
static DART_TEST_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*(\d{2,}:\d{2})\s+\+(\d+)(?:\s+~(\d+))?(?:\s+-(\d+))?:\s*(.+)$")
        .expect("dart test line pattern")
});
static DART_TERSE_FRAME_LOC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^((?:file://|package:|dart:)?[^\s]+\.dart)\s+(\d+:\d+)\s+\S")
        .expect("dart terse stack frame pattern")
});
static DART_TERSE_FRAME_PKG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:package:|dart:)[A-Za-z0-9_./-]+\s{2,}\S")
        .expect("dart terse framework frame pattern")
});
static DART_VM_FRAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^#\d+\s+\S.*?\(([^()\s]+?\.dart:\d+(?::\d+)?)\)\s*$")
        .expect("dart vm stack frame pattern")
});
static DART_INLINE_LOC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"((?:[A-Za-z]:[\\/]|/|\./)?[^\s()'`\x22=:]+?\.dart:\d+(?::\d+)?)")
        .expect("dart inline file location pattern")
});

// Bazel `bazel test` regexes
static BAZEL_RESULT_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^((?:@{1,2}[A-Za-z0-9_.+-]+)?//[^\s]+(?:\s+\(shard \d+ of \d+\))?)\s+(\(cached\)\s+)?(PASSED|FAILED TO BUILD|FAILED|TIMEOUT|FLAKY|INCOMPLETE|SKIPPED|NO STATUS)(?:\s*,?\s*(.*))?$",
    )
    .expect("bazel result line pattern")
});
static BAZEL_STREAM_EVENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(FAIL|TIMEOUT|FLAKY|PASS):\s+((?:@{1,2}[A-Za-z0-9_.+-]+)?//[^\s]+(?:\s+\(shard \d+ of \d+\))?)(.*)$",
    )
    .expect("bazel stream event pattern")
});
static BAZEL_TARGET_FAILED_TO_BUILD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^Target\s+((?:@{1,2}[A-Za-z0-9_.+-]+)?//[^\s]+)\s+failed to build\b")
        .expect("bazel target failed to build pattern")
});
static BAZEL_TEST_OUTPUT_START: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^={10,}\s+Test output for\s+(.+?):\s*$").expect("bazel test output start pattern")
});
static BAZEL_EXECUTED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^Executed (\d+) out of (\d+) tests?:\s*(.+)$").expect("bazel executed pattern")
});
static BAZEL_EXECUTED_PASS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(\d+)\s+tests?\s+pass\b").expect("bazel executed pass"));
static BAZEL_EXECUTED_FAIL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(\d+)\s+(?:tests?\s+)?(?:fails?\s+(?:locally|remotely|to\s+build)|(?:does|do)\s+not\s+build|timed?\s+out|incomplete)\b")
        .expect("bazel executed fail")
});
static BAZEL_EXECUTED_FLAKY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(\d+)\s+(?:was|were)\s+flaky\b").expect("bazel executed flaky")
});
static BAZEL_EXECUTED_SKIPPED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(\d+)\s+(?:was|were)\s+skipped\b").expect("bazel executed skipped")
});
static BAZEL_PROGRESS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\[\d+\s*/\s*\d+\]\s+").expect("bazel progress pattern"));
static BAZEL_BUILD_FAILED_COUNT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^INFO:\s+Build completed,\s+(\d+)\s+tests?\s+FAILED\b")
        .expect("bazel build failed count")
});
static BAZEL_INLINE_LOC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"((?:[A-Za-z]:[\\/]|/|\./)?[^\s()'`\x22=:]+?\.(?:cc|cpp|cxx|h|hpp|c|go|py|rs|java|kt|ts|tsx|js|jsx|rb|swift|zig|sh):\d+(?::\d+)?)",
    )
    .expect("bazel inline loc pattern")
});

// Ruby Minitest / `rails test` regexes
static MINITEST_BLOCK_HEADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*(?:\d+\)\s+)?(Failure|Error|Skipped):\s*$")
        .expect("minitest block header pattern")
});
static MINITEST_TEST_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^([^\s#:]+#[^\s\[:]+)(?:\s+\[([^\]]+)\])?:\s*$")
        .expect("minitest test line pattern")
});
static MINITEST_TOTALS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(\d+)\s+runs?,\s+(\d+)\s+assertions?,\s+(\d+)\s+failures?,\s+(\d+)\s+errors?,\s+(\d+)\s+skips?\b",
    )
    .expect("minitest totals pattern")
});
static MINITEST_VERBOSE_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[^\s#]+#\S+\s+=\s+\d+(?:\.\d+)?\s+s\s+=\s+[.FES]$")
        .expect("minitest verbose line pattern")
});
static MINITEST_RUBY_FRAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s+(.+?\.rb:\d+):in\s+").expect("minitest ruby backtrace frame pattern")
});

// Zig `zig test` / `zig build test` regexes
static ZIG_TEST_STATUS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(\d+)/(\d+)\s+(.+?)\.\.\.(OK|SKIP|FAIL(?:\s*\([^)]*\))?)\s*$")
        .expect("zig test status pattern")
});
static ZIG_TEST_INLINE_START: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(\d+)/(\d+)\s+(.+?)\.\.\.(.*)$").expect("zig test inline start pattern")
});
static ZIG_STANDALONE_FAIL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^FAIL(?:\s*\(([^)]+)\))?\s*$").expect("zig standalone fail"));
static ZIG_BUILD_TEST_FAIL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^error:\s+'([^']+)'\s+failed:\s*(.*)$").expect("zig build test fail pattern")
});
static ZIG_STACK_FRAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^([^\s:]+\.zig:\d+(?::\d+)?):\s+0x[0-9a-fA-F]+\s+in\s+(.+)$")
        .expect("zig stack frame pattern")
});
static ZIG_SUMMARY_COUNTS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(\d+)\s+passed;\s+(\d+)\s+skipped;\s+(\d+)\s+failed(?:;\s+(\d+)\s+leaked)?\.?$")
        .expect("zig summary counts pattern")
});
static ZIG_ALL_PASSED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^All\s+(\d+)\s+tests?\s+passed\.$").expect("zig all passed"));
static ZIG_BUILD_SUMMARY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^Build Summary:\s+\d+/\d+\s+steps?\s+succeeded(?:;\s+\d+\s+failed)?;\s+(\d+)/(\d+)\s+tests?\s+passed(?:;\s+(\d+)\s+skipped)?(?:;\s+(\d+)\s+failed)?(?:;\s+(\d+)\s+leaked)?",
    )
    .expect("zig build summary pattern")
});

// Mocha regexes
static MOCHA_PASSING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*(\d+)\s+passing\s+\([^)]+\)\s*$").expect("mocha passing pattern")
});
static MOCHA_PENDING: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*(\d+)\s+pending\s*$").expect("mocha pending pattern"));
static MOCHA_FAILING: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*(\d+)\s+failing\s*$").expect("mocha failing pattern"));
static MOCHA_FAILURE_NUM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(\s*)(\d+)\)\s+(.+)$").expect("mocha failure num pattern"));
static MOCHA_STACK_LOC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^\s*at\s+(?:.*?\()?(?:file://)?((?:[A-Za-z]:[\\/]|/|\./)?[^\s()'`\x22]+?\.(?:js|cjs|mjs|ts|tsx|jsx|mts|cts):\d+(?::\d+)?)\)?\s*$",
    )
    .expect("mocha stack loc pattern")
});
static MOCHA_TIMEOUT_LOC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\(((?:[A-Za-z]:[\\/]|/|\./)?[^()]+?\.(?:js|cjs|mjs|ts|tsx|jsx|mts|cts)(?::\d+(?::\d+)?)?)\)\s*$",
    )
    .expect("mocha timeout loc pattern")
});

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Runner {
    Pytest,
    Unittest,
    GoTest,
    Dotnet,
    Maven,
    Gradle,
    Swift,
    Ctest,
    Mix,
    Deno,
    DartTest,
    Bazel,
    Minitest,
    Zig,
    Mocha,
}

impl Runner {
    pub fn label(self) -> &'static str {
        match self {
            Self::Pytest => "pytest",
            Self::Unittest => "unittest",
            Self::GoTest => "go test",
            Self::Dotnet => "dotnet test",
            Self::Maven => "mvn test",
            Self::Gradle => "gradle test",
            Self::Swift => "swift test",
            Self::Ctest => "ctest",
            Self::Mix => "mix test",
            Self::Deno => "deno test",
            Self::DartTest => "dart test",
            Self::Bazel => "bazel test",
            Self::Minitest => "minitest",
            Self::Zig => "zig test",
            Self::Mocha => "mocha",
        }
    }
}

/// Identify a supported polyglot test runner from command words, excluding
/// machine-formatted or non-executing invocations (`--json`, `--help`, etc.).
pub fn runner_for_words(words: &[&str]) -> Option<Runner> {
    let owned = justless_shell::wrappers::effective(words);
    let refs: Vec<&str> = match &owned {
        Some(w) => w.iter().map(String::as_str).collect(),
        None => words.to_vec(),
    };
    let tool = justless_shell::filters::unwrap_tool(&refs);
    let (&program, args) = tool.split_first()?;
    let base = justless_core::view_util::program_name(program);
    const PYTEST_DISALLOWED: &[&str] = &[
        "--collect-only",
        "--co",
        "--fixtures",
        "--markers",
        "--junitxml",
        "--pdb",
        "--pdbcls",
        "--trace",
        "--json",
        "--json-report",
        "--watch",
        "-w",
    ];
    let has_flag = |slice: &[&str], blocked: &[&str]| {
        slice.iter().take_while(|&&a| a != "--").any(|&arg| {
            let flag = arg.split_once('=').map_or(arg, |(f, _)| f);
            blocked.contains(&flag)
        })
    };
    if has_flag(args, &["-h", "--help", "-V", "--version"]) {
        return None;
    }
    match base {
        "pytest" | "py.test" => (!has_flag(args, PYTEST_DISALLOWED)).then_some(Runner::Pytest),
        "python" | "python3" | "py" => {
            let ["-m", module, tail @ ..] = args else {
                return None;
            };
            match *module {
                "pytest" => (!has_flag(tail, PYTEST_DISALLOWED)).then_some(Runner::Pytest),
                "unittest" => Some(Runner::Unittest),
                _ => None,
            }
        }
        "go" => {
            let ["test", tail @ ..] = args else {
                return None;
            };
            if has_flag(tail, &["-json", "--json", "-list", "--list"]) {
                return None;
            }
            Some(Runner::GoTest)
        }
        "dotnet" => {
            let ["test", tail @ ..] = args else {
                return None;
            };
            if has_flag(tail, &["--list-tests", "-t", "--json", "--interactive"])
                || tail
                    .iter()
                    .any(|a| a.starts_with("--logger:trx") || a.starts_with("--logger=trx"))
            {
                return None;
            }
            Some(Runner::Dotnet)
        }
        "mvn" | "mvnd" | "mvnw" => {
            if has_flag(args, &["--json"]) {
                return None;
            }
            let runs_test = args.iter().any(|&a| {
                matches!(
                    a,
                    "test" | "verify" | "surefire:test" | "failsafe:integration-test"
                )
            });
            runs_test.then_some(Runner::Maven)
        }
        "gradle" | "gradlew" => {
            if has_flag(args, &["--continuous", "-t", "--dry-run", "-m", "--json"]) {
                return None;
            }
            let runs_test = args
                .iter()
                .any(|&a| a == "test" || a == "check" || a.ends_with(":test"));
            runs_test.then_some(Runner::Gradle)
        }
        "swift" => {
            let ["test", tail @ ..] = args else {
                return None;
            };
            if has_flag(tail, &["list", "--list-tests", "--xunit-output", "--json"]) {
                return None;
            }
            Some(Runner::Swift)
        }
        "ctest" => {
            if has_flag(args, &["-N", "--show-only", "--output-junit", "--json"]) {
                return None;
            }
            Some(Runner::Ctest)
        }
        "mix" => {
            let ["test", tail @ ..] = args else {
                return None;
            };
            if has_flag(tail, &["--formatter", "--watch", "--json"]) {
                return None;
            }
            Some(Runner::Mix)
        }
        "deno" => {
            let ["test", tail @ ..] = args else {
                return None;
            };
            if has_flag(tail, &["--junit-path", "--reporter", "--watch", "--json"]) {
                return None;
            }
            Some(Runner::Deno)
        }
        "dart" | "flutter" => {
            let ["test", tail @ ..] = args else {
                return None;
            };
            if dart_test_excluded(tail) {
                return None;
            }
            Some(Runner::DartTest)
        }
        "bazel" | "bazelisk" => {
            justless_shell::known::is_bazel_test_args(args).then_some(Runner::Bazel)
        }
        "rails" => justless_shell::known::is_rails_test_args(args).then_some(Runner::Minitest),
        "rake" => justless_shell::known::is_rake_test_args(args).then_some(Runner::Minitest),
        "ruby" => justless_shell::known::is_ruby_minitest_args(args).then_some(Runner::Minitest),
        "zig" => justless_shell::known::is_zig_test_args(args).then_some(Runner::Zig),
        "mocha" => justless_shell::known::is_mocha_display_args(args).then_some(Runner::Mocha),
        "yarn" => justless_shell::known::is_yarn_mocha_args(args).then_some(Runner::Mocha),
        _ => None,
    }
}

fn is_dart_display_reporter(val: &str) -> bool {
    val.eq_ignore_ascii_case("compact") || val.eq_ignore_ascii_case("expanded")
}

fn dart_test_excluded(tail: &[&str]) -> bool {
    let mut iter = tail.iter().copied();
    while let Some(arg) = iter.next() {
        if arg == "--" {
            break;
        }
        if matches!(arg, "--machine" | "--start-paused") {
            return true;
        }
        if let Some(val) = arg
            .strip_prefix("--reporter=")
            .or_else(|| arg.strip_prefix("-r="))
        {
            if !is_dart_display_reporter(val) {
                return true;
            }
            continue;
        }
        if matches!(arg, "-r" | "--reporter") {
            let val = iter.next().unwrap_or("");
            if !is_dart_display_reporter(val) {
                return true;
            }
            continue;
        }
        if let Some(val) = arg.strip_prefix("-r")
            && !val.is_empty()
            && !is_dart_display_reporter(val)
        {
            return true;
        }
    }
    false
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FailureItem {
    /// Normalized root-cause grouping key (volatile tokens stripped).
    pub key: String,
    /// Failing test / suite / target name.
    pub test: String,
    /// Concise root-cause / assertion / exception summary (with source location if known).
    pub cause: String,
    /// Originating stream (`"stdout"` or `"stderr"`).
    pub stream: &'static str,
    /// 1-based inclusive start line in `stream`.
    pub start: usize,
    /// 1-based inclusive end line in `stream`.
    pub end: usize,
}

impl FailureItem {
    /// Convert to `summary::Item` for rerun comparison in `summary.rs`.
    pub fn to_summary_item(&self) -> Item {
        let stream = if self.stream == "stderr" {
            Stream::Stderr
        } else {
            Stream::Stdout
        };
        let mut item = Item::new_in_stream(&self.test, &self.cause, self.start, stream);
        item.last = self.end;
        let basis = if !self.key.is_empty() {
            self.key.as_str()
        } else {
            self.cause.as_str()
        };
        item.digest = source_digest(basis.as_bytes());
        item
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompactReport {
    pub text: String,
    pub items: Vec<FailureItem>,
    pub covers_stderr: bool,
}

/// Format raw `stdout` and `stderr` from a recognized polyglot test runner into
/// a compact, zero-semantic-loss report.
///
/// Returns `None` (fail-closed) when:
/// - output does not contain recognized runner structure/totals,
/// - `exit_code` is nonzero and zero failures/errors/races/panics were parsed,
/// - parsed failure counts contradict the runner's own summary totals,
/// - the compact report is not strictly smaller than the raw stream(s) it replaces, or
/// - the report cannot fit within `budget`.
pub fn format(
    runner: Runner,
    stdout: &str,
    stderr: &str,
    exit_code: Option<i32>,
    budget: usize,
) -> Option<CompactReport> {
    let mut scan = Scan::new(runner);
    for (idx, raw) in stdout.lines().enumerate() {
        let clean = strip_ansi_cow(raw);
        scan.observe(&clean, idx + 1, Stream::Stdout);
    }
    for (idx, raw) in stderr.lines().enumerate() {
        let clean = strip_ansi_cow(raw);
        scan.observe(&clean, idx + 1, Stream::Stderr);
    }
    scan.finish(exit_code, stdout.len(), stderr.len(), budget)
}

/// Streaming scanner wrapper for line-by-line integration in `summary.rs`.
pub struct Scan {
    inner: RunnerScan,
}

enum RunnerScan {
    Pytest(PytestScan),
    Unittest(UnittestScan),
    GoTest(GoTestScan),
    Dotnet(DotnetScan),
    Maven(MavenScan),
    Gradle(GradleScan),
    Swift(SwiftScan),
    Ctest(CtestScan),
    Mix(MixScan),
    Deno(DenoScan),
    DartTest(DartTestScan),
    Bazel(Box<BazelScan>),
    Minitest(MinitestScan),
    Zig(ZigScan),
    Mocha(MochaScan),
}

impl Scan {
    pub fn new(runner: Runner) -> Self {
        let inner = match runner {
            Runner::Pytest => RunnerScan::Pytest(PytestScan::default()),
            Runner::Unittest => RunnerScan::Unittest(UnittestScan::default()),
            Runner::GoTest => RunnerScan::GoTest(GoTestScan::default()),
            Runner::Dotnet => RunnerScan::Dotnet(DotnetScan::default()),
            Runner::Maven => RunnerScan::Maven(MavenScan::default()),
            Runner::Gradle => RunnerScan::Gradle(GradleScan::default()),
            Runner::Swift => RunnerScan::Swift(SwiftScan::default()),
            Runner::Ctest => RunnerScan::Ctest(CtestScan::default()),
            Runner::Mix => RunnerScan::Mix(MixScan::default()),
            Runner::Deno => RunnerScan::Deno(DenoScan::default()),
            Runner::DartTest => RunnerScan::DartTest(DartTestScan::default()),
            Runner::Bazel => RunnerScan::Bazel(Box::default()),
            Runner::Minitest => RunnerScan::Minitest(MinitestScan::default()),
            Runner::Zig => RunnerScan::Zig(ZigScan::default()),
            Runner::Mocha => RunnerScan::Mocha(MochaScan::default()),
        };
        Self { inner }
    }

    /// Observe one ANSI-stripped line with its 1-based line number in `stream`.
    pub fn observe(&mut self, line: &str, n: usize, stream: Stream) {
        let line = line.trim_end_matches(['\n', '\r']);
        match &mut self.inner {
            RunnerScan::Pytest(s) => s.observe(line, n, stream),
            RunnerScan::Unittest(s) => s.observe(line, n, stream),
            RunnerScan::GoTest(s) => s.observe(line, n, stream),
            RunnerScan::Dotnet(s) => s.observe(line, n, stream),
            RunnerScan::Maven(s) => s.observe(line, n, stream),
            RunnerScan::Gradle(s) => s.observe(line, n, stream),
            RunnerScan::Swift(s) => s.observe(line, n, stream),
            RunnerScan::Ctest(s) => s.observe(line, n, stream),
            RunnerScan::Mix(s) => s.observe(line, n, stream),
            RunnerScan::Deno(s) => s.observe(line, n, stream),
            RunnerScan::DartTest(s) => s.observe(line, n, stream),
            RunnerScan::Bazel(s) => s.observe(line, n, stream),
            RunnerScan::Minitest(s) => s.observe(line, n, stream),
            RunnerScan::Zig(s) => s.observe(line, n, stream),
            RunnerScan::Mocha(s) => s.observe(line, n, stream),
        }
    }

    fn into_parsed(self) -> Option<ParsedReport> {
        match self.inner {
            RunnerScan::Pytest(s) => s.finish(),
            RunnerScan::Unittest(s) => s.finish(),
            RunnerScan::GoTest(s) => s.finish(),
            RunnerScan::Dotnet(s) => s.finish(),
            RunnerScan::Maven(s) => s.finish(),
            RunnerScan::Gradle(s) => s.finish(),
            RunnerScan::Swift(s) => s.finish(),
            RunnerScan::Ctest(s) => s.finish(),
            RunnerScan::Mix(s) => s.finish(),
            RunnerScan::Deno(s) => s.finish(),
            RunnerScan::DartTest(s) => s.finish(),
            RunnerScan::Bazel(s) => s.finish(),
            RunnerScan::Minitest(s) => s.finish(),
            RunnerScan::Zig(s) => s.finish(),
            RunnerScan::Mocha(s) => s.finish(),
        }
    }

    pub fn finish(
        self,
        exit_code: Option<i32>,
        stdout_bytes: usize,
        stderr_bytes: usize,
        budget: usize,
    ) -> Option<CompactReport> {
        let parsed = self.into_parsed()?;
        finalize_report(parsed, exit_code, stdout_bytes, stderr_bytes, budget)
    }

    /// Finalize into `(items, outcomes)` for `summary::Parser`, enforcing the
    /// same fail-closed structural and count-contradiction checks as `finish`.
    pub fn finish_summary(self) -> Option<(Vec<Item>, Vec<String>)> {
        let mut parsed = self.into_parsed()?;
        if parsed.overflowed {
            return None;
        }
        for f in &mut parsed.failures {
            f.finalize();
        }
        if parsed.reported_failed && parsed.failures.is_empty() {
            return None;
        }
        if parsed.min_expected_failures > 0 && parsed.failures.len() < parsed.min_expected_failures
        {
            return None;
        }
        if parsed.reported_clean && !parsed.failures.is_empty() {
            return None;
        }
        let items = parsed
            .failures
            .iter()
            .map(|f| f.to_failure_item().to_summary_item())
            .collect();
        let mut outcomes = Vec::new();
        for p in parsed.passed {
            outcomes.push(format!(
                "{} {}",
                p.label,
                StreamRangeTag(p.stream.name(), p.first, p.last)
            ));
        }
        outcomes.extend(parsed.totals);
        Some((items, outcomes))
    }
}

// ---------------------------------------------------------------------------
// Internal Shared Types & Helpers
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct RawFailure {
    test: String,
    location: Option<String>,
    error: String,
    excerpt: Vec<String>,
    stream: Stream,
    start: usize,
    end: usize,
    /// Optional explicit root-cause key override; computed on finalize if empty.
    key: String,
    /// Whether this failure came from a detailed block (higher priority than summary-only fallback).
    detailed: bool,
}

impl RawFailure {
    fn new(test: String, stream: Stream, line: usize) -> Self {
        Self {
            test: short(&test, 260),
            location: None,
            error: String::new(),
            excerpt: Vec::new(),
            stream,
            start: line,
            end: line,
            key: String::new(),
            detailed: true,
        }
    }

    fn cause_text(&self) -> String {
        let mut parts: Vec<&str> = Vec::new();
        if !self.error.is_empty() {
            parts.push(&self.error);
        }
        if let Some(loc) = &self.location
            && !loc.is_empty()
            && !self.error.contains(loc.as_str())
            && !self.test.contains(loc.as_str())
        {
            parts.push(loc.as_str());
        }
        if parts.is_empty()
            && let Some(first_ex) = self.excerpt.first()
        {
            parts.push(first_ex.as_str());
        }
        short(&parts.join(" · "), 360)
    }

    fn finalize(&mut self) {
        if self.end < self.start {
            self.end = self.start;
        }
        if !self.key.is_empty() {
            return;
        }
        let norm_err = normalize_root_cause(&self.error);
        let mut key_parts = Vec::new();
        if !norm_err.is_empty() {
            key_parts.push(norm_err);
        }
        for line in self.excerpt.iter().take(2) {
            if is_assertion_excerpt(line) {
                let norm = normalize_root_cause(line);
                if !norm.is_empty() && !key_parts.contains(&norm) {
                    key_parts.push(norm);
                }
            }
        }
        if let Some(loc) = &self.location
            && !loc.is_empty()
        {
            let norm_loc = normalize_root_cause(loc);
            if !key_parts.iter().any(|p| p.contains(&norm_loc)) {
                key_parts.push(norm_loc);
            }
        }
        if key_parts.is_empty() {
            // Never merge causeless failures into one group.
            self.key = format!("test:{}", self.test);
        } else {
            self.key = key_parts.join(" | ");
        }
    }

    fn to_failure_item(&self) -> FailureItem {
        FailureItem {
            key: self.key.clone(),
            test: self.test.clone(),
            cause: self.cause_text(),
            stream: self.stream.name(),
            start: self.start,
            end: self.end,
        }
    }
}

#[derive(Default)]
struct Other(OtherLines);

impl Other {
    fn observe(&mut self, line: &str, n: usize) {
        let trimmed = line.trim();
        let diag = justless_shell::filters::diagnostic(trimmed)
            || trimmed.contains("Error:")
            || trimmed.contains("Exception:")
            || trimmed.contains("WARNING:")
            || trimmed.contains("FATAL");
        self.0.record(line, n, diag, KEPT_DIAGNOSTICS);
    }

    fn all_shown(&self) -> bool {
        self.0.all_shown()
    }

    fn push_notes(&self, stream: Stream, notes: &mut Vec<String>, compact: bool) {
        self.0.push_notes(stream, notes, compact, false);
    }
}

struct PassedSummary {
    label: String,
    stream: Stream,
    first: usize,
    last: usize,
}

fn passed_summaries(passed: &[LineRange; 2], prefix: &str, suffix: &str) -> Vec<PassedSummary> {
    let mut out = Vec::new();
    for stream in Stream::BOTH {
        let r = &passed[stream as usize];
        if r.count > 0 {
            out.push(PassedSummary {
                label: format!("{prefix}{} {suffix}", r.count),
                stream,
                first: r.first,
                last: r.last,
            });
        }
    }
    out
}

struct ParsedReport {
    failures: Vec<RawFailure>,
    passed: Vec<PassedSummary>,
    totals: Vec<String>,
    notes: Vec<String>,
    compact_notes: Vec<String>,
    covers_stderr: bool,
    /// True if runner's own totals indicate failure (used for fail-closed checks).
    reported_failed: bool,
    /// Exact minimum number of failures expected when the runner reports a concrete count.
    min_expected_failures: usize,
    /// True if runner's own totals explicitly indicate zero failures (e.g. `OK`, `0 failed`).
    reported_clean: bool,
    /// True if internal failure cap overflowed (forces fail-closed).
    overflowed: bool,
}

impl ParsedReport {
    fn build(
        failures: Vec<RawFailure>,
        passed: Vec<PassedSummary>,
        totals: Vec<String>,
        other: &[Other; 2],
        has_test_stderr: bool,
        outcome: (bool, usize, bool, bool),
    ) -> Self {
        let (notes, compact_notes, covers_stderr) = build_notes(other, has_test_stderr);
        let (reported_failed, min_expected_failures, reported_clean, overflowed) = outcome;
        Self {
            failures,
            passed,
            totals,
            notes,
            compact_notes,
            covers_stderr,
            reported_failed,
            min_expected_failures,
            reported_clean,
            overflowed,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RenderLevel {
    Full,
    Compact,
    Headlines,
}

fn finalize_report(
    mut parsed: ParsedReport,
    exit_code: Option<i32>,
    stdout_bytes: usize,
    stderr_bytes: usize,
    budget: usize,
) -> Option<CompactReport> {
    if parsed.overflowed {
        return None;
    }
    for f in &mut parsed.failures {
        f.finalize();
    }

    // Fail-closed contract checks:
    // 1. Nonzero exit code with zero parsed failures/errors/races/panics -> never hide crash.
    let nonzero_exit = exit_code.is_some_and(|c| c != 0);
    if nonzero_exit && parsed.failures.is_empty() {
        return None;
    }
    // 2. Reported failure totals contradict parsed failures.
    if parsed.reported_failed && parsed.failures.is_empty() {
        return None;
    }
    if parsed.min_expected_failures > 0 && parsed.failures.len() < parsed.min_expected_failures {
        return None;
    }
    // 3. Reported clean/zero failures yet we parsed failures (contradiction).
    if parsed.reported_clean && !parsed.failures.is_empty() {
        return None;
    }

    let raw_replaced = if parsed.covers_stderr {
        stdout_bytes + stderr_bytes
    } else {
        stdout_bytes
    };
    if raw_replaced == 0 {
        return None;
    }

    let items: Vec<FailureItem> = parsed
        .failures
        .iter()
        .map(RawFailure::to_failure_item)
        .collect();

    // Progressive rendering to honor `budget` without losing semantics.
    for level in [
        RenderLevel::Full,
        RenderLevel::Compact,
        RenderLevel::Headlines,
    ] {
        let text = render_report(&parsed, level);
        if text.is_empty() {
            return None;
        }
        if text.len() <= budget && text.len() < raw_replaced {
            return Some(CompactReport {
                text,
                items,
                covers_stderr: parsed.covers_stderr,
            });
        }
    }

    None
}

fn render_report(parsed: &ParsedReport, level: RenderLevel) -> String {
    let mut out = String::with_capacity(
        parsed.failures.len() * 96 + parsed.totals.len() * 64 + parsed.notes.len() * 64 + 64,
    );
    if !parsed.failures.is_empty() {
        let _ = writeln!(out, "{} reported failing test(s)", parsed.failures.len());
        let groups = group_raw_failures(&parsed.failures);
        for group in groups {
            render_group(&mut out, &group, level);
        }
    }
    for passed in &parsed.passed {
        let _ = writeln!(
            out,
            "{} {}",
            passed.label,
            StreamRangeTag(passed.stream.name(), passed.first, passed.last)
        );
    }
    for total in &parsed.totals {
        out.push_str(total);
        out.push('\n');
    }
    let notes = match level {
        RenderLevel::Full => &parsed.notes,
        RenderLevel::Compact | RenderLevel::Headlines => &parsed.compact_notes,
    };
    for note in notes {
        out.push_str(note);
        out.push('\n');
    }
    out
}

fn group_raw_failures(failures: &[RawFailure]) -> Vec<Vec<&RawFailure>> {
    let mut groups: Vec<Vec<&RawFailure>> = Vec::with_capacity(failures.len().min(64));
    let mut by_key: HashMap<&str, usize> = HashMap::with_capacity(failures.len().min(64));
    for f in failures {
        if !f.key.is_empty() && !f.key.starts_with("test:") {
            if let Some(&idx) = by_key.get(f.key.as_str()) {
                groups[idx].push(f);
                continue;
            }
            let idx = groups.len();
            by_key.insert(f.key.as_str(), idx);
            groups.push(vec![f]);
        } else {
            groups.push(vec![f]);
        }
    }
    groups
}

fn render_group(out: &mut String, group: &[&RawFailure], level: RenderLevel) {
    if group.len() == 1 {
        let f = group[0];
        let cause = f.cause_text();
        let tag = StreamRangeTag(f.stream.name(), f.start, f.end);
        if cause.is_empty() {
            let _ = writeln!(out, "1 test(s): {} {tag}", f.test);
        } else {
            let shown_cause = if level == RenderLevel::Headlines {
                short(&cause, 140)
            } else {
                cause
            };
            let _ = writeln!(out, "1 test(s): {} · {shown_cause} {tag}", f.test);
        }
        if level == RenderLevel::Full {
            for ex in f.excerpt.iter().take(MAX_EXCERPT) {
                if !f.error.contains(ex.as_str()) {
                    let _ = writeln!(out, "  {ex}");
                }
            }
        }
        return;
    }

    let head = group[0];
    let cause = head.cause_text();
    let shown_cause = if level == RenderLevel::Headlines {
        short(&cause, 140)
    } else {
        cause
    };

    // Check if all tests in this group belong to a single parametrized family.
    let shared_stem = shared_parametrized_stem(group);
    let same_stream = group.iter().all(|f| f.stream == head.stream);
    let min_start = group.iter().map(|f| f.start).min().unwrap_or(head.start);
    let max_end = group.iter().map(|f| f.end).max().unwrap_or(head.end);
    let (span_start, span_end) = if same_stream {
        (min_start, max_end)
    } else {
        (head.start, head.end)
    };

    if let Some(stem) = shared_stem {
        let tag = StreamRangeTag(head.stream.name(), span_start, span_end);
        if shown_cause.is_empty() {
            let _ = writeln!(out, "{} test(s): {stem} {tag}", group.len());
        } else {
            let _ = writeln!(out, "{} test(s): {stem} {shown_cause} {tag}", group.len());
        }
        if level == RenderLevel::Full {
            for ex in head.excerpt.iter().take(3) {
                if !head.error.contains(ex.as_str()) {
                    let _ = writeln!(out, "  {ex}");
                }
            }
            if group.len() <= 4 {
                for f in group {
                    let _ = writeln!(
                        out,
                        "  {} {}",
                        f.test,
                        StreamRangeTag(f.stream.name(), f.start, f.end)
                    );
                }
            } else {
                let first = group[0];
                let last = group[group.len() - 1];
                let _ = writeln!(
                    out,
                    "  {} {} … {} {} (+{} more)",
                    first.test,
                    StreamRangeTag(first.stream.name(), first.start, first.end),
                    last.test,
                    StreamRangeTag(last.stream.name(), last.start, last.end),
                    group.len() - 2
                );
            }
        }
        return;
    }

    // Non-parametrized root-cause group.
    if level == RenderLevel::Headlines {
        let _ = writeln!(
            out,
            "{} test(s): {} (+{} more) · {shown_cause} {}",
            group.len(),
            head.test,
            group.len() - 1,
            StreamRangeTag(head.stream.name(), span_start, span_end)
        );
        return;
    }

    if shown_cause.is_empty() {
        let _ = writeln!(out, "{} test(s): {}", group.len(), head.test);
    } else {
        let _ = writeln!(out, "{} test(s): {shown_cause}", group.len());
    }
    if level == RenderLevel::Full {
        for ex in head.excerpt.iter().take(3) {
            if !head.error.contains(ex.as_str()) {
                let _ = writeln!(out, "  {ex}");
            }
        }
    }

    let max_members = if level == RenderLevel::Full { 8 } else { 2 };
    if group.len() <= max_members {
        for f in group {
            let _ = writeln!(
                out,
                "  {} {}",
                f.test,
                StreamRangeTag(f.stream.name(), f.start, f.end)
            );
        }
    } else {
        let show_front = max_members.saturating_sub(1).max(1);
        for f in &group[..show_front] {
            let _ = writeln!(
                out,
                "  {} {}",
                f.test,
                StreamRangeTag(f.stream.name(), f.start, f.end)
            );
        }
        let omitted = group.len() - show_front - 1;
        let last = group[group.len() - 1];
        let _ = writeln!(
            out,
            "  … +{omitted} more, last: {} {}",
            last.test,
            StreamRangeTag(last.stream.name(), last.start, last.end)
        );
    }
}

fn shared_parametrized_stem(group: &[&RawFailure]) -> Option<String> {
    let first_stem = parametrized_stem(&group[0].test)?;
    if group
        .iter()
        .skip(1)
        .all(|f| parametrized_stem(&f.test).as_deref() == Some(first_stem.as_str()))
    {
        Some(first_stem)
    } else {
        None
    }
}

/// Normalize parametrized test names:
/// - `tests/test_a.py::test_parse[case_1]` -> `Some("tests/test_a.py::test_parse[...]")`
/// - `OrderTest > parse(String)[1]` -> `Some("OrderTest > parse(String)[...]")`
/// - `Ns.Cls.Method(x: 1, y: 2)` -> `Some("Ns.Cls.Method(...)")`
fn parametrized_stem(name: &str) -> Option<String> {
    if let Some(open) = name.rfind('[')
        && name.ends_with(']')
        && open + 1 < name.len() - 1
    {
        return Some(format!("{}[...]", &name[..open]));
    }
    if let Some(open) = name.rfind('(')
        && name.ends_with(')')
        && open + 1 < name.len() - 1
    {
        let inside = &name[open + 1..name.len() - 1];
        // Avoid treating Python unittest `(pkg.Class)` module suffixes as parameters.
        let before = &name[..open];
        if !before.ends_with(' ') && !inside.is_empty() {
            return Some(format!("{before}(...)"));
        }
    }
    None
}

fn normalize_root_cause(text: &str) -> String {
    if text.trim().is_empty() {
        return String::new();
    }
    let mut s = Cow::Borrowed(text);
    let has_digit = text.bytes().any(|b| b.is_ascii_digit());
    if has_digit
        && s.contains('-')
        && s.contains(':')
        && let Cow::Owned(replaced) = VOLATILE_TS.replace_all(&s, "<ts>")
    {
        s = Cow::Owned(replaced);
    }
    if (s.contains("/tmp/")
        || s.contains("/var/folders/")
        || s.contains("\\AppData\\Local\\Temp\\"))
        && let Cow::Owned(replaced) = EPHEMERAL_PATH.replace_all(&s, "<tmp>")
    {
        s = Cow::Owned(replaced);
    }
    if s.len() >= 36
        && s.contains('-')
        && let Cow::Owned(replaced) = VOLATILE_UUID.replace_all(&s, "<uuid>")
    {
        s = Cow::Owned(replaced);
    }
    if (s.contains("+0x") || s.contains("+0X"))
        && let Cow::Owned(replaced) = VOLATILE_OFFSET.replace_all(&s, "+<off>")
    {
        s = Cow::Owned(replaced);
    }
    if (s.contains("0x") || s.contains("0X"))
        && let Cow::Owned(replaced) = VOLATILE_HEX.replace_all(&s, "0x<addr>")
    {
        s = Cow::Owned(replaced);
    }
    if has_digit
        && s.contains("goroutine ")
        && let Cow::Owned(replaced) = VOLATILE_GOROUTINE.replace_all(&s, "goroutine <id>")
    {
        s = Cow::Owned(replaced);
    }
    if has_digit && let Cow::Owned(replaced) = VOLATILE_TIME.replace_all(&s, "<time>") {
        s = Cow::Owned(replaced);
    }
    let mut out = String::with_capacity(s.len());
    for (i, word) in s.split_whitespace().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

fn is_assertion_excerpt(line: &str) -> bool {
    let t = line.trim();
    t.starts_with("Expected:")
        || t.starts_with("Actual:")
        || t.starts_with("Which:")
        || t.starts_with("Differ at offset ")
        || t.starts_with("Received:")
        || t.starts_with("assert ")
        || t.starts_with("left:")
        || t.starts_with("right:")
        || t.starts_with("code:")
        || t.starts_with("Caused by:")
        || (t.starts_with('-') && t.len() > 1 && !t.starts_with("---"))
        || (t.starts_with('+') && t.len() > 1 && !t.starts_with("+++"))
}

fn build_notes(other: &[Other; 2], has_test_stderr: bool) -> (Vec<String>, Vec<String>, bool) {
    let covers_stderr = has_test_stderr || other[Stream::Stderr as usize].all_shown();
    let mut full_notes = Vec::new();
    let mut compact_notes = Vec::new();
    for stream in Stream::BOTH {
        if stream == Stream::Stderr && !covers_stderr {
            continue;
        }
        other[stream as usize].push_notes(stream, &mut full_notes, false);
        other[stream as usize].push_notes(stream, &mut compact_notes, true);
    }
    (full_notes, compact_notes, covers_stderr)
}

fn push_failure_bounded(
    failures: &mut Vec<RawFailure>,
    overflowed: &mut bool,
    item: RawFailure,
) -> Option<usize> {
    if failures.len() >= FAILURE_LIMIT {
        *overflowed = true;
        return None;
    }
    let idx = failures.len();
    failures.push(item);
    Some(idx)
}

fn record_python_file_frame(
    trimmed: &str,
    line: &str,
    f: &mut RawFailure,
    has_in_repo_loc: &mut bool,
) -> bool {
    if trimmed.starts_with("File \"")
        && let Some(cap) = PYTEST_FILE_LINE.captures(line)
    {
        let path = &cap[1];
        let loc = format!("{path}:{}", &cap[2]);
        let in_repo = !is_python_stdlib_or_venv(path);
        if in_repo || !*has_in_repo_loc {
            f.location = Some(loc);
            if in_repo {
                *has_in_repo_loc = true;
            }
        }
        return true;
    }
    false
}

fn is_python_stdlib_or_venv(path: &str) -> bool {
    path.contains("site-packages/")
        || path.contains("site-packages\\")
        || path.contains("dist-packages/")
        || path.contains("/_pytest/")
        || path.contains("\\_pytest\\")
        || path.contains("/pluggy/")
        || path.contains("/unittest/")
        || path.starts_with("/usr/lib/python")
        || path.starts_with("<")
}

fn is_dotnet_framework_frame(trimmed: &str) -> bool {
    let rest = trimmed.strip_prefix("at ").unwrap_or(trimmed);
    rest.starts_with("System.")
        || rest.starts_with("Microsoft.")
        || rest.starts_with("Xunit.")
        || rest.starts_with("NUnit.")
        || rest.starts_with("MSTest.")
        || rest.starts_with("InvokeStub_")
}

fn is_java_framework_frame(symbol: &str) -> bool {
    symbol.starts_with("java.")
        || symbol.starts_with("javax.")
        || symbol.starts_with("jdk.")
        || symbol.starts_with("sun.")
        || symbol.starts_with("org.junit.")
        || symbol.starts_with("org.opentest4j.")
        || symbol.starts_with("org.apache.maven.surefire.")
        || symbol.starts_with("org.gradle.")
        || symbol.starts_with("worker.org.gradle.")
}

fn is_deno_external_path(path: &str) -> bool {
    path.starts_with("https://")
        || path.starts_with("http://")
        || path.starts_with("jsr:")
        || path.starts_with("ext:")
        || path.starts_with("node:")
        || path.contains("/node_modules/")
}

// ---------------------------------------------------------------------------
// 1. Pytest Scanner
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum PytestSection {
    #[default]
    Progress,
    Errors,
    Failures,
    Warnings,
    ShortSummary,
    Durations,
    Passes,
}

struct PytestOpen {
    index: usize,
    stream: Stream,
    in_captured: bool,
    has_in_repo_loc: bool,
}

#[derive(Default)]
struct PytestScan {
    section: PytestSection,
    last_stream: Option<Stream>,
    failures: Vec<RawFailure>,
    /// Parallel to `failures`: true when the failure originated from `ERRORS` / `ERROR`.
    is_error_block: Vec<bool>,
    /// Fixture error phase (`"ERROR at setup"` / `"ERROR at teardown"`) indexed by failure idx.
    error_phase: HashMap<usize, &'static str>,
    /// Full node IDs observed in verbose progress (`FAILED` / `ERROR`), used when
    /// short summary is absent (`-rN`) or tracebacks are disabled (`--tb=no`).
    verbose_failed: Vec<(bool, String, Stream, usize)>,
    open: Option<PytestOpen>,
    saw_marker: bool,
    saw_summary: bool,
    reported_failed: usize,
    reported_errors: usize,
    has_test_stderr: bool,
    passed: [LineRange; 2],
    totals: Vec<String>,
    other: [Other; 2],
    overflowed: bool,
    /// Failures read from `--tb=line` crash lines, which name a location rather
    /// than a test, that no short-summary line has named yet: failures, then
    /// errors, each in the order pytest printed them.
    crash_lines: [Vec<usize>; 2],
    /// Failures a short-summary line has already named, which no other may claim.
    named: HashSet<usize>,
}

impl PytestScan {
    fn push_failure(&mut self, f: RawFailure, is_error: bool) -> Option<usize> {
        let idx = push_failure_bounded(&mut self.failures, &mut self.overflowed, f)?;
        self.is_error_block.push(is_error);
        Some(idx)
    }
    fn observe(&mut self, line: &str, n: usize, stream: Stream) {
        let trimmed = line.trim();
        let idx = stream as usize;
        if trimmed.is_empty() {
            return;
        }
        if self.last_stream.is_some_and(|prev| prev != stream) {
            self.section = PytestSection::Progress;
            self.open = None;
        }
        self.last_stream = Some(stream);
        if self.open.as_ref().is_some_and(|o| o.stream != stream) {
            self.open = None;
        }

        // Section banners: `=== ... ===`
        if let Some(banner) = strip_pytest_banner(trimmed, '=') {
            self.open = None;
            if stream == Stream::Stderr {
                self.has_test_stderr = true;
            }
            if banner == "test session starts" {
                self.saw_marker = true;
                self.section = PytestSection::Progress;
                return;
            }
            if banner == "ERRORS" {
                self.saw_marker = true;
                self.section = PytestSection::Errors;
                return;
            }
            if banner == "FAILURES" {
                self.saw_marker = true;
                self.section = PytestSection::Failures;
                return;
            }
            if banner == "warnings summary" {
                self.saw_marker = true;
                self.section = PytestSection::Warnings;
                return;
            }
            // `-rA` and `-rx` show the output of passing and xfail tests.
            if matches!(banner, "PASSES" | "XPASSES" | "XFAILURES") {
                self.saw_marker = true;
                self.section = PytestSection::Passes;
                return;
            }
            if banner == "short test summary info" {
                self.saw_marker = true;
                self.section = PytestSection::ShortSummary;
                return;
            }
            if banner.starts_with("slowest ") && banner.contains("duration") {
                self.saw_marker = true;
                self.section = PytestSection::Durations;
                return;
            }
            if is_pytest_final_summary(banner) {
                self.record_final_summary(banner);
                return;
            }
        }

        // Unframed final summary line (e.g. `pytest -q` omits `===` padding).
        if is_pytest_final_summary(trimmed)
            && (self.saw_marker || self.passed[idx].count > 0 || !self.failures.is_empty())
        {
            self.open = None;
            if stream == Stream::Stderr {
                self.has_test_stderr = true;
            }
            self.record_final_summary(trimmed);
            return;
        }

        match self.section {
            PytestSection::Progress => self.observe_progress(line, trimmed, n, stream),
            PytestSection::Errors | PytestSection::Failures => {
                self.observe_failure_section(line, trimmed, n, stream)
            }
            PytestSection::ShortSummary => self.observe_short_summary(trimmed, n, stream),
            PytestSection::Warnings | PytestSection::Durations => {}
            PytestSection::Passes => self.other[stream as usize].observe(line, n),
        }
    }

    fn record_final_summary(&mut self, summary: &str) {
        self.section = PytestSection::Progress;
        self.saw_marker = true;
        self.saw_summary = true;
        for cap in PYTEST_SUMMARY_COUNT.captures_iter(summary) {
            let count = cap[1].parse::<usize>().unwrap_or(0);
            match &cap[2] {
                "failed" => self.reported_failed += count,
                "error" | "errors" => self.reported_errors += count,
                _ => {}
            }
        }
        self.totals.push(short(summary, 220));
    }

    fn observe_progress(&mut self, line: &str, trimmed: &str, n: usize, stream: Stream) {
        let idx = stream as usize;
        if trimmed.starts_with("platform ")
            || trimmed.starts_with("cachedir:")
            || trimmed.starts_with("rootdir:")
            || trimmed.starts_with("configfile:")
            || trimmed.starts_with("plugins:")
            || trimmed.starts_with("collecting ")
            || trimmed.starts_with("collected ")
            || trimmed.starts_with("django:")
            || trimmed.starts_with("created: ")
            || trimmed.starts_with("scheduling tests via ")
            || trimmed == "bringing up nodes..."
            || is_pytest_xdist_header(trimmed)
        {
            self.saw_marker = true;
            return;
        }
        if let Some(outcome) = parse_pytest_verbose_line(trimmed) {
            self.saw_marker = true;
            match outcome {
                PytestVerboseOutcome::Passed => self.passed[idx].add(n),
                PytestVerboseOutcome::Failed { nodeid, is_error } => {
                    if self.verbose_failed.len() < FAILURE_LIMIT {
                        self.verbose_failed
                            .push((is_error, nodeid.to_owned(), stream, n));
                    }
                }
            }
            return;
        }
        if is_pytest_dot_progress(trimmed) {
            self.saw_marker = true;
            self.passed[idx].add(n);
            return;
        }
        // `--tb=line` can emit `file.py:42: AssertionError: ...` directly.
        if self.saw_marker
            && let Some(cap) = PYTEST_LOC_ERR.captures(trimmed)
            && is_python_exception_or_assert(&cap[3])
        {
            let loc = format!("{}:{}", &cap[1], &cap[2]);
            let mut f = RawFailure::new(loc.clone(), stream, n);
            f.location = Some(loc);
            f.error = short(cap[3].trim(), 220);
            if let Some(index) = self.push_failure(f, false) {
                self.crash_lines[0].push(index);
            }
            return;
        }
        self.other[idx].observe(line, n);
    }

    fn observe_failure_section(&mut self, line: &str, trimmed: &str, n: usize, stream: Stream) {
        let is_errors = self.section == PytestSection::Errors;
        // Sub-header: `___________________ test_foo ___________________`
        if let Some(title) = strip_pytest_banner(trimmed, '_') {
            self.open = None;
            let phase = if title.starts_with("ERROR at setup of ") {
                Some("ERROR at setup")
            } else if title.starts_with("ERROR at teardown of ") {
                Some("ERROR at teardown")
            } else {
                None
            };
            let f = RawFailure::new(title.to_owned(), stream, n);
            if let Some(index) = self.push_failure(f, is_errors) {
                if let Some(phase) = phase {
                    self.error_phase.insert(index, phase);
                }
                self.open = Some(PytestOpen {
                    index,
                    stream,
                    in_captured: false,
                    has_in_repo_loc: false,
                });
            }
            return;
        }

        // Captured output divider inside a failure block.
        if let Some(banner) = strip_pytest_banner(trimmed, '-')
            && banner.starts_with("Captured ")
        {
            if let Some(open) = self.open.as_mut() {
                open.in_captured = true;
                self.failures[open.index].end = n;
            }
            return;
        }

        // `--tb=line` entries directly inside FAILURES/ERRORS without `___` headers.
        if self.open.is_none()
            && let Some(cap) = PYTEST_LOC_ERR.captures(trimmed)
        {
            let loc = format!("{}:{}", &cap[1], &cap[2]);
            let mut f = RawFailure::new(loc.clone(), stream, n);
            f.location = Some(loc);
            f.error = short(cap[3].trim(), 220);
            if let Some(index) = self.push_failure(f, is_errors) {
                let kind = usize::from(is_errors);
                self.crash_lines[kind].push(index);
            }
            return;
        }

        if let Some(open) = self.open.as_mut() {
            let f = &mut self.failures[open.index];
            f.end = n;
            if open.in_captured {
                return;
            }
            // Pytest `E   ...` root-cause lines.
            if let Some(rest) = line
                .strip_prefix("E ")
                .or_else(|| line.strip_prefix("E\t"))
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if f.error.is_empty()
                    || (f.error.starts_with("assert ") && is_python_exception_name(rest))
                {
                    if !f.error.is_empty() && f.excerpt.len() < MAX_EXCERPT {
                        let prev = std::mem::replace(&mut f.error, short(rest, 220));
                        f.excerpt.push(prev);
                    } else {
                        f.error = short(rest, 220);
                    }
                } else if f.excerpt.len() < MAX_EXCERPT {
                    f.excerpt.push(short(rest, 200));
                }
                return;
            }
            // Missing-fixture header: `file /repo/tests/test_orders.py, line 15`
            if trimmed.starts_with("file ")
                && let Some(cap) = PYTEST_FIXTURE_FILE_LINE.captures(trimmed)
            {
                let path = &cap[1];
                let loc = format!("{path}:{}", &cap[2]);
                let in_repo = !is_python_stdlib_or_venv(path);
                if in_repo || !open.has_in_repo_loc {
                    f.location = Some(loc);
                    if in_repo {
                        open.has_in_repo_loc = true;
                    }
                }
                return;
            }
            // Pytest bottom location line: `tests/test_a.py:42: AssertionError` or `in fn`
            if trimmed.contains(".py:")
                && let Some(cap) = PYTEST_LOC_ERR.captures(trimmed)
            {
                let path = &cap[1];
                let loc = format!("{path}:{}", &cap[2]);
                let detail = cap[3].trim();
                let in_repo = !is_python_stdlib_or_venv(path);
                // In pytest tracebacks, later in-repo frames are closer to the actual throw site.
                if in_repo || !open.has_in_repo_loc {
                    f.location = Some(loc);
                    if in_repo {
                        open.has_in_repo_loc = true;
                    }
                }
                if !detail.starts_with("in ")
                    && (f.error.is_empty()
                        || (f.error.starts_with("assert ") && detail.contains(':')))
                {
                    f.error = short(detail, 220);
                }
                return;
            }
            // Bare location line at bottom of fixture-not-found block: `/repo/tests/test_orders.py:15`
            if trimmed.contains(".py:")
                && let Some(cap) = PYTEST_BARE_LOC.captures(trimmed)
            {
                let path = &cap[1];
                let loc = format!("{path}:{}", &cap[2]);
                let in_repo = !is_python_stdlib_or_venv(path);
                if in_repo || !open.has_in_repo_loc {
                    f.location = Some(loc);
                    if in_repo {
                        open.has_in_repo_loc = true;
                    }
                }
                return;
            }
            // Standard Python `File "path", line N, in fn` frame (`--tb=native`).
            if record_python_file_frame(trimmed, line, f, &mut open.has_in_repo_loc) {
                return;
            }
            // Bare exception line (`--tb=native` or collection `ImportError while importing...`).
            if f.error.is_empty() && !line.starts_with(' ') && is_python_exception_name(trimmed) {
                f.error = short(trimmed, 220);
            }
            return;
        }

        self.other[stream as usize].observe(line, n);
    }

    fn observe_short_summary(&mut self, trimmed: &str, n: usize, stream: Stream) {
        let Some((is_error, rest)) = trimmed
            .strip_prefix("FAILED ")
            .map(|r| (false, r))
            .or_else(|| trimmed.strip_prefix("ERROR ").map(|r| (true, r)))
        else {
            return;
        };
        let (nodeid, msg) = rest
            .split_once(" - ")
            .map_or((rest.trim(), ""), |(a, b)| (a.trim(), b.trim()));
        if nodeid.is_empty() {
            return;
        }
        // Reconcile against an existing FAILURES/ERRORS block so we get the full nodeid
        // without double-counting. A test that fails and then errors in teardown
        // has a line of each kind, and each names its own block.
        if let Some((index, existing)) = self.failures.iter_mut().enumerate().find(|(index, f)| {
            f.detailed
                && !self.named.contains(index)
                && self.is_error_block.get(*index).copied() == Some(is_error)
                && pytest_nodeid_matches_header(nodeid, &f.test, is_error)
        }) {
            self.named.insert(index);
            existing.test = short(nodeid, 260);
            if existing.error.is_empty() && !msg.is_empty() {
                existing.error = short(msg, 220);
            }
            return;
        }
        // `--tb=line` crash lines name no test. pytest prints them in the same
        // order as the short summary, so this test's is the first unnamed one with
        // the same message, which a long summary line ends early with `...`.
        let kind = usize::from(is_error);
        if let Some(position) = self.crash_lines[kind]
            .iter()
            .position(|&index| same_first_line(msg, &self.failures[index].error))
        {
            let index = self.crash_lines[kind].remove(position);
            self.named.insert(index);
            let crash = &mut self.failures[index];
            crash.test = short(nodeid, 260);
            if crash.error.is_empty() && !msg.is_empty() {
                crash.error = short(msg, 220);
            }
            return;
        }
        // Fallback when `--tb=no` or block was absent.
        let mut f = RawFailure::new(nodeid.to_owned(), stream, n);
        f.detailed = false;
        if !msg.is_empty() {
            f.error = short(msg, 220);
        }
        self.push_failure(f, is_error);
    }

    fn finish(mut self) -> Option<ParsedReport> {
        if !self.saw_summary {
            return None;
        }
        // When `-rN` omits `short test summary info`, recover exact full node IDs
        // for detailed failure/error blocks from verbose progress lines.
        let mut used_verbose = vec![false; self.verbose_failed.len()];
        for (index, f) in self.failures.iter_mut().enumerate() {
            if f.detailed && !self.named.contains(&index) {
                let is_err = self.is_error_block.get(index).copied().unwrap_or(false);
                if let Some((v_idx, (_, nodeid, _, _))) = self
                    .verbose_failed
                    .iter()
                    .enumerate()
                    .find(|(v_idx, (v_err, nodeid, _, _))| {
                        !used_verbose[*v_idx]
                            && *v_err == is_err
                            && pytest_nodeid_matches_header(nodeid, &f.test, is_err)
                    })
                {
                    used_verbose[v_idx] = true;
                    f.test = short(nodeid, 260);
                }
            }
            // Pin fixture setup/teardown phase directly on the error cause so it stays
            // explicit even after the test name is resolved to its exact node ID.
            if let Some(&phase) = self.error_phase.get(&index)
                && !f.error.contains(phase)
            {
                if f.error.is_empty() {
                    f.error = phase.to_owned();
                } else {
                    f.error = short(&format!("{phase}: {}", f.error), 220);
                }
            }
        }
        let expected_bad = self.reported_failed + self.reported_errors;
        // Under `-v --tb=no -rN` (including `pytest -n auto`), progress lines like
        // `[gw0] FAILED ...` / `[gw2] ERROR ...` may be the sole failure records.
        if self.failures.len() < expected_bad {
            let verbose = std::mem::take(&mut self.verbose_failed);
            for (v_idx, (is_err, nodeid, stream, line_no)) in verbose.into_iter().enumerate() {
                if used_verbose[v_idx] {
                    continue;
                }
                let already_present = self.failures.iter().enumerate().any(|(idx, f)| {
                    self.is_error_block.get(idx).copied() == Some(is_err)
                        && pytest_nodeid_matches_header(&nodeid, &f.test, is_err)
                });
                if already_present {
                    continue;
                }
                let mut f = RawFailure::new(nodeid, stream, line_no);
                f.detailed = false;
                f.error = if is_err {
                    "ERROR".to_owned()
                } else {
                    "FAILED".to_owned()
                };
                self.push_failure(f, is_err);
            }
        }
        let passed = passed_summaries(&self.passed, "pytest: ", "progress/pass line(s)");
        Some(ParsedReport::build(
            self.failures,
            passed,
            self.totals,
            &self.other,
            self.has_test_stderr,
            (
                expected_bad > 0,
                expected_bad,
                expected_bad == 0,
                self.overflowed,
            ),
        ))
    }
}

enum PytestVerboseOutcome<'a> {
    Passed,
    Failed { nodeid: &'a str, is_error: bool },
}

fn is_pytest_xdist_worker_tag(tag: &str) -> bool {
    tag.strip_prefix("gw")
        .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
}

fn is_pytest_xdist_header(trimmed: &str) -> bool {
    if (trimmed.starts_with("gw") && (trimmed.contains('[') || trimmed.contains(" ok")))
        || (trimmed.contains(" workers [")
            && trimmed
                .split_whitespace()
                .next()
                .is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit())))
    {
        return true;
    }
    // `[gw0] linux -- Python 3.12.3 /usr/bin/python3`
    if let Some(rest) = trimmed.strip_prefix('[')
        && let Some((tag, after)) = rest.split_once("] ")
        && is_pytest_xdist_worker_tag(tag)
        && after.contains(" -- Python ")
    {
        return true;
    }
    false
}

fn strip_trailing_pytest_pct(s: &str) -> &str {
    let s = s.trim_end();
    if let Some((head, tail)) = s.rsplit_once('[')
        && let Some(pct) = tail.strip_suffix("%]")
        && !pct.trim().is_empty()
        && pct.trim().bytes().all(|b| b.is_ascii_digit())
    {
        return head.trim_end();
    }
    s
}

fn parse_pytest_verbose_line(trimmed: &str) -> Option<PytestVerboseOutcome<'_>> {
    let mut is_xdist = false;
    let mut rest = trimmed;
    if let Some(after_open) = rest.strip_prefix('[')
        && let Some((tag, after)) = after_open.split_once("] ")
        && is_pytest_xdist_worker_tag(tag)
    {
        is_xdist = true;
        rest = after.trim_start();
        // Optional `[ 25%] ` progress prefix right after `[gwN] `.
        if let Some(pct_rest) = rest.strip_prefix('[')
            && let Some((pct, after_pct)) = pct_rest.split_once("] ")
            && pct.trim().ends_with('%')
        {
            rest = after_pct.trim_start();
        }
    }

    // Status-first form used by pytest-xdist:
    // `[gw0] [ 25%] FAILED tests/test_a.py::test_x[case with spaces]`
    // `[gw1] PASSED tests/test_a.py::test_ok`
    // `[gw2] ERROR tests/test_a.py::test_setup`
    if is_xdist {
        for (prefix, outcome) in [
            ("PASSED ", Some(PytestVerboseOutcome::Passed)),
            ("SKIPPED ", Some(PytestVerboseOutcome::Passed)),
            ("XFAIL ", Some(PytestVerboseOutcome::Passed)),
            ("XFAILED ", Some(PytestVerboseOutcome::Passed)),
            ("XPASS ", Some(PytestVerboseOutcome::Passed)),
            ("XPASSED ", Some(PytestVerboseOutcome::Passed)),
            ("RERUN ", Some(PytestVerboseOutcome::Passed)),
        ] {
            if let Some(after) = rest.strip_prefix(prefix) {
                let node = strip_trailing_pytest_pct(after);
                if !node.is_empty() {
                    return outcome;
                }
            }
        }
        for (prefix, is_error) in [("FAILED ", false), ("ERROR ", true)] {
            if let Some(after) = rest.strip_prefix(prefix) {
                let node = strip_trailing_pytest_pct(after);
                if !node.is_empty() {
                    return Some(PytestVerboseOutcome::Failed {
                        nodeid: node,
                        is_error,
                    });
                }
            }
        }
    }

    // Node-first form: `tests/test_a.py::test_x FAILED [ 50%]`
    if !rest.contains("::") {
        return None;
    }
    let without_pct = strip_trailing_pytest_pct(rest);
    // Strip optional `(reason)` after `SKIPPED (reason)` / `XFAIL (reason)`.
    fn check_tail<'a>(s: &'a str, tok: &str) -> Option<&'a str> {
        if let Some(head) = s.strip_suffix(tok) {
            return Some(head.trim_end());
        }
        let pattern = format!("{tok} (");
        if let Some((head, _)) = s.rsplit_once(&pattern)
            && s.ends_with(')')
        {
            return Some(head.trim_end());
        }
        None
    }
    for (tok, is_error) in [(" FAILED", false), (" ERROR", true)] {
        if let Some(node) = check_tail(without_pct, tok)
            && !node.is_empty()
        {
            return Some(PytestVerboseOutcome::Failed {
                nodeid: node,
                is_error,
            });
        }
    }
    for tok in [
        " PASSED", " SKIPPED", " XFAIL", " XFAILED", " XPASS", " XPASSED", " RERUN",
    ] {
        if let Some(node) = check_tail(without_pct, tok)
            && !node.is_empty()
        {
            return Some(PytestVerboseOutcome::Passed);
        }
    }
    None
}

fn strip_pytest_banner(trimmed: &str, ch: char) -> Option<&str> {
    let min_pad = 3;
    let lead = trimmed.chars().take_while(|&c| c == ch).count();
    let trail = trimmed.chars().rev().take_while(|&c| c == ch).count();
    if lead < min_pad || trail < min_pad {
        return None;
    }
    let inner = trimmed.trim_matches(ch).trim();
    (!inner.is_empty()).then_some(inner)
}

fn is_pytest_final_summary(text: &str) -> bool {
    if !text.contains(" in ") || !PYTEST_SUMMARY_TIME.is_match(text) {
        return false;
    }
    text.starts_with("no tests ran in ") || PYTEST_SUMMARY_COUNT.is_match(text)
}

fn is_pytest_dot_progress(trimmed: &str) -> bool {
    // e.g. `tests/test_a.py ....F..s [ 40%]` or `....F.. [100%]`
    let before_pct = match trimmed.rsplit_once('[') {
        Some((head, tail)) if tail.trim_end().ends_with("%]") => head.trim(),
        _ => trimmed,
    };
    let dots = before_pct
        .rsplit_once(' ')
        .map_or(before_pct, |(prefix, tail)| {
            if prefix.ends_with(".py") {
                tail
            } else {
                before_pct
            }
        });
    !dots.is_empty()
        && dots
            .bytes()
            .all(|b| matches!(b, b'.' | b'F' | b'E' | b's' | b'x' | b'X'))
}

fn is_python_exception_name(text: &str) -> bool {
    let head = text.split([':', ' ']).next().unwrap_or("");
    let last = head.rsplit('.').next().unwrap_or(head);
    !last.is_empty()
        && (last.ends_with("Error")
            || last.ends_with("Exception")
            || last.ends_with("Exit")
            || last == "Failed"
            || last == "KeyboardInterrupt")
}

fn is_python_exception_or_assert(text: &str) -> bool {
    text.starts_with("assert ") || is_python_exception_name(text)
}

/// Whether a short-summary message and a crash line's error start alike. An empty
/// message, from a pytest before 7 or `--tb=line` with `-rN`-style options, pairs
/// by order alone.
fn same_first_line(message: &str, error: &str) -> bool {
    let message = message.trim_end_matches("...").trim_end();
    let error = error
        .trim_end_matches('…')
        .trim_end_matches("...")
        .trim_end();
    message.is_empty()
        || (!error.is_empty() && (error.starts_with(message) || message.starts_with(error)))
}

fn pytest_nodeid_matches_header(nodeid: &str, header: &str, is_error: bool) -> bool {
    if header == nodeid {
        return true;
    }
    if is_error {
        if let Some(collected) = header.strip_prefix("ERROR collecting ") {
            return nodeid == collected
                || nodeid.ends_with(collected)
                || collected.ends_with(nodeid);
        }
        if let Some((_, name)) = header.split_once(" of ") {
            let dot_form = nodeid_dot_suffix(nodeid);
            return name == dot_form || nodeid.ends_with(&format!("::{name}"));
        }
    }
    let dot_form = nodeid_dot_suffix(nodeid);
    header == dot_form
        || nodeid.ends_with(&format!("::{header}"))
        || dot_form.ends_with(&format!(".{header}"))
}

fn nodeid_dot_suffix(nodeid: &str) -> String {
    match nodeid.split_once("::") {
        Some((_, rest)) => rest.replace("::", "."),
        None => nodeid.to_owned(),
    }
}

// ---------------------------------------------------------------------------
// 2. Python Unittest Scanner
// ---------------------------------------------------------------------------

struct UnittestOpen {
    index: usize,
    stream: Stream,
    in_body: bool,
    has_in_repo_loc: bool,
}

#[derive(Default)]
struct UnittestScan {
    failures: Vec<RawFailure>,
    open: Option<UnittestOpen>,
    saw_ran: bool,
    saw_outcome: bool,
    reported_failed_count: usize,
    reported_ok: bool,
    reported_failed_outcome: bool,
    has_test_stderr: bool,
    passed: [LineRange; 2],
    totals: Vec<String>,
    other: [Other; 2],
    overflowed: bool,
}

impl UnittestScan {
    fn observe(&mut self, line: &str, n: usize, stream: Stream) {
        let trimmed = line.trim();
        let idx = stream as usize;
        if trimmed.is_empty() {
            return;
        }
        if self.open.as_ref().is_some_and(|o| o.stream != stream) {
            self.open = None;
        }

        // Block separators (`===...` / `---...`).
        if trimmed.len() >= 20 && trimmed.bytes().all(|b| b == b'=') {
            self.open = None;
            if stream == Stream::Stderr {
                self.has_test_stderr = true;
            }
            return;
        }
        if trimmed.len() >= 20 && trimmed.bytes().all(|b| b == b'-') {
            if let Some(open) = self.open.as_mut() {
                if !open.in_body {
                    open.in_body = true;
                    return;
                }
                self.open = None;
            }
            if stream == Stream::Stderr {
                self.has_test_stderr = true;
            }
            return;
        }

        // `FAIL: test_name (pkg.Mod)` or `ERROR: test_name (pkg.Mod)`
        if let Some(rest) = trimmed
            .strip_prefix("FAIL: ")
            .or_else(|| trimmed.strip_prefix("ERROR: "))
            && !rest.is_empty()
        {
            self.open = None;
            if stream == Stream::Stderr {
                self.has_test_stderr = true;
            }
            let f = RawFailure::new(rest.trim().to_owned(), stream, n);
            if let Some(index) = push_failure_bounded(&mut self.failures, &mut self.overflowed, f) {
                self.open = Some(UnittestOpen {
                    index,
                    stream,
                    in_body: false,
                    has_in_repo_loc: false,
                });
            }
            return;
        }

        // `Ran 42 tests in 0.123s`
        if trimmed.starts_with("Ran ") && UNITTEST_RAN.is_match(trimmed) {
            self.open = None;
            self.saw_ran = true;
            if stream == Stream::Stderr {
                self.has_test_stderr = true;
            }
            self.totals.push(short(trimmed, 220));
            return;
        }

        // Outcome line after `Ran N tests`: `OK` / `OK (...)` / `FAILED (...)`
        if self.saw_ran
            && !self.saw_outcome
            && (trimmed == "OK"
                || trimmed.starts_with("OK (")
                || trimmed == "FAILED"
                || trimmed.starts_with("FAILED ("))
        {
            self.open = None;
            self.saw_outcome = true;
            if stream == Stream::Stderr {
                self.has_test_stderr = true;
            }
            if trimmed == "OK" || trimmed.starts_with("OK (") {
                self.reported_ok = true;
            } else {
                self.reported_failed_outcome = true;
                for cap in UNITTEST_FAILED_FIELD.captures_iter(trimmed) {
                    self.reported_failed_count += cap[2].parse::<usize>().unwrap_or(0);
                }
            }
            self.totals.push(short(trimmed, 220));
            return;
        }

        // Inside an open failure traceback block.
        if let Some(open) = self.open.as_mut() {
            let f = &mut self.failures[open.index];
            f.end = n;
            if record_python_file_frame(trimmed, line, f, &mut open.has_in_repo_loc) {
                return;
            }
            // Final exception / assertion line (non-indented, not `Traceback`).
            if !line.starts_with(' ')
                && !trimmed.starts_with("Traceback ")
                && !trimmed.starts_with("During handling of")
                && !trimmed.starts_with("The above exception")
            {
                if is_python_exception_name(trimmed) || f.error.is_empty() {
                    f.error = short(trimmed, 220);
                } else if f.excerpt.len() < MAX_EXCERPT {
                    f.excerpt.push(short(trimmed, 200));
                }
            } else if !f.error.is_empty()
                && (trimmed.starts_with("- ")
                    || trimmed.starts_with("+ ")
                    || trimmed.starts_with("? "))
                && f.excerpt.len() < MAX_EXCERPT
            {
                f.excerpt.push(short(trimmed, 200));
            }
            return;
        }

        // Progress dots (`...F.E.s`) or verbose lines (`test_x (Mod) ... ok`).
        if trimmed
            .bytes()
            .all(|b| matches!(b, b'.' | b'F' | b'E' | b's' | b'x' | b'u'))
        {
            if stream == Stream::Stderr {
                self.has_test_stderr = true;
            }
            self.passed[idx].add(n);
            return;
        }
        if let Some((head, status)) = trimmed.rsplit_once(" ... ") {
            if stream == Stream::Stderr {
                self.has_test_stderr = true;
            }
            if status == "ok" || status.starts_with("skipped") || status == "expected failure" {
                self.passed[idx].add(n);
                return;
            }
            if status == "FAIL" || status == "ERROR" {
                return;
            }
            if status == "unexpected success" {
                let mut f = RawFailure::new(head.trim().to_owned(), stream, n);
                f.error = "unexpected success".into();
                push_failure_bounded(&mut self.failures, &mut self.overflowed, f);
                return;
            }
        }

        self.other[idx].observe(line, n);
    }

    fn finish(self) -> Option<ParsedReport> {
        if !self.saw_ran || !self.saw_outcome {
            return None;
        }
        let passed = passed_summaries(&self.passed, "unittest: ", "passed/progress line(s)");
        Some(ParsedReport::build(
            self.failures,
            passed,
            self.totals,
            &self.other,
            self.has_test_stderr,
            (
                self.reported_failed_outcome || self.reported_failed_count > 0,
                self.reported_failed_count,
                self.reported_ok,
                self.overflowed,
            ),
        ))
    }
}

// ---------------------------------------------------------------------------
// 3. Go `go test` Scanner
// ---------------------------------------------------------------------------

enum GoBlock {
    TestFail {
        index: usize,
        stream: Stream,
    },
    DataRace {
        index: usize,
        stream: Stream,
        last_op_loc_added: bool,
        locations: Vec<String>,
    },
    Panic {
        index: usize,
        stream: Stream,
    },
}

#[derive(Default)]
struct GoTestScan {
    failures: Vec<RawFailure>,
    /// Active `-v` test logs buffered between `=== RUN`/`=== CONT` and `--- FAIL:`.
    active_logs: HashMap<String, Vec<(usize, String)>>,
    current_test: Option<String>,
    open: Option<GoBlock>,
    /// Build errors seen under `# pkg/path` before `FAIL pkg/path [build failed]`.
    current_build_pkg: Option<String>,
    build_errors: HashMap<String, (Stream, usize, usize, Vec<String>)>,
    /// Packages that reported `FAIL\tpkg` (used for fail-closed verification).
    failed_pkgs: usize,
    saw_standalone_fail: bool,
    saw_data_race: bool,
    saw_panic: bool,
    saw_marker: bool,
    has_test_stderr: bool,
    ok_pkgs: LineRange,
    no_test_pkgs: LineRange,
    fuzz_progress: [LineRange; 2],
    totals: Vec<String>,
    other: [Other; 2],
    overflowed: bool,
}

impl GoTestScan {
    fn close_open_block(&mut self) {
        if let Some(GoBlock::DataRace {
            index, locations, ..
        }) = self.open.take()
        {
            finalize_go_race_location(&mut self.failures[index], &locations);
        }
    }

    fn observe(&mut self, line: &str, n: usize, stream: Stream) {
        let trimmed = line.trim();
        let idx = stream as usize;

        if trimmed.is_empty() {
            // Blank lines inside DATA RACE or panic blocks keep the block open
            // because Go prints a blank line between `panic: ...` and `goroutine N`.
            return;
        }

        // Stream switch closes non-race open block.
        let stream_changed = match &self.open {
            Some(GoBlock::TestFail { stream: s, .. })
            | Some(GoBlock::DataRace { stream: s, .. })
            | Some(GoBlock::Panic { stream: s, .. }) => *s != stream,
            None => false,
        };
        if stream_changed {
            self.close_open_block();
        }

        // Closing delimiter of a DATA RACE block: `==================`
        if matches!(self.open, Some(GoBlock::DataRace { .. }))
            && trimmed.len() >= 10
            && trimmed.bytes().all(|b| b == b'=')
        {
            if let Some(GoBlock::DataRace {
                index, locations, ..
            }) = self.open.take()
            {
                self.failures[index].end = n;
                finalize_go_race_location(&mut self.failures[index], &locations);
            }
            return;
        }

        // Start of DATA RACE block (`WARNING: DATA RACE`).
        if trimmed == "WARNING: DATA RACE" {
            self.close_open_block();
            self.saw_marker = true;
            self.saw_data_race = true;
            if stream == Stream::Stderr {
                self.has_test_stderr = true;
            }
            let test_name = self
                .current_test
                .clone()
                .unwrap_or_else(|| "DATA RACE".into());
            let mut f = RawFailure::new(test_name, stream, n);
            f.error = "WARNING: DATA RACE".into();
            if let Some(index) = push_failure_bounded(&mut self.failures, &mut self.overflowed, f) {
                self.open = Some(GoBlock::DataRace {
                    index,
                    stream,
                    last_op_loc_added: false,
                    locations: Vec::new(),
                });
            }
            return;
        }

        // Go race detector closing summary: `Found 1 data race(s)`
        if trimmed.starts_with("Found ") && trimmed.ends_with(" data race(s)") {
            self.close_open_block();
            self.saw_marker = true;
            self.saw_data_race = true;
            if stream == Stream::Stderr {
                self.has_test_stderr = true;
            }
            let summary = short(trimmed, 220);
            if !self.totals.contains(&summary) {
                self.totals.push(summary);
            }
            return;
        }

        // Opening delimiter right before `WARNING: DATA RACE` (`==================`).
        if trimmed.len() >= 10 && trimmed.bytes().all(|b| b == b'=') {
            return;
        }

        // Inside DATA RACE block: capture both racing operations AND each goroutine's
        // first non-runtime `file.go:line` so race locations are never dropped.
        if let Some(GoBlock::DataRace {
            index,
            last_op_loc_added,
            locations,
            ..
        }) = &mut self.open
        {
            let f = &mut self.failures[*index];
            f.end = n;
            if trimmed.starts_with("Write ")
                || trimmed.starts_with("Read ")
                || trimmed.starts_with("Previous write ")
                || trimmed.starts_with("Previous read ")
            {
                if f.excerpt.len() < MAX_EXCERPT {
                    f.excerpt.push(short(trimmed, 200));
                    *last_op_loc_added = false;
                }
            } else if let Some(cap) = GO_FILE_LINE.captures(trimmed) {
                let loc = cap[1].to_owned();
                if !is_go_runtime_loc(&loc) {
                    if f.location.is_none() {
                        f.location = Some(loc.clone());
                    }
                    if locations.len() < 2 && !locations.contains(&loc) {
                        locations.push(loc.clone());
                    }
                    if !*last_op_loc_added && let Some(op_line) = f.excerpt.last_mut() {
                        let trimmed_op = op_line.trim_end_matches(':');
                        *op_line = short(&format!("{trimmed_op} ({loc})"), 200);
                        *last_op_loc_added = true;
                    }
                }
            }
            return;
        }

        // `panic: ...` or `fatal error: ...`
        if trimmed.starts_with("panic:") || trimmed.starts_with("fatal error:") {
            self.saw_marker = true;
            self.saw_panic = true;
            if stream == Stream::Stderr {
                self.has_test_stderr = true;
            }
            // `panic: X [recovered]` goes on with an indented `panic: X`, and a test
            // whose `--- FAIL:` line came first panics in that same failure.
            match self.open {
                Some(GoBlock::Panic { index, .. }) => {
                    self.failures[index].end = n;
                    return;
                }
                Some(GoBlock::TestFail { index, .. })
                    if self.failures[index].error.is_empty()
                        && self.current_test.as_ref() == Some(&self.failures[index].test) =>
                {
                    let f = &mut self.failures[index];
                    f.error = short(trimmed, 220);
                    f.end = n;
                    self.open = Some(GoBlock::Panic { index, stream });
                    return;
                }
                _ => {}
            }
            let test_name = self.current_test.clone().unwrap_or_else(|| "panic".into());
            let mut f = RawFailure::new(test_name, stream, n);
            f.error = short(trimmed, 220);
            if let Some(index) = push_failure_bounded(&mut self.failures, &mut self.overflowed, f) {
                self.open = Some(GoBlock::Panic { index, stream });
            }
            return;
        }

        // Go fuzz progress lines: `fuzz: elapsed: 2s, execs: ...` / `fuzz: minimizing ...`
        if trimmed.starts_with("fuzz: elapsed:") || trimmed.starts_with("fuzz: minimizing") {
            self.close_open_block();
            self.saw_marker = true;
            self.fuzz_progress[idx].add(n);
            return;
        }

        // Compiler package header: `# example.com/pkg [example.com/pkg.test]`
        if let Some(rest) = trimmed.strip_prefix("# ")
            && !rest.is_empty()
            && !rest.contains(':')
        {
            // An external test package, `# pkg_test [pkg.test]`, names the test
            // binary of the package that `FAIL\tpkg [build failed]` reports.
            let pkg = rest
                .split_once(" [")
                .and_then(|(_, binary)| binary.strip_suffix(".test]"))
                .unwrap_or_else(|| rest.split_whitespace().next().unwrap_or(rest))
                .to_owned();
            self.current_build_pkg = Some(pkg);
            if stream == Stream::Stderr {
                self.has_test_stderr = true;
            }
            return;
        }

        // Package summary: `ok  \tpkg\t0.1s`
        if line.starts_with("ok  \t") || line.starts_with("ok\t") {
            self.close_open_block();
            self.current_test = None;
            self.current_build_pkg = None;
            self.saw_marker = true;
            if line.contains("[no tests to run]") {
                self.no_test_pkgs.add(n);
            } else {
                self.ok_pkgs.add(n);
            }
            return;
        }

        // Package with no test files: `?\tpkg\t[no test files]`
        if line.starts_with("?\t") && line.contains("[no test files]") {
            self.close_open_block();
            self.current_test = None;
            self.current_build_pkg = None;
            self.saw_marker = true;
            self.no_test_pkgs.add(n);
            return;
        }

        // Failing package summary: `FAIL\tpkg\t0.123s` or `FAIL\tpkg [build failed]`
        if let Some(rest) = line.strip_prefix("FAIL\t") {
            self.close_open_block();
            self.current_test = None;
            self.current_build_pkg = None;
            self.saw_marker = true;
            self.failed_pkgs += 1;
            self.totals.push(short(trimmed, 220));
            let pkg = rest.split_whitespace().next().unwrap_or(rest);
            if rest.contains("[build failed]") || rest.contains("[setup failed]") {
                let tag = if rest.contains("[build failed]") {
                    "[build failed]"
                } else {
                    "[setup failed]"
                };
                if let Some((err_stream, first, last, errs)) = self.build_errors.remove(pkg) {
                    let mut f = RawFailure::new(pkg.to_owned(), err_stream, first);
                    f.end = last;
                    if let Some(first_err) = errs.first() {
                        f.error = short(&format!("{tag} {first_err}"), 220);
                        if let Some(cap) = GO_FILE_LINE.captures(first_err) {
                            f.location = Some(cap[1].to_owned());
                        }
                    } else {
                        f.error = tag.into();
                    }
                    for ex in errs.iter().skip(1).take(MAX_EXCERPT) {
                        f.excerpt.push(short(ex, 200));
                    }
                    push_failure_bounded(&mut self.failures, &mut self.overflowed, f);
                } else {
                    let mut f = RawFailure::new(pkg.to_owned(), stream, n);
                    f.error = tag.into();
                    push_failure_bounded(&mut self.failures, &mut self.overflowed, f);
                }
            }
            return;
        }

        // Standalone package status (`PASS` / `FAIL` / `exit status N`).
        if trimmed == "PASS" || trimmed == "FAIL" || trimmed.starts_with("exit status ") {
            self.close_open_block();
            self.current_test = None;
            self.saw_marker = true;
            if trimmed == "FAIL" {
                self.saw_standalone_fail = true;
            }
            return;
        }

        // Test lifecycle lines: `=== RUN`, `=== CONT`, `=== PAUSE`, `=== NAME`.
        if let Some(rest) = trimmed
            .strip_prefix("=== RUN")
            .or_else(|| trimmed.strip_prefix("=== CONT"))
            .or_else(|| trimmed.strip_prefix("=== NAME"))
            .map(str::trim_start)
            && !rest.is_empty()
        {
            self.close_open_block();
            self.saw_marker = true;
            let name = rest.split_whitespace().next().unwrap_or(rest).to_owned();
            self.current_test = Some(name);
            return;
        }
        if trimmed.starts_with("=== PAUSE")
            || trimmed.starts_with("--- PASS:")
            || trimmed.starts_with("--- SKIP:")
            || trimmed.starts_with("coverage:")
        {
            self.close_open_block();
            self.saw_marker = true;
            if let Some(name) = trimmed
                .strip_prefix("--- PASS:")
                .or_else(|| trimmed.strip_prefix("--- SKIP:"))
                .and_then(|r| r.split_whitespace().next())
            {
                self.active_logs.remove(name);
            }
            return;
        }

        // `--- FAIL: TestName (0.01s)` (may be indented for subtests and nested Fuzz runs!).
        if let Some(rest) = trimmed.strip_prefix("--- FAIL:") {
            self.saw_marker = true;
            let name = rest.split_whitespace().next().unwrap_or("").trim();
            if !name.is_empty() {
                // `go test -fuzz` emits `--- FAIL: FuzzX (2.14s)` immediately followed by
                // an indented `    --- FAIL: FuzzX (0.00s)` for the failing seed run.
                // Reuse the open block instead of duplicating the failure entry.
                if let Some(GoBlock::TestFail { index, stream: s }) = self.open
                    && s == stream
                    && self.failures[index].test == name
                    && self.failures[index].error.is_empty()
                {
                    self.failures[index].end = n;
                    return;
                }
                self.close_open_block();
                self.current_test = Some(name.to_owned());
                let buffered = self.active_logs.remove(name).unwrap_or_default();
                let start = buffered.first().map_or(n, |(ln, _)| *ln);
                let mut f = RawFailure::new(name.to_owned(), stream, start);
                f.end = n;
                for (_, msg) in buffered {
                    push_go_failure_line(&mut f, &msg);
                }
                if let Some(index) =
                    push_failure_bounded(&mut self.failures, &mut self.overflowed, f)
                {
                    self.open = Some(GoBlock::TestFail { index, stream });
                }
                return;
            }
        }

        // Inside an open panic block: collect stack frames until blank line or next boundary.
        if let Some(GoBlock::Panic { index, .. }) = &self.open {
            let f = &mut self.failures[*index];
            f.end = n;
            if f.location.is_none()
                && trimmed.contains(".go:")
                && let Some(cap) = GO_FILE_LINE.captures(trimmed)
            {
                let loc = cap[1].to_owned();
                if !loc.contains("/runtime/") && !loc.contains("/testing/") {
                    f.location = Some(loc);
                }
            }
            return;
        }

        // Indented diagnostic line belonging to a `--- FAIL:` block or active `-v` test.
        if line.starts_with([' ', '\t']) {
            if let Some(GoBlock::TestFail { index, .. }) = &self.open {
                let f = &mut self.failures[*index];
                f.end = n;
                push_go_failure_line(f, trimmed);
                return;
            }
            if let Some(active) = &self.current_test {
                if self.active_logs.len() < MAX_ACTIVE_TESTS
                    || self.active_logs.contains_key(active)
                {
                    let buf = self.active_logs.entry(active.clone()).or_default();
                    if buf.len() < MAX_BUFFERED_TEST_LINES {
                        buf.push((n, trimmed.to_owned()));
                    }
                }
                return;
            }
        }

        // Compiler error lines under `# pkg`: `pkg/foo.go:12:5: undefined: bar`
        if let Some(pkg) = &self.current_build_pkg
            && (GO_FILE_LINE.is_match(trimmed)
                || trimmed.starts_with("cannot ")
                || trimmed.contains(": "))
        {
            let entry = self
                .build_errors
                .entry(pkg.clone())
                .or_insert_with(|| (stream, n, n, Vec::new()));
            entry.2 = n;
            if entry.3.len() <= MAX_EXCERPT {
                entry.3.push(short(trimmed, 200));
            }
            return;
        }

        self.other[idx].observe(line, n);
    }

    fn finish(mut self) -> Option<ParsedReport> {
        self.close_open_block();
        if !self.saw_marker {
            return None;
        }
        // Reconcile compiler errors collected on stderr after `FAIL\tpkg [build failed]` on stdout.
        for f in &mut self.failures {
            if (f.error == "[build failed]" || f.error == "[setup failed]")
                && let Some((err_stream, first, last, errs)) = self.build_errors.remove(&f.test)
            {
                let tag = f.error.clone();
                f.stream = err_stream;
                f.start = first;
                f.end = last;
                if let Some(first_err) = errs.first() {
                    f.error = short(&format!("{tag} {first_err}"), 220);
                    if let Some(cap) = GO_FILE_LINE.captures(first_err) {
                        f.location = Some(cap[1].to_owned());
                    }
                }
                for ex in errs.iter().skip(1).take(MAX_EXCERPT) {
                    f.excerpt.push(short(ex, 200));
                }
            }
        }
        // Drop empty parent test failures when a child subtest (`Parent/child`) or
        // detailed same-named fuzz failure exists so container headers don't duplicate.
        let names: HashSet<String> = self.failures.iter().map(|f| f.test.clone()).collect();
        let detailed_names: HashSet<String> = self
            .failures
            .iter()
            .filter(|f| !f.error.is_empty() || !f.excerpt.is_empty())
            .map(|f| f.test.clone())
            .collect();
        self.failures.retain(|f| {
            if !f.error.is_empty() || !f.excerpt.is_empty() {
                return true;
            }
            if detailed_names.contains(&f.test) {
                return false;
            }
            let prefix = format!("{}/", f.test);
            !names.iter().any(|other| other.starts_with(&prefix))
        });

        let mut passed = Vec::new();
        if self.ok_pkgs.count > 0 || self.no_test_pkgs.count > 0 {
            let first = match (self.ok_pkgs.first, self.no_test_pkgs.first) {
                (0, b) => b,
                (a, 0) => a,
                (a, b) => a.min(b),
            };
            let last = self.ok_pkgs.last.max(self.no_test_pkgs.last);
            let mut label = format!("go test: {} passed package(s)", self.ok_pkgs.count);
            if self.no_test_pkgs.count > 0 {
                label.push_str(&format!(", {} without tests", self.no_test_pkgs.count));
            }
            passed.push(PassedSummary {
                label,
                stream: Stream::Stdout,
                first,
                last,
            });
        }
        passed.extend(passed_summaries(
            &self.fuzz_progress,
            "go test: ",
            "fuzz progress line(s)",
        ));
        if self.totals.is_empty()
            && self.failed_pkgs == 0
            && !self.saw_standalone_fail
            && !self.saw_data_race
            && !self.saw_panic
            && self.ok_pkgs.count == 0
            && self.no_test_pkgs.count == 0
            && self.failures.is_empty()
        {
            self.totals.push("PASS".into());
        }
        let reported_failed = self.failed_pkgs > 0
            || self.saw_standalone_fail
            || self.saw_data_race
            || self.saw_panic;
        Some(ParsedReport::build(
            self.failures,
            passed,
            self.totals,
            &self.other,
            self.has_test_stderr,
            (
                reported_failed,
                usize::from(reported_failed),
                !reported_failed,
                self.overflowed,
            ),
        ))
    }
}

fn is_go_runtime_loc(loc: &str) -> bool {
    loc.contains("/runtime/") || loc.contains("/testing/") || loc.contains("/sync/atomic/")
}

fn finalize_go_race_location(f: &mut RawFailure, locations: &[String]) {
    if locations.len() >= 2 {
        f.location = Some(format!("{} vs {}", locations[0], locations[1]));
    } else if let Some(first) = locations.first() {
        f.location = Some(first.clone());
    }
}

fn push_go_failure_line(f: &mut RawFailure, trimmed: &str) {
    if trimmed == "To re-run:" {
        return;
    }
    // Always pin Go fuzz failing seed corpus paths right on the failure error so
    // they are never evicted by earlier `t.Log` chatter or tight render budgets.
    if trimmed.starts_with("Failing input written to ") {
        let note = short(trimmed, 220);
        if f.error.is_empty() {
            f.error = note;
        } else if !f.error.contains(&note) {
            f.error = short(&format!("{} · {note}", f.error), 260);
        }
        return;
    }
    if let Some(cap) = GO_FILE_LINE.captures(trimmed) {
        let loc = cap[1].to_owned();
        if f.location.is_none() {
            f.location = Some(loc.clone());
        }
        // Strip leading `file_test.go:42: ` prefix for cleaner root-cause text if followed by message.
        let msg = trimmed
            .strip_prefix(&format!("{loc}:"))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(trimmed);
        if f.error.is_empty() {
            f.error = short(msg, 220);
        } else if f.excerpt.len() < MAX_EXCERPT {
            f.excerpt.push(short(msg, 200));
        }
    } else if f.error.is_empty() {
        f.error = short(trimmed, 220);
    } else if f.excerpt.len() < MAX_EXCERPT {
        f.excerpt.push(short(trimmed, 200));
    }
}

// ---------------------------------------------------------------------------
// 4. .NET `dotnet test` Scanner
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum DotnetBlockPhase {
    Header,
    ErrorMessage,
    StackTrace,
    StdOut,
}

struct DotnetOpen {
    index: usize,
    stream: Stream,
    phase: DotnetBlockPhase,
    has_workspace_frame: bool,
}

#[derive(Default)]
struct DotnetScan {
    failures: Vec<RawFailure>,
    open: Option<DotnetOpen>,
    saw_summary: bool,
    reported_failed: usize,
    reported_clean_any: bool,
    reported_failed_any: bool,
    has_test_stderr: bool,
    passed: [LineRange; 2],
    totals: Vec<String>,
    other: [Other; 2],
    overflowed: bool,
}

impl DotnetScan {
    fn observe(&mut self, line: &str, n: usize, stream: Stream) {
        let trimmed = line.trim();
        let idx = stream as usize;
        if trimmed.is_empty() {
            return;
        }
        if self.open.as_ref().is_some_and(|o| o.stream != stream) {
            self.open = None;
        }

        // Assembly summary: `Failed!  - Failed: 2, Passed: 40, Skipped: 1, Total: 43, ...`
        if (trimmed.starts_with("Passed!") || trimmed.starts_with("Failed!"))
            && let Some(cap) = DOTNET_SUMMARY.captures(trimmed)
        {
            self.open = None;
            self.saw_summary = true;
            let failed = cap[2].parse::<usize>().unwrap_or(0);
            self.reported_failed += failed;
            if &cap[1] == "Failed!" || failed > 0 {
                self.reported_failed_any = true;
            } else {
                self.reported_clean_any = true;
            }
            self.totals.push(short(trimmed, 220));
            return;
        }

        if trimmed == "Test Run Successful." || trimmed == "Test Run Failed." {
            self.open = None;
            self.saw_summary = true;
            if trimmed == "Test Run Failed." {
                self.reported_failed_any = true;
            } else {
                self.reported_clean_any = true;
            }
            self.totals.push(trimmed.to_owned());
            return;
        }

        // Build / tool preamble chatter.
        if trimmed.starts_with("Determining projects to restore")
            || trimmed.starts_with("All projects are up-to-date")
            || trimmed.starts_with("Restored ")
            || trimmed.starts_with("Test run for ")
            || trimmed.starts_with("Microsoft (R) Test Execution")
            || trimmed.starts_with("VSTest version ")
            || trimmed.starts_with("Copyright (c) Microsoft")
            || trimmed.starts_with("Starting test execution")
            || trimmed.starts_with("A total of ")
            || (line.starts_with("  ") && trimmed.contains(" -> ") && trimmed.ends_with(".dll"))
            || trimmed.starts_with("Total tests:")
            || trimmed.starts_with("Total time:")
        {
            return;
        }

        // Passing / skipped test line: `  Passed Namespace.Class.Method [12 ms]`
        if let Some(rest) = trimmed
            .strip_prefix("Passed ")
            .or_else(|| trimmed.strip_prefix("Skipped "))
            && rest.contains('[')
            && rest.ends_with(']')
        {
            self.open = None;
            self.passed[idx].add(n);
            return;
        }

        // Failing test header: `  Failed Namespace.Class.Method [12 ms]`
        if let Some(rest) = trimmed.strip_prefix("Failed ")
            && !rest.starts_with('-')
            && !rest.is_empty()
        {
            self.open = None;
            let name = strip_dotnet_timing(rest);
            let f = RawFailure::new(name.to_owned(), stream, n);
            if let Some(index) = push_failure_bounded(&mut self.failures, &mut self.overflowed, f) {
                self.open = Some(DotnetOpen {
                    index,
                    stream,
                    phase: DotnetBlockPhase::Header,
                    has_workspace_frame: false,
                });
            }
            return;
        }

        if let Some(open) = self.open.as_mut() {
            let f = &mut self.failures[open.index];
            f.end = n;
            if trimmed == "Error Message:" {
                open.phase = DotnetBlockPhase::ErrorMessage;
                return;
            }
            if trimmed == "Stack Trace:" {
                open.phase = DotnetBlockPhase::StackTrace;
                return;
            }
            if trimmed == "Standard Output Messages:" || trimmed == "Standard Error Messages:" {
                open.phase = DotnetBlockPhase::StdOut;
                return;
            }
            match open.phase {
                DotnetBlockPhase::ErrorMessage | DotnetBlockPhase::Header => {
                    if f.error.is_empty() {
                        f.error = short(trimmed, 220);
                    } else if f.excerpt.len() < MAX_EXCERPT {
                        f.excerpt.push(short(trimmed, 200));
                    }
                }
                DotnetBlockPhase::StackTrace => {
                    if !open.has_workspace_frame && trimmed.starts_with("at ") {
                        let is_fw = is_dotnet_framework_frame(trimmed);
                        let loc = DOTNET_STACK_LOC
                            .captures(trimmed)
                            .map(|cap| format!("{}:{}", cap[1].trim(), &cap[2]))
                            .unwrap_or_else(|| short(trimmed, 160));
                        if !is_fw {
                            f.location = Some(loc);
                            open.has_workspace_frame = true;
                        } else if f.location.is_none() {
                            f.location = Some(loc);
                        }
                    }
                }
                DotnetBlockPhase::StdOut => {}
            }
            return;
        }

        self.other[idx].observe(line, n);
    }

    fn finish(self) -> Option<ParsedReport> {
        if !self.saw_summary {
            return None;
        }
        let passed = passed_summaries(&self.passed, "dotnet test: ", "passed/skipped test(s)");
        Some(ParsedReport::build(
            self.failures,
            passed,
            self.totals,
            &self.other,
            self.has_test_stderr,
            (
                self.reported_failed_any || self.reported_failed > 0,
                self.reported_failed,
                self.reported_clean_any && !self.reported_failed_any && self.reported_failed == 0,
                self.overflowed,
            ),
        ))
    }
}

fn strip_dotnet_timing(rest: &str) -> &str {
    if let Some((head, tail)) = rest.rsplit_once(" [")
        && tail.ends_with(']')
        && (tail.contains("ms") || tail.contains(" s") || tail.ends_with("s]"))
    {
        return head.trim();
    }
    rest.trim()
}

// ---------------------------------------------------------------------------
// 5. Maven `mvn test` / `mvnd test` Scanner
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum MavenSection {
    #[default]
    Normal,
    Results,
    FailuresList,
    ErrorsList,
}

struct MavenOpen {
    index: usize,
    stream: Stream,
    has_workspace_frame: bool,
}

#[derive(Default)]
struct MavenScan {
    section: MavenSection,
    last_stream: Option<Stream>,
    failures: Vec<RawFailure>,
    open: Option<MavenOpen>,
    saw_totals: bool,
    reported_failures: usize,
    reported_errors: usize,
    saw_build_failure: bool,
    saw_build_success: bool,
    has_test_stderr: bool,
    passed_classes: [LineRange; 2],
    totals: Vec<String>,
    other: [Other; 2],
    overflowed: bool,
}

impl MavenScan {
    fn observe(&mut self, line: &str, n: usize, stream: Stream) {
        let trimmed = line.trim();
        let idx = stream as usize;
        if trimmed.is_empty() {
            return;
        }
        if self.last_stream.is_some_and(|prev| prev != stream) {
            self.section = MavenSection::Normal;
            self.open = None;
        }
        self.last_stream = Some(stream);
        if self.open.as_ref().is_some_and(|o| o.stream != stream) {
            self.open = None;
        }

        // Strip Maven log level prefix (`[INFO]`, `[ERROR]`, `[WARNING]`).
        let (level, body) = split_maven_level(trimmed);

        if body.is_empty() {
            if matches!(
                self.section,
                MavenSection::FailuresList | MavenSection::ErrorsList
            ) {
                self.section = MavenSection::Results;
            }
            return;
        }

        // Section transitions under `[INFO] Results:`.
        if body == "Results:" {
            self.open = None;
            self.section = MavenSection::Results;
            return;
        }
        if level == Some("ERROR") && body == "Failures:" {
            self.open = None;
            self.section = MavenSection::FailuresList;
            return;
        }
        if level == Some("ERROR") && body == "Errors:" {
            self.open = None;
            self.section = MavenSection::ErrorsList;
            return;
        }

        if body == "BUILD SUCCESS" {
            self.open = None;
            self.section = MavenSection::Normal;
            self.saw_build_success = true;
            self.totals.push(short(trimmed, 220));
            return;
        }
        if body == "BUILD FAILURE" {
            self.open = None;
            self.section = MavenSection::Normal;
            self.saw_build_failure = true;
            self.totals.push(short(trimmed, 220));
            return;
        }

        // `Tests run: N, Failures: F, Errors: E, Skipped: S`
        if body.contains("Tests run:")
            && let Some(cap) = MAVEN_TOTALS.captures(body)
        {
            self.open = None;
            let fails = cap[2].parse::<usize>().unwrap_or(0);
            let errs = cap[3].parse::<usize>().unwrap_or(0);
            let is_per_class = body.contains("Time elapsed:") || body.contains(" in ");
            if is_per_class {
                if fails == 0 && errs == 0 {
                    self.passed_classes[idx].add(n);
                }
            } else {
                // Module-level summary total!
                self.section = MavenSection::Normal;
                self.saw_totals = true;
                self.reported_failures += fails;
                self.reported_errors += errs;
                self.totals.push(short(trimmed, 220));
            }
            return;
        }

        // Entries inside `[ERROR] Failures:` / `[ERROR] Errors:`.
        if matches!(
            self.section,
            MavenSection::FailuresList | MavenSection::ErrorsList
        ) && level == Some("ERROR")
        {
            // e.g. `[ERROR]   OrderTest.testCreate:42 expected: <200> but was: <500>`
            // or   `[ERROR]   PaymentTest.testCharge:91 » NullPointer Cannot invoke ...`
            if let Some((test_and_loc, msg)) = parse_maven_summary_failure(body) {
                let (test_short, loc_line) = split_test_and_line(test_and_loc);
                if let Some(existing) = self
                    .failures
                    .iter_mut()
                    .find(|f| f.detailed && maven_name_matches(&f.test, test_short))
                {
                    if existing.error.is_empty() && !msg.is_empty() {
                        existing.error = short(msg, 220);
                    }
                    if existing.location.is_none()
                        && let Some(ln) = loc_line
                    {
                        existing.location = Some(format!("{test_short}:{ln}"));
                    }
                } else {
                    let mut f = RawFailure::new(test_short.to_owned(), stream, n);
                    f.detailed = false;
                    if let Some(ln) = loc_line {
                        f.location = Some(format!("{test_short}:{ln}"));
                    }
                    if !msg.is_empty() {
                        f.error = short(msg, 220);
                    }
                    push_failure_bounded(&mut self.failures, &mut self.overflowed, f);
                }
                return;
            }
        }

        // Inline Surefire test failure header:
        // `[ERROR] com.example.OrderTest.testCreate -- Time elapsed: 0.05 s <<< FAILURE!`
        // or `testCreate(com.example.OrderTest)  Time elapsed: 0.05 s  <<< ERROR!`
        if (body.ends_with("<<< FAILURE!") || body.ends_with("<<< ERROR!"))
            && !body.starts_with("Tests run:")
        {
            self.open = None;
            let test_name = parse_maven_inline_test_name(body);
            if !test_name.is_empty() {
                let f = RawFailure::new(test_name, stream, n);
                if let Some(index) =
                    push_failure_bounded(&mut self.failures, &mut self.overflowed, f)
                {
                    self.open = Some(MavenOpen {
                        index,
                        stream,
                        has_workspace_frame: false,
                    });
                }
                return;
            }
        }

        // Inside an open inline Maven failure stacktrace.
        if let Some(open) = self.open.as_mut() {
            // A new `[INFO]` or `[ERROR]` Maven log line ends the inline Java stacktrace.
            if level.is_some() {
                self.open = None;
            } else {
                let f = &mut self.failures[open.index];
                f.end = n;
                if let Some(cap) = JAVA_FRAME_LOC.captures(line) {
                    let sym = &cap[1];
                    let loc = cap[2].to_owned();
                    let is_fw = is_java_framework_frame(sym);
                    if !open.has_workspace_frame && (!is_fw || f.location.is_none()) {
                        f.location = Some(loc);
                        if !is_fw {
                            open.has_workspace_frame = true;
                        }
                    }
                } else if trimmed.starts_with("Caused by:") {
                    if f.excerpt.len() < MAX_EXCERPT {
                        f.excerpt.push(short(trimmed, 200));
                    }
                } else if f.error.is_empty()
                    && !trimmed.starts_with("at ")
                    && !trimmed.starts_with("... ")
                {
                    f.error = short(trimmed, 220);
                } else if !trimmed.starts_with("at ")
                    && !trimmed.starts_with("... ")
                    && f.excerpt.len() < MAX_EXCERPT
                {
                    f.excerpt.push(short(trimmed, 200));
                }
                return;
            }
        }

        // Routine Maven INFO chatter (`[INFO] Running ...`, `--- surefire:... ---`, etc.).
        if level == Some("INFO")
            && (body.starts_with("Running ")
                || body.starts_with("Scanning for projects")
                || body.starts_with("Building ")
                || body.starts_with("--- ")
                || body.starts_with("T E S T S")
                || body.starts_with("Total time:")
                || body.starts_with("Finished at:")
                || body.starts_with("Reactor Summary")
                || body.bytes().all(|b| b == b'-'))
        {
            return;
        }
        if level == Some("ERROR")
            && (body.starts_with("Failed to execute goal ")
                || body.starts_with("To see the full stack trace")
                || body.starts_with("Re-run Maven using")
                || body.starts_with("For more information about the errors")
                || body.starts_with("[Help ")
                || body.starts_with("-> [Help "))
        {
            return;
        }

        self.other[idx].observe(line, n);
    }

    fn finish(self) -> Option<ParsedReport> {
        if !self.saw_totals {
            return None;
        }
        let expected_bad = self.reported_failures + self.reported_errors;
        let passed = passed_summaries(&self.passed_classes, "mvn test: ", "passed test class(es)");
        Some(ParsedReport::build(
            self.failures,
            passed,
            self.totals,
            &self.other,
            self.has_test_stderr,
            (
                expected_bad > 0 || self.saw_build_failure,
                expected_bad,
                expected_bad == 0 && !self.saw_build_failure && self.saw_build_success,
                self.overflowed,
            ),
        ))
    }
}

fn split_maven_level(trimmed: &str) -> (Option<&'static str>, &str) {
    if let Some(rest) = trimmed.strip_prefix("[INFO]") {
        (Some("INFO"), rest.trim())
    } else if let Some(rest) = trimmed.strip_prefix("[ERROR]") {
        (Some("ERROR"), rest.trim())
    } else if let Some(rest) = trimmed.strip_prefix("[WARNING]") {
        (Some("WARNING"), rest.trim())
    } else {
        (None, trimmed)
    }
}

fn parse_maven_summary_failure(body: &str) -> Option<(&str, &str)> {
    let mut parts = body.splitn(2, char::is_whitespace);
    let head = parts.next()?.trim();
    if !head.contains('.') {
        return None;
    }
    let msg = parts.next().map_or("", str::trim);
    Some((head, msg))
}

fn split_test_and_line(head: &str) -> (&str, Option<&str>) {
    if let Some((prefix, line)) = head.rsplit_once(':')
        && !line.is_empty()
        && line.bytes().all(|b| b.is_ascii_digit())
    {
        return (prefix, Some(line));
    }
    (head, None)
}

fn parse_maven_inline_test_name(body: &str) -> String {
    let head = body
        .split_once(" -- Time elapsed:")
        .or_else(|| body.split_once("  Time elapsed:"))
        .or_else(|| body.split_once(" Time elapsed:"))
        .map_or(body, |(h, _)| h)
        .trim();
    // Convert legacy `method(com.foo.BarTest)` into `com.foo.BarTest.method`.
    if let Some((method, rest)) = head.split_once('(')
        && let Some(class) = rest.strip_suffix(')')
        && class.contains('.')
        && !method.contains('.')
    {
        return format!("{class}.{method}");
    }
    head.to_owned()
}

fn maven_name_matches(full: &str, short_name: &str) -> bool {
    full == short_name || full.ends_with(&format!(".{short_name}"))
}

// ---------------------------------------------------------------------------
// 6. Gradle `gradle test` / `./gradlew test` Scanner
// ---------------------------------------------------------------------------

struct GradleOpen {
    index: usize,
    stream: Stream,
    has_workspace_frame: bool,
}

#[derive(Default)]
struct GradleScan {
    failures: Vec<RawFailure>,
    open: Option<GradleOpen>,
    saw_test_task: bool,
    saw_completed: bool,
    saw_build_success: bool,
    saw_build_failed: bool,
    reported_failed: usize,
    has_test_stderr: bool,
    passed: [LineRange; 2],
    totals: Vec<String>,
    other: [Other; 2],
    overflowed: bool,
}

impl GradleScan {
    fn observe(&mut self, line: &str, n: usize, stream: Stream) {
        let trimmed = line.trim();
        let idx = stream as usize;
        if trimmed.is_empty() {
            return;
        }
        if self.open.as_ref().is_some_and(|o| o.stream != stream) {
            self.open = None;
        }

        // Gradle task lines: `> Task :module:test FAILED`
        if let Some(rest) = trimmed.strip_prefix("> Task ") {
            self.open = None;
            let is_test = rest.contains(":test") || rest.starts_with("test");
            if is_test {
                self.saw_test_task = true;
            }
            if rest.ends_with(" FAILED") {
                self.saw_build_failed = true;
                self.totals.push(short(trimmed, 220));
            }
            return;
        }

        if trimmed.starts_with("BUILD SUCCESSFUL") {
            self.open = None;
            self.saw_build_success = true;
            self.totals.push(short(trimmed, 220));
            return;
        }
        if trimmed.starts_with("BUILD FAILED") {
            self.open = None;
            self.saw_build_failed = true;
            self.totals.push(short(trimmed, 220));
            return;
        }
        if trimmed.contains("actionable task") || trimmed.starts_with("Deprecated Gradle features")
        {
            return;
        }

        // `42 tests completed, 3 failed`
        if trimmed.as_bytes().first().is_some_and(u8::is_ascii_digit)
            && trimmed.contains(" completed,")
            && let Some(cap) = GRADLE_COMPLETED.captures(trimmed)
        {
            self.open = None;
            self.saw_completed = true;
            self.reported_failed += cap[2].parse::<usize>().unwrap_or(0);
            self.totals.push(short(trimmed, 220));
            return;
        }

        // `ClassName > methodName() FAILED` / `PASSED` / `SKIPPED`
        if !line.starts_with([' ', '\t']) && trimmed.contains(" > ") {
            if let Some(name) = trimmed.strip_suffix(" FAILED") {
                self.open = None;
                self.saw_test_task = true;
                let f = RawFailure::new(name.trim().to_owned(), stream, n);
                if let Some(index) =
                    push_failure_bounded(&mut self.failures, &mut self.overflowed, f)
                {
                    self.open = Some(GradleOpen {
                        index,
                        stream,
                        has_workspace_frame: false,
                    });
                }
                return;
            }
            if trimmed.ends_with(" PASSED") || trimmed.ends_with(" SKIPPED") {
                self.open = None;
                self.saw_test_task = true;
                self.passed[idx].add(n);
                return;
            }
        }

        // Gradle failure boilerplate footer (`FAILURE: Build failed...`, `* What went wrong:`, `* Try:`).
        if trimmed == "FAILURE: Build failed with an exception."
            || trimmed == "* What went wrong:"
            || trimmed == "* Try:"
            || trimmed == "* Get more help at https://help.gradle.org"
            || trimmed.starts_with("> Run with --")
            || trimmed.starts_with("> Get more help")
            || trimmed.starts_with("Execution failed for task ")
            || trimmed.starts_with("> There were failing tests. See the report at:")
        {
            self.open = None;
            if stream == Stream::Stderr {
                self.has_test_stderr = true;
            }
            return;
        }

        // Indented failure body lines under `ClassName > method() FAILED`.
        if let Some(open) = self.open.as_mut() {
            if line.starts_with([' ', '\t']) {
                let f = &mut self.failures[open.index];
                f.end = n;
                if let Some(cap) = JAVA_FRAME_LOC.captures(line) {
                    let sym = &cap[1];
                    let loc = cap[2].to_owned();
                    let is_fw = is_java_framework_frame(sym);
                    if !open.has_workspace_frame && (!is_fw || f.location.is_none()) {
                        f.location = Some(loc);
                        if !is_fw {
                            open.has_workspace_frame = true;
                        }
                    }
                    return;
                }
                if let Some(cap) = GRADLE_INLINE_LOC.captures(trimmed)
                    && !open.has_workspace_frame
                {
                    f.location = Some(cap[1].to_owned());
                    open.has_workspace_frame = true;
                }
                if f.error.is_empty() {
                    f.error = short(trimmed, 220);
                } else if f.excerpt.len() < MAX_EXCERPT {
                    f.excerpt.push(short(trimmed, 200));
                }
                return;
            }
            self.open = None;
        }

        self.other[idx].observe(line, n);
    }

    fn finish(self) -> Option<ParsedReport> {
        let recognized = self.saw_completed
            || (self.saw_test_task && (self.saw_build_success || self.saw_build_failed));
        if !recognized {
            return None;
        }
        let passed = passed_summaries(&self.passed, "gradle test: ", "passed/skipped test(s)");
        Some(ParsedReport::build(
            self.failures,
            passed,
            self.totals,
            &self.other,
            self.has_test_stderr,
            (
                self.reported_failed > 0 || self.saw_build_failed,
                self.reported_failed,
                self.saw_build_success && !self.saw_build_failed && self.reported_failed == 0,
                self.overflowed,
            ),
        ))
    }
}

// ---------------------------------------------------------------------------
// 7. Swift `swift test` Scanner (XCTest + Swift Testing)
// ---------------------------------------------------------------------------

struct SwiftTestingIssue {
    stream: Stream,
    first: usize,
    last: usize,
    loc: String,
    msg: String,
    details: Vec<String>,
}

#[derive(Default)]
struct SwiftScan {
    failures: Vec<RawFailure>,
    /// Pre-failure XCTest diagnostics buffered per test case name.
    xctest_diags: HashMap<String, Vec<(Stream, usize, String, String)>>,
    /// Swift Testing recorded issues buffered per test display name.
    testing_issues: HashMap<String, Vec<SwiftTestingIssue>>,
    /// Most recent Swift Testing issue key for attaching immediate `↳ ...` detail lines.
    last_testing_issue: Option<(String, Stream)>,
    last_suite_name: String,
    xctest_total_line: Option<String>,
    xctest_reported_failures: usize,
    xctest_saw_all_tests: bool,
    saw_xctest_total: bool,
    saw_testing_total: bool,
    testing_reported_failed: bool,
    has_test_stderr: bool,
    passed: [LineRange; 2],
    totals: Vec<String>,
    other: [Other; 2],
    overflowed: bool,
}

impl SwiftScan {
    fn observe(&mut self, line: &str, n: usize, stream: Stream) {
        let trimmed = line.trim();
        let idx = stream as usize;
        if trimmed.is_empty() {
            self.last_testing_issue = None;
            return;
        }

        // Build chatter & Swift Testing environment metadata lines.
        if trimmed.starts_with("Building for ")
            || trimmed.starts_with("Build complete!")
            || trimmed.starts_with("Planning build")
            || trimmed.starts_with("Testing started")
            || trimmed.starts_with("Emitting module ")
            || trimmed.starts_with("↳ Testing Library Version:")
            || trimmed.starts_with("↳ Swift Version:")
            || trimmed.starts_with("↳ Target Platform:")
            || (trimmed.starts_with('[') && trimmed.contains("] Compiling "))
            || (trimmed.starts_with('[') && trimmed.contains("] Linking "))
            || (trimmed.starts_with('[') && trimmed.contains("] Emitting "))
            || (trimmed.starts_with('[') && trimmed.contains("] Planning "))
            || (trimmed.starts_with('[') && trimmed.contains("] Write "))
        {
            self.last_testing_issue = None;
            return;
        }

        // Swift Testing `↳ ...` issue continuation line (e.g. expression values / caught errors).
        if let Some(detail) = trimmed.strip_prefix("↳ ")
            && let Some((key, issue_stream)) = &self.last_testing_issue
            && *issue_stream == stream
            && let Some(buf) = self.testing_issues.get_mut(key)
            && let Some(last_issue) = buf.last_mut()
        {
            if stream == Stream::Stderr {
                self.has_test_stderr = true;
            }
            last_issue.last = n;
            let detail = detail.trim();
            if !detail.is_empty() && last_issue.details.len() < 2 {
                last_issue.details.push(short(detail, 200));
            }
            return;
        }
        self.last_testing_issue = None;

        // XCTest Suite header (`Test Suite 'All tests' failed at ...`).
        if let Some(rest) = trimmed.strip_prefix("Test Suite '")
            && let Some((name, _)) = rest.split_once('\'')
        {
            self.last_suite_name = name.to_owned();
            if stream == Stream::Stderr {
                self.has_test_stderr = true;
            }
            return;
        }

        // XCTest summary: `Executed 42 tests, with 2 failures (0 unexpected) in ...`
        if trimmed.starts_with("Executed ")
            && let Some(cap) = SWIFT_XCTEST_EXECUTED.captures(trimmed)
        {
            if stream == Stream::Stderr {
                self.has_test_stderr = true;
            }
            self.saw_xctest_total = true;
            let count = cap[2].parse::<usize>().unwrap_or(0);
            if self.last_suite_name == "All tests" || !self.xctest_saw_all_tests {
                if self.last_suite_name == "All tests" {
                    self.xctest_saw_all_tests = true;
                }
                self.xctest_reported_failures = count;
                self.xctest_total_line = Some(short(trimmed, 220));
            }
            return;
        }

        // XCTest diagnostic line BEFORE `Test Case '...' failed`:
        // `/repo/Tests/A.swift:42: error: -[Pkg.Suite testFoo] : XCTAssertEqual failed: ...`
        if trimmed.contains(".swift:")
            && let Some(cap) = SWIFT_XCTEST_DIAG.captures(trimmed)
        {
            if stream == Stream::Stderr {
                self.has_test_stderr = true;
            }
            let loc = cap[1].to_owned();
            let case_name = cap[2].trim().to_owned();
            let msg = cap[3].trim().to_owned();
            if self.xctest_diags.len() < MAX_ACTIVE_TESTS
                || self.xctest_diags.contains_key(&case_name)
            {
                let buf = self.xctest_diags.entry(case_name).or_default();
                if buf.len() < MAX_BUFFERED_TEST_LINES {
                    buf.push((stream, n, loc, msg));
                }
            }
            return;
        }

        // XCTest case lifecycle: `Test Case '...' started/passed/failed`.
        if trimmed.starts_with("Test Case '")
            && let Some(cap) = SWIFT_XCTEST_CASE.captures(trimmed)
        {
            if stream == Stream::Stderr {
                self.has_test_stderr = true;
            }
            let name = cap[1].to_owned();
            match &cap[2] {
                "started" => return,
                "passed" => {
                    self.xctest_diags.remove(&name);
                    self.passed[idx].add(n);
                    return;
                }
                "failed" => {
                    let diags = self.xctest_diags.remove(&name).unwrap_or_default();
                    let (fail_stream, start) =
                        diags.first().map_or((stream, n), |(s, ln, _, _)| (*s, *ln));
                    let mut f = RawFailure::new(name, fail_stream, start);
                    f.end = if fail_stream == stream {
                        n
                    } else {
                        diags.last().map_or(start, |(_, ln, _, _)| *ln)
                    };
                    for (_, _, loc, msg) in diags {
                        if f.location.is_none() {
                            f.location = Some(loc);
                        }
                        if f.error.is_empty() {
                            f.error = short(&msg, 220);
                        } else if f.excerpt.len() < MAX_EXCERPT {
                            f.excerpt.push(short(&msg, 200));
                        }
                    }
                    push_failure_bounded(&mut self.failures, &mut self.overflowed, f);
                    return;
                }
                _ => {}
            }
        }

        // Swift Testing: `✘ Test "..." recorded an issue at File.swift:42:5: ...`
        if trimmed.starts_with('✘')
            && let Some(cap) = SWIFT_TESTING_ISSUE.captures(trimmed)
        {
            if stream == Stream::Stderr {
                self.has_test_stderr = true;
            }
            let name = cap
                .get(1)
                .or_else(|| cap.get(2))
                .or_else(|| cap.get(3))
                .or_else(|| cap.get(4))
                .map(|m| m.as_str().to_owned())
                .unwrap_or_default();
            let loc = cap[5].to_owned();
            let msg = cap[6].trim().to_owned();
            if self.testing_issues.len() < MAX_ACTIVE_TESTS
                || self.testing_issues.contains_key(&name)
            {
                let buf = self.testing_issues.entry(name.clone()).or_default();
                if buf.len() < MAX_BUFFERED_TEST_LINES {
                    buf.push(SwiftTestingIssue {
                        stream,
                        first: n,
                        last: n,
                        loc,
                        msg,
                        details: Vec::new(),
                    });
                }
                self.last_testing_issue = Some((name, stream));
            }
            return;
        }

        // Swift Testing: `✘ Test "..." failed after ...` or `✘ Test foo() failed after ...`
        if trimmed.starts_with('✘')
            && let Some(cap) = SWIFT_TESTING_FAIL.captures(trimmed)
        {
            if stream == Stream::Stderr {
                self.has_test_stderr = true;
            }
            let name = cap
                .get(1)
                .or_else(|| cap.get(2))
                .map(|m| m.as_str().to_owned())
                .unwrap_or_default();
            let issues = self.testing_issues.remove(&name).unwrap_or_default();
            let (fail_stream, start) = issues
                .first()
                .map_or((stream, n), |iss| (iss.stream, iss.first));
            let mut f = RawFailure::new(name, fail_stream, start);
            f.end = if fail_stream == stream {
                n
            } else {
                issues.last().map_or(start, |iss| iss.last)
            };
            for iss in issues {
                if f.location.is_none() {
                    f.location = Some(iss.loc);
                }
                if f.error.is_empty() {
                    f.error = short(&iss.msg, 220);
                } else if f.excerpt.len() < MAX_EXCERPT {
                    f.excerpt.push(short(&iss.msg, 200));
                }
                for d in iss.details {
                    if f.excerpt.len() < MAX_EXCERPT {
                        f.excerpt.push(d);
                    }
                }
            }
            push_failure_bounded(&mut self.failures, &mut self.overflowed, f);
            return;
        }

        // Swift Testing parameterized case fail (`✘ Passing ... to "..." failed after ...`);
        // issues are already buffered under the parent test name.
        if trimmed.starts_with('✘') && SWIFT_TESTING_ARG_FAIL.is_match(trimmed) {
            if stream == Stream::Stderr {
                self.has_test_stderr = true;
            }
            return;
        }

        // Swift Testing: `✔ Test "..." passed after ...` and `✔ Passing ... passed after ...`
        if trimmed.starts_with('✔') && SWIFT_TESTING_PASS.is_match(trimmed) {
            if stream == Stream::Stderr {
                self.has_test_stderr = true;
            }
            self.passed[idx].add(n);
            return;
        }

        // Swift Testing run summary: `✘ Test run with N tests failed after ... with M issues.`
        if (trimmed.starts_with('✔') || trimmed.starts_with('✘'))
            && let Some(cap) = SWIFT_TESTING_RUN.captures(trimmed)
        {
            if stream == Stream::Stderr {
                self.has_test_stderr = true;
            }
            self.saw_testing_total = true;
            if cap.get(1).is_some_and(|m| m.as_str() == "✘")
                || cap.get(3).is_some_and(|m| m.as_str() == "failed")
            {
                self.testing_reported_failed = true;
            }
            self.totals.push(short(trimmed, 220));
            return;
        }

        // Swift Testing neutral lifecycle lines (`◇ ...`, `✔ Suite ...`, `✘ Suite ...`).
        if trimmed.starts_with("◇ ")
            || trimmed.starts_with("✔ Suite ")
            || trimmed.starts_with("✘ Suite ")
        {
            if stream == Stream::Stderr {
                self.has_test_stderr = true;
            }
            return;
        }

        self.other[idx].observe(line, n);
    }

    fn finish(mut self) -> Option<ParsedReport> {
        if !self.saw_xctest_total && !self.saw_testing_total {
            return None;
        }
        // Reconcile any diagnostics/issues that arrived on stderr after `Test Case` on stdout.
        for f in &mut self.failures {
            if f.error.is_empty() {
                if let Some(diags) = self.xctest_diags.remove(&f.test) {
                    if let Some((s, first, _, _)) = diags.first() {
                        f.stream = *s;
                        f.start = *first;
                        f.end = diags.last().map_or(*first, |(_, last, _, _)| *last);
                    }
                    for (_, _, loc, msg) in diags {
                        if f.location.is_none() {
                            f.location = Some(loc);
                        }
                        if f.error.is_empty() {
                            f.error = short(&msg, 220);
                        } else if f.excerpt.len() < MAX_EXCERPT {
                            f.excerpt.push(short(&msg, 200));
                        }
                    }
                } else if let Some(issues) = self.testing_issues.remove(&f.test) {
                    if let Some(first_iss) = issues.first() {
                        f.stream = first_iss.stream;
                        f.start = first_iss.first;
                        f.end = issues.last().map_or(first_iss.first, |iss| iss.last);
                    }
                    for iss in issues {
                        if f.location.is_none() {
                            f.location = Some(iss.loc);
                        }
                        if f.error.is_empty() {
                            f.error = short(&iss.msg, 220);
                        } else if f.excerpt.len() < MAX_EXCERPT {
                            f.excerpt.push(short(&iss.msg, 200));
                        }
                        for d in iss.details {
                            if f.excerpt.len() < MAX_EXCERPT {
                                f.excerpt.push(d);
                            }
                        }
                    }
                }
            }
        }
        if let Some(line) = self.xctest_total_line {
            self.totals.insert(0, line);
        }
        let passed = passed_summaries(&self.passed, "swift test: ", "passed test(s)");
        let reported_failed = self.xctest_reported_failures > 0 || self.testing_reported_failed;
        // In both XCTest and Swift Testing, one test case can emit multiple assertion issues.
        Some(ParsedReport::build(
            self.failures,
            passed,
            self.totals,
            &self.other,
            self.has_test_stderr,
            (
                reported_failed,
                usize::from(reported_failed),
                !reported_failed,
                self.overflowed,
            ),
        ))
    }
}

// ---------------------------------------------------------------------------
// 8. CTest Scanner
// ---------------------------------------------------------------------------

struct CtestOpen {
    index: usize,
    stream: Stream,
    after_expansion: bool,
}

struct CtestVerboseBuf {
    stream: Stream,
    first: usize,
    last: usize,
    location: Option<String>,
    error: String,
    excerpt: Vec<String>,
    after_expansion: bool,
}

#[derive(Default)]
struct CtestScan {
    failures: Vec<RawFailure>,
    by_num: HashMap<String, usize>,
    verbose_buf: HashMap<String, CtestVerboseBuf>,
    last_stream: Option<Stream>,
    open: Option<CtestOpen>,
    in_failed_list: bool,
    saw_total: bool,
    reported_failed: usize,
    has_test_stderr: bool,
    passed: [LineRange; 2],
    totals: Vec<String>,
    other: [Other; 2],
    overflowed: bool,
}

fn is_ctest_diagnostic_line(trimmed: &str) -> bool {
    trimmed.contains("Assertion")
        || trimmed.contains("ASSERT")
        || trimmed.contains("FAILED")
        || trimmed.contains(": Failure")
        || trimmed.contains("Error")
        || trimmed.contains("error:")
        || trimmed.contains("ERROR:")
        || trimmed.contains("Expected")
        || trimmed.starts_with("Actual:")
        || trimmed.starts_with("Which is:")
        || trimmed.starts_with("Value of:")
        || trimmed.starts_with("REQUIRE(")
        || trimmed.starts_with("CHECK(")
        || trimmed.starts_with("REQUIRE_FALSE(")
        || trimmed.contains("AddressSanitizer:")
        || trimmed.contains("UndefinedBehaviorSanitizer:")
        || trimmed.contains("terminate called")
        || trimmed.contains("Segmentation fault")
        || trimmed.starts_with("Signal ")
}

fn observe_ctest_detail(
    location: &mut Option<String>,
    error: &mut String,
    excerpt: &mut Vec<String>,
    after_expansion: &mut bool,
    trimmed: &str,
) {
    if location.is_none()
        && trimmed.contains(':')
        && let Some(cap) = CTEST_FILE_LOC.captures(trimmed)
    {
        *location = Some(cap[1].to_owned());
    }
    if *after_expansion {
        *after_expansion = false;
        if !trimmed.is_empty() && excerpt.len() < MAX_EXCERPT {
            excerpt.push(short(trimmed, 200));
        }
        return;
    }
    if trimmed == "with expansion:" {
        *after_expansion = true;
        return;
    }
    if is_ctest_diagnostic_line(trimmed) {
        if error.is_empty() || error == "Failed" || error.starts_with("Exception") {
            *error = short(trimmed, 220);
        } else if excerpt.len() < MAX_EXCERPT {
            excerpt.push(short(trimmed, 200));
        }
    }
}

fn is_ctest_test_header(trimmed: &str) -> bool {
    trimmed
        .strip_prefix("test ")
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

impl CtestScan {
    fn observe(&mut self, line: &str, n: usize, stream: Stream) {
        let trimmed = line.trim();
        let idx = stream as usize;
        if trimmed.is_empty() {
            return;
        }
        if self.last_stream.is_some_and(|prev| prev != stream) {
            self.in_failed_list = false;
            self.open = None;
        }
        self.last_stream = Some(stream);
        if self.open.as_ref().is_some_and(|o| o.stream != stream) {
            self.open = None;
        }

        if trimmed.starts_with("Test project ")
            || trimmed.starts_with("Start ")
            || trimmed == "Errors while running CTest"
            || trimmed.starts_with("Output from these tests are in:")
            || trimmed.starts_with("Use \"--rerun-failed")
            || trimmed.starts_with("Constructing a list of tests")
            || trimmed.starts_with("Done constructing a list of tests")
            || trimmed.starts_with("Updating test list for fixtures")
            || trimmed.starts_with("Added ")
            || trimmed.starts_with("Checking test dependency graph")
            || is_ctest_test_header(trimmed)
        {
            self.open = None;
            if trimmed == "Errors while running CTest" && stream == Stream::Stderr {
                self.has_test_stderr = true;
            }
            return;
        }

        if trimmed == "The following tests FAILED:" {
            self.open = None;
            self.in_failed_list = true;
            return;
        }

        // `85% tests passed, 3 tests failed out of 20`
        if trimmed.contains("% tests passed,")
            && let Some(cap) = CTEST_TOTAL.captures(trimmed)
        {
            self.open = None;
            self.in_failed_list = false;
            self.saw_total = true;
            self.reported_failed = cap[1].parse::<usize>().unwrap_or(0);
            self.totals.push(short(trimmed, 220));
            return;
        }

        if trimmed.starts_with("Total Test time (real)") {
            self.open = None;
            self.totals.push(short(trimmed, 220));
            return;
        }

        // ` 1/20 Test  #1: test_math .......   Passed   0.01 sec`
        // ` 3/20 Test  #3: test_parse ......***Failed   0.15 sec`
        if line.contains(" Test ")
            && let Some(cap) = CTEST_RESULT.captures(line)
        {
            self.open = None;
            self.in_failed_list = false;
            let num = cap[1].to_owned();
            let name = cap[2].to_owned();
            let status = cap[3].trim();
            if status == "Passed" {
                if let Some(buf) = self.verbose_buf.remove(&num) {
                    self.passed[buf.stream as usize].extend(buf.first, buf.last);
                }
                self.passed[idx].add(n);
                return;
            }
            if status.starts_with("***Skipped") {
                self.verbose_buf.remove(&num);
                return;
            }
            let status_clean = status.trim_start_matches('*').trim();
            let mut f = RawFailure::new(name, stream, n);
            f.error = short(status_clean, 220);
            if let Some(buf) = self.verbose_buf.remove(&num) {
                if buf.stream == stream {
                    f.start = buf.first.min(n);
                    f.end = buf.last.max(n);
                }
                if buf.location.is_some() {
                    f.location = buf.location;
                }
                if !buf.error.is_empty() {
                    f.error = buf.error;
                }
                f.excerpt = buf.excerpt;
            }
            if let Some(index) = push_failure_bounded(&mut self.failures, &mut self.overflowed, f) {
                self.by_num.insert(num, index);
                self.open = Some(CtestOpen {
                    index,
                    stream,
                    after_expansion: false,
                });
            }
            return;
        }

        // `ctest -V` verbose per-test output lines (`19: Test command: ...`, `19: Assertion ...`).
        if self.open.is_none()
            && !self.in_failed_list
            && trimmed.as_bytes().first().is_some_and(u8::is_ascii_digit)
            && trimmed.contains(": ")
            && let Some(cap) = CTEST_VERBOSE_LINE.captures(trimmed)
        {
            let num = cap[1].to_owned();
            let body = cap[2].trim();
            if self.verbose_buf.len() < MAX_ACTIVE_TESTS || self.verbose_buf.contains_key(&num) {
                let buf = self
                    .verbose_buf
                    .entry(num)
                    .or_insert_with(|| CtestVerboseBuf {
                        stream,
                        first: n,
                        last: n,
                        location: None,
                        error: String::new(),
                        excerpt: Vec::new(),
                        after_expansion: false,
                    });
                buf.last = n;
                if !body.starts_with("Test command:")
                    && !body.starts_with("Working Directory:")
                    && !body.starts_with("Test timeout computed to be:")
                    && !body.starts_with("Test #")
                {
                    observe_ctest_detail(
                        &mut buf.location,
                        &mut buf.error,
                        &mut buf.excerpt,
                        &mut buf.after_expansion,
                        body,
                    );
                }
            }
            return;
        }

        // Reconcile `The following tests FAILED:` summary list (`  3 - test_parse (Failed)`).
        if self.in_failed_list
            && let Some(cap) = CTEST_FAILED_LIST.captures(line)
        {
            let num = &cap[1];
            let name = cap[2].to_owned();
            let reason = cap[3].trim();
            if let Some(&existing_idx) = self.by_num.get(num) {
                let f = &mut self.failures[existing_idx];
                if f.error.is_empty() || f.error == "Failed" {
                    f.error = short(reason, 220);
                }
            } else {
                let mut f = RawFailure::new(name, stream, n);
                f.error = short(reason, 220);
                f.detailed = false;
                if let Some(index) =
                    push_failure_bounded(&mut self.failures, &mut self.overflowed, f)
                {
                    self.by_num.insert(num.to_owned(), index);
                }
            }
            return;
        }

        // Captured `--output-on-failure` output right after `***Failed`.
        if let Some(open) = self.open.as_mut() {
            let f = &mut self.failures[open.index];
            f.end = n;
            observe_ctest_detail(
                &mut f.location,
                &mut f.error,
                &mut f.excerpt,
                &mut open.after_expansion,
                trimmed,
            );
            return;
        }

        self.other[idx].observe(line, n);
    }

    fn finish(self) -> Option<ParsedReport> {
        if !self.saw_total {
            return None;
        }
        let passed = passed_summaries(&self.passed, "ctest: ", "passed test(s)");
        Some(ParsedReport::build(
            self.failures,
            passed,
            self.totals,
            &self.other,
            self.has_test_stderr,
            (
                self.reported_failed > 0,
                self.reported_failed,
                self.reported_failed == 0,
                self.overflowed,
            ),
        ))
    }
}

// ---------------------------------------------------------------------------
// 9. Elixir `mix test` Scanner
// ---------------------------------------------------------------------------

struct MixOpen {
    index: usize,
    stream: Stream,
    in_stacktrace: bool,
    recorded_stacktrace: bool,
    pending_field: Option<&'static str>,
}

#[derive(Default)]
struct MixScan {
    failures: Vec<RawFailure>,
    open: Option<MixOpen>,
    saw_total: bool,
    reported_failures: usize,
    has_test_stderr: bool,
    passed: [LineRange; 2],
    totals: Vec<String>,
    other: [Other; 2],
    overflowed: bool,
}

fn is_mix_runtime_frame(trimmed: &str) -> bool {
    trimmed.starts_with("(elixir ")
        || trimmed.starts_with("(ex_unit ")
        || trimmed.starts_with("(stdlib ")
        || trimmed.starts_with("(kernel ")
        || trimmed.contains("erlang.erl:")
}

fn mix_field_prefix(trimmed: &str) -> Option<&'static str> {
    [
        "code:",
        "left:",
        "right:",
        "lhs:",
        "rhs:",
        "arguments:",
        "diff:",
    ]
    .into_iter()
    .find(|&field| trimmed.starts_with(field))
}

impl MixScan {
    fn observe(&mut self, line: &str, n: usize, stream: Stream) {
        let trimmed = line.trim();
        let idx = stream as usize;
        if trimmed.is_empty() {
            return;
        }
        if self.open.as_ref().is_some_and(|o| o.stream != stream) {
            self.open = None;
        }

        // Header / footer chatter.
        if trimmed.starts_with("Running ExUnit with seed:")
            || trimmed.starts_with("Excluded tags:")
            || trimmed.starts_with("Excluding tags:")
            || trimmed.starts_with("Including tags:")
            || trimmed.starts_with("Compiling ")
            || trimmed.starts_with("Generated ")
            || trimmed.starts_with("Randomized with seed ")
        {
            return;
        }
        if trimmed.starts_with("Finished in ") {
            self.open = None;
            self.totals.push(short(trimmed, 220));
            return;
        }

        // Totals: `42 tests, 2 failures` or `3 doctests, 42 tests, 2 failures, 1 skipped`
        if !line.starts_with(' ')
            && trimmed.contains("failure")
            && let Some(cap) = MIX_TOTAL.captures(trimmed)
        {
            self.open = None;
            self.saw_total = true;
            self.reported_failures = self
                .reported_failures
                .saturating_add(cap[2].parse::<usize>().unwrap_or(0));
            self.totals.push(short(trimmed, 220));
            return;
        }

        // Failure block header: `  1) test creates order (MyApp.OrderTest)`
        if !line.starts_with("     ")
            && trimmed.as_bytes().first().is_some_and(u8::is_ascii_digit)
            && trimmed.contains(") ")
            && let Some(cap) = MIX_FAILURE_HEADER.captures(line)
            && (cap[2].starts_with("test ")
                || cap[2].starts_with("doctest ")
                || cap[2].starts_with("property ")
                || cap[2].contains("failure on setup")
                || cap[2].ends_with(')'))
        {
            self.open = None;
            let f = RawFailure::new(cap[2].trim().to_owned(), stream, n);
            if let Some(index) = push_failure_bounded(&mut self.failures, &mut self.overflowed, f) {
                self.open = Some(MixOpen {
                    index,
                    stream,
                    in_stacktrace: false,
                    recorded_stacktrace: false,
                    pending_field: None,
                });
            }
            return;
        }

        // Inside an open Mix failure block.
        if let Some(open) = self.open.as_mut() {
            if line.starts_with([' ', '\t']) {
                let f = &mut self.failures[open.index];
                f.end = n;
                if trimmed == "stacktrace:" {
                    open.in_stacktrace = true;
                    open.pending_field = None;
                    return;
                }
                if open.in_stacktrace {
                    if !is_mix_runtime_frame(trimmed) {
                        if f.location.is_none()
                            && let Some(cap) = MIX_INLINE_LOC.captures(trimmed)
                        {
                            f.location = Some(cap[1].to_owned());
                        }
                        if !open.recorded_stacktrace && f.excerpt.len() < MAX_EXCERPT {
                            open.recorded_stacktrace = true;
                            f.excerpt
                                .push(short(&format!("stacktrace: {trimmed}"), 200));
                        }
                    }
                    return;
                }
                if f.location.is_none() && MIX_LOC.is_match(trimmed) && !trimmed.contains(' ') {
                    f.location = Some(trimmed.to_owned());
                    return;
                }
                if f.error.is_empty() {
                    f.error = short(trimmed, 220);
                } else if let Some(field) = mix_field_prefix(trimmed) {
                    let rest = trimmed[field.len()..].trim();
                    if rest.is_empty() {
                        open.pending_field = Some(field);
                    } else {
                        open.pending_field = None;
                        if f.excerpt.len() < MAX_EXCERPT {
                            f.excerpt.push(short(trimmed, 200));
                        }
                    }
                } else if let Some(field) = open.pending_field.take()
                    && f.excerpt.len() < MAX_EXCERPT
                {
                    f.excerpt.push(short(&format!("{field} {trimmed}"), 200));
                }
                return;
            }
            self.open = None;
        }

        // Dot progress (`....*..`), `--trace` module headers (`MyApp.OrderTest [test/...exs]`),
        // or `--trace` passing/excluded lines (`  * test foo (1.2ms) [L#1]`).
        if trimmed.bytes().all(|b| matches!(b, b'.' | b'*'))
            || (line.starts_with("  * ")
                && (trimmed.contains("ms)")
                    || trimmed.contains("(excluded)")
                    || trimmed.contains("(skipped)")))
            || (!line.starts_with(' ') && trimmed.ends_with(".exs]") && trimmed.contains(" ["))
        {
            self.passed[idx].add(n);
            return;
        }

        self.other[idx].observe(line, n);
    }

    fn finish(self) -> Option<ParsedReport> {
        if !self.saw_total {
            return None;
        }
        let passed = passed_summaries(&self.passed, "mix test: ", "passed/progress line(s)");
        Some(ParsedReport::build(
            self.failures,
            passed,
            self.totals,
            &self.other,
            self.has_test_stderr,
            (
                self.reported_failures > 0,
                self.reported_failures,
                self.reported_failures == 0,
                self.overflowed,
            ),
        ))
    }
}

// ---------------------------------------------------------------------------
// 10. Deno `deno test` Scanner
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum DenoSection {
    #[default]
    Progress,
    Errors,
    Failures,
}

struct DenoOpen {
    index: usize,
    stream: Stream,
    has_stack_loc: bool,
}

#[derive(Default)]
struct DenoScan {
    section: DenoSection,
    last_stream: Option<Stream>,
    failures: Vec<RawFailure>,
    seen_names: HashSet<String>,
    open: Option<DenoOpen>,
    saw_total: bool,
    reported_ok: bool,
    reported_failed_count: usize,
    reported_failed_banner: bool,
    has_test_stderr: bool,
    passed: [LineRange; 2],
    totals: Vec<String>,
    other: [Other; 2],
    overflowed: bool,
}

impl DenoScan {
    fn observe(&mut self, line: &str, n: usize, stream: Stream) {
        let trimmed = line.trim();
        let idx = stream as usize;
        if trimmed.is_empty() {
            return;
        }
        if self.last_stream.is_some_and(|prev| prev != stream) {
            self.section = DenoSection::Progress;
            self.open = None;
        }
        self.last_stream = Some(stream);
        if self.open.as_ref().is_some_and(|o| o.stream != stream) {
            self.open = None;
        }

        // Final totals line: `ok | 42 passed | 0 failed (125ms)` or `FAILED | ...`
        if (trimmed.starts_with("ok") || trimmed.starts_with("FAILED"))
            && let Some(cap) = DENO_TOTAL.captures(trimmed)
        {
            self.open = None;
            self.section = DenoSection::Progress;
            self.saw_total = true;
            self.reported_failed_count = cap[3].parse::<usize>().unwrap_or(0);
            if &cap[1] == "ok" && self.reported_failed_count == 0 {
                self.reported_ok = true;
            } else {
                self.reported_failed_banner = true;
            }
            self.totals.push(short(trimmed, 220));
            return;
        }

        if trimmed == "ERRORS" {
            self.open = None;
            self.section = DenoSection::Errors;
            return;
        }
        if trimmed == "FAILURES" {
            self.open = None;
            self.section = DenoSection::Failures;
            return;
        }

        match self.section {
            DenoSection::Errors => {
                // Header: `test_name => ./tests/a_test.ts:14:6`
                if !line.starts_with([' ', '\t'])
                    && let Some((name, loc)) = trimmed.split_once(" => ")
                    && !name.trim().is_empty()
                    && !loc.trim().is_empty()
                {
                    self.open = None;
                    let test_name = name.trim().to_owned();
                    self.seen_names.insert(test_name.clone());
                    let mut f = RawFailure::new(test_name, stream, n);
                    let loc = loc.trim();
                    if !loc.starts_with("<anonymous>") {
                        f.location = Some(loc.to_owned());
                    }
                    if let Some(index) =
                        push_failure_bounded(&mut self.failures, &mut self.overflowed, f)
                    {
                        self.open = Some(DenoOpen {
                            index,
                            stream,
                            has_stack_loc: false,
                        });
                    }
                    return;
                }
                if let Some(open) = self.open.as_mut() {
                    let f = &mut self.failures[open.index];
                    f.end = n;
                    if trimmed.starts_with("at ") {
                        if !open.has_stack_loc
                            && let Some(cap) = DENO_FILE_LOC.captures(trimmed)
                        {
                            let loc = cap[1].to_owned();
                            if !is_deno_external_path(&loc) {
                                f.location = Some(loc);
                                open.has_stack_loc = true;
                            }
                        }
                        return;
                    }
                    // Skip decorative diff headers / caret pointers / throw line.
                    if trimmed == "[Diff] Actual / Expected"
                        || trimmed.chars().all(|c| c == '^' || c == '~')
                        || trimmed.starts_with("throw new ")
                    {
                        return;
                    }
                    if f.error.is_empty() {
                        let clean = trimmed.strip_prefix("error: ").unwrap_or(trimmed);
                        f.error = short(clean, 220);
                    } else if (trimmed.starts_with('-') || trimmed.starts_with('+'))
                        && f.excerpt.len() < MAX_EXCERPT
                    {
                        f.excerpt.push(short(trimmed, 200));
                    }
                    return;
                }
            }
            DenoSection::Failures => {
                // Summary repeat `test_name => file:line:col` after `ERRORS`.
                if let Some((name, loc)) = trimmed.split_once(" => ") {
                    let test_name = name.trim().to_owned();
                    if !test_name.is_empty() && !self.seen_names.contains(&test_name) {
                        self.seen_names.insert(test_name.clone());
                        let mut f = RawFailure::new(test_name, stream, n);
                        f.detailed = false;
                        if !loc.trim().starts_with("<anonymous>") {
                            f.location = Some(loc.trim().to_owned());
                        }
                        push_failure_bounded(&mut self.failures, &mut self.overflowed, f);
                    }
                    return;
                }
            }
            DenoSection::Progress => {
                if trimmed.starts_with("Check ")
                    || trimmed.starts_with("running ")
                    || trimmed.starts_with("------- output")
                    || trimmed.starts_with("----- output end")
                {
                    if trimmed.starts_with("Check ") && stream == Stream::Stderr {
                        self.has_test_stderr = true;
                    }
                    return;
                }
                if trimmed.contains(" ... ok ")
                    || trimmed.ends_with(" ... ok")
                    || trimmed.contains(" ... ignored ")
                {
                    self.passed[idx].add(n);
                    return;
                }
                if trimmed.contains(" ... FAILED ") || trimmed.ends_with(" ... FAILED") {
                    return;
                }
            }
        }

        self.other[idx].observe(line, n);
    }

    fn finish(self) -> Option<ParsedReport> {
        if !self.saw_total {
            return None;
        }
        let passed = passed_summaries(&self.passed, "deno test: ", "passed/ignored test(s)");
        Some(ParsedReport::build(
            self.failures,
            passed,
            self.totals,
            &self.other,
            self.has_test_stderr,
            (
                self.reported_failed_banner || self.reported_failed_count > 0,
                self.reported_failed_count,
                self.reported_ok,
                self.overflowed,
            ),
        ))
    }
}

// ---------------------------------------------------------------------------
// 11. Flutter & Dart (`flutter test` / `dart test`) Scanner
// ---------------------------------------------------------------------------

struct DartOpen {
    index: usize,
    stream: Stream,
}

struct DartPendingException {
    stream: Stream,
    start: usize,
    end: usize,
    active: bool,
    in_description: bool,
    error: String,
    fallback: String,
    location: Option<String>,
    excerpt: Vec<String>,
    first_line: String,
    last_line: String,
}

#[derive(Default)]
struct DartTestScan {
    failures: Vec<RawFailure>,
    open: Option<DartOpen>,
    pending_exception: Option<DartPendingException>,
    saw_total: bool,
    reported_ok: bool,
    reported_failed_count: usize,
    reported_failed_banner: bool,
    has_test_stderr: bool,
    passed: [LineRange; 2],
    totals: Vec<String>,
    other: [Other; 2],
    overflowed: bool,
}

impl DartTestScan {
    fn observe(&mut self, line: &str, n: usize, stream: Stream) {
        if line.contains('\r') {
            for seg in line.split('\r') {
                if !seg.trim().is_empty() {
                    self.observe_segment(seg, n, stream);
                }
            }
            return;
        }
        self.observe_segment(line, n, stream);
    }

    fn flush_pending_exception(&mut self) {
        if let Some(exc) = self.pending_exception.take() {
            let other = &mut self.other[exc.stream as usize];
            other.observe(&exc.first_line, exc.start);
            if exc.end > exc.start {
                other.observe(&exc.last_line, exc.end);
            }
        }
    }

    fn observe_segment(&mut self, line: &str, n: usize, stream: Stream) {
        let trimmed = line.trim();
        let idx = stream as usize;
        if trimmed.is_empty() {
            return;
        }
        if self.open.as_ref().is_some_and(|o| o.stream != stream) {
            self.open = None;
        }

        // Flutter widget test exception banner printed before the `[E]` line.
        if is_flutter_exception_header(trimmed) {
            self.open = None;
            if let Some(exc) = self.pending_exception.as_mut()
                && exc.stream == stream
            {
                exc.active = true;
                exc.in_description = false;
                exc.end = n;
                exc.last_line = line.to_owned();
                return;
            }
            self.flush_pending_exception();
            self.pending_exception = Some(DartPendingException {
                stream,
                start: n,
                end: n,
                active: true,
                in_description: false,
                error: String::new(),
                fallback: String::new(),
                location: None,
                excerpt: Vec::new(),
                first_line: line.to_owned(),
                last_line: line.to_owned(),
            });
            return;
        }

        if let Some(exc) = self.pending_exception.as_mut()
            && exc.active
            && exc.stream == stream
        {
            exc.end = n;
            exc.last_line = line.to_owned();
            if is_flutter_exception_border(trimmed) {
                exc.active = false;
                exc.in_description = false;
                if exc.error.is_empty() && !exc.fallback.is_empty() {
                    exc.error = exc.fallback.clone();
                }
                return;
            }
            if trimmed == "The test description was:" {
                exc.in_description = true;
                return;
            }
            if exc.in_description || trimmed == "When the exception was thrown, this was the stack:"
            {
                return;
            }
            if trimmed.starts_with("The following ") && trimmed.ends_with(':') {
                if exc.fallback.is_empty() {
                    exc.fallback = short(trimmed, 220);
                }
                return;
            }
            observe_dart_detail(&mut exc.error, &mut exc.location, &mut exc.excerpt, trimmed);
            return;
        }

        // Timestamped `package:test` / `flutter test` progress, failure, and summary lines.
        if trimmed.as_bytes().first().is_some_and(u8::is_ascii_digit)
            && trimmed.contains(" +")
            && let Some(cap) = DART_TEST_LINE.captures(trimmed)
        {
            let failed_count = cap
                .get(4)
                .and_then(|m| m.as_str().parse::<usize>().ok())
                .unwrap_or(0);
            let rest = cap[5].trim();
            if stream == Stream::Stderr {
                self.has_test_stderr = true;
            }

            if matches!(
                rest,
                "All tests passed!" | "All tests skipped." | "No tests ran."
            ) {
                self.open = None;
                self.flush_pending_exception();
                self.saw_total = true;
                self.reported_failed_count = self.reported_failed_count.max(failed_count);
                if failed_count == 0 && rest != "No tests ran." {
                    self.reported_ok = true;
                } else if failed_count > 0 {
                    self.reported_failed_banner = true;
                }
                self.totals.push(short(trimmed, 220));
                return;
            }

            if rest == "Some tests failed." || rest.starts_with("Some tests failed.") {
                self.open = None;
                self.flush_pending_exception();
                self.saw_total = true;
                self.reported_failed_count = self.reported_failed_count.max(failed_count);
                self.reported_failed_banner = true;
                self.totals.push(short(trimmed, 220));
                return;
            }

            if let Some(test_name) = rest.strip_suffix(" [E]") {
                self.open = None;
                self.reported_failed_count = self.reported_failed_count.max(failed_count);
                let mut f = RawFailure::new(test_name.trim().to_owned(), stream, n);
                if let Some(exc) = self.pending_exception.take() {
                    if exc.stream == stream && !exc.active {
                        f.start = exc.start;
                        f.error = exc.error;
                        f.location = exc.location;
                        f.excerpt = exc.excerpt;
                    } else {
                        self.pending_exception = Some(exc);
                        self.flush_pending_exception();
                    }
                }
                if let Some(index) =
                    push_failure_bounded(&mut self.failures, &mut self.overflowed, f)
                {
                    self.open = Some(DartOpen { index, stream });
                }
                return;
            }

            // Normal progress / passing / loading line.
            self.open = None;
            self.flush_pending_exception();
            self.reported_failed_count = self.reported_failed_count.max(failed_count);
            self.passed[idx].add(n);
            return;
        }

        if is_dart_test_boilerplate(trimmed) {
            return;
        }

        if let Some(open) = self.open.as_mut() {
            let f = &mut self.failures[open.index];
            f.end = n;
            observe_dart_detail(&mut f.error, &mut f.location, &mut f.excerpt, trimmed);
            return;
        }

        self.other[idx].observe(line, n);
    }

    fn finish(mut self) -> Option<ParsedReport> {
        self.flush_pending_exception();
        if !self.saw_total {
            return None;
        }
        for f in &mut self.failures {
            if f.error == "Test failed. See exception logs above."
                && f.location.is_none()
                && f.excerpt.is_empty()
            {
                f.key = format!("test:{}", f.test);
            }
        }
        let passed = passed_summaries(&self.passed, "dart test: ", "progress/pass line(s)");
        Some(ParsedReport::build(
            self.failures,
            passed,
            self.totals,
            &self.other,
            self.has_test_stderr,
            (
                self.reported_failed_banner || self.reported_failed_count > 0,
                self.reported_failed_count,
                self.reported_ok,
                self.overflowed,
            ),
        ))
    }
}

fn strip_file_uri(path: &str) -> &str {
    match path.strip_prefix("file://") {
        Some(rest)
            if rest.len() >= 3
                && rest.as_bytes()[0] == b'/'
                && rest.as_bytes()[1].is_ascii_alphabetic()
                && rest.as_bytes()[2] == b':' =>
        {
            &rest[1..]
        }
        Some(rest) => rest,
        None => path,
    }
}

fn is_dart_framework_frame(path: &str) -> bool {
    path.starts_with("dart:")
        || path == "package:matcher"
        || path.starts_with("package:matcher/")
        || path == "package:test"
        || path.starts_with("package:test/")
        || path == "package:test_api"
        || path.starts_with("package:test_api/")
        || path == "package:test_core"
        || path.starts_with("package:test_core/")
        || path == "package:flutter_test"
        || path.starts_with("package:flutter_test/")
        || path == "package:flutter"
        || path.starts_with("package:flutter/")
        || path.starts_with("package:stack_trace")
        || path.starts_with("package:fake_async")
}

fn is_flutter_exception_header(trimmed: &str) -> bool {
    trimmed.starts_with('═') && trimmed.contains("EXCEPTION CAUGHT BY ")
}

fn is_flutter_exception_border(trimmed: &str) -> bool {
    trimmed.chars().count() >= 10 && trimmed.chars().all(|c| c == '═')
}

fn is_dart_test_boilerplate(trimmed: &str) -> bool {
    trimmed.starts_with("Running \"flutter pub get\" in ")
        || trimmed.starts_with("Consider enabling the flag chain-stack-traces")
        || trimmed.starts_with("For example, 'dart test --chain-stack-traces'")
        || trimmed.starts_with("For example, 'flutter test --chain-stack-traces'")
}

fn observe_dart_detail(
    error: &mut String,
    location: &mut Option<String>,
    excerpt: &mut Vec<String>,
    trimmed: &str,
) {
    if trimmed.starts_with("To run this test again:")
        || trimmed.starts_with("The test description was:")
        || trimmed == "<asynchronous suspension>"
        || trimmed.chars().all(|c| matches!(c, '^' | '~' | '═'))
    {
        return;
    }
    if trimmed.starts_with('#')
        && let Some(cap) = DART_VM_FRAME.captures(trimmed)
    {
        let raw_loc = &cap[1];
        if location.is_none() && !is_dart_framework_frame(raw_loc) {
            *location = Some(strip_file_uri(raw_loc).to_owned());
        }
        return;
    }
    if trimmed.starts_with('#')
        && trimmed[1..].starts_with(|c: char| c.is_ascii_digit())
        && trimmed.contains(" (")
    {
        return;
    }
    if trimmed.contains(".dart ")
        && let Some(cap) = DART_TERSE_FRAME_LOC.captures(trimmed)
    {
        let path = &cap[1];
        if location.is_none() && !is_dart_framework_frame(path) {
            *location = Some(format!("{}:{}", strip_file_uri(path), &cap[2]));
        }
        return;
    }
    if (trimmed.starts_with("package:") || trimmed.starts_with("dart:"))
        && DART_TERSE_FRAME_PKG.is_match(trimmed)
    {
        return;
    }
    if trimmed == "Test failed. See exception logs above." {
        if error.is_empty() {
            *error = trimmed.to_owned();
        }
        return;
    }
    if trimmed.starts_with("Expected:") {
        if error.is_empty() || error == "Test failed. See exception logs above." {
            *error = short(trimmed, 220);
        } else if !excerpt.iter().any(|l| l.starts_with("Which:")) && excerpt.len() < MAX_EXCERPT {
            // Skip duplicate inner `Expected:` re-printed inside `Which: is different.`
            excerpt.push(short(trimmed, 200));
        }
        return;
    }
    if trimmed.starts_with("Actual:") {
        if error.starts_with("Expected:")
            && !error.contains("Actual:")
            && error.len() + trimmed.len() + 2 <= 220
        {
            let combined = format!("{error}, {trimmed}");
            *error = combined;
        } else if error.is_empty() || error == "Test failed. See exception logs above." {
            *error = short(trimmed, 220);
        } else if !excerpt.iter().any(|l| l.starts_with("Which:")) && excerpt.len() < MAX_EXCERPT {
            excerpt.push(short(trimmed, 200));
        }
        return;
    }
    if trimmed.starts_with("Which:") {
        if excerpt.len() < MAX_EXCERPT {
            excerpt.push(short(trimmed, 200));
        } else if !excerpt.iter().any(|l| l.starts_with("Which:"))
            && let Some(last) = excerpt.last_mut()
        {
            *last = short(trimmed, 200);
        }
        return;
    }
    if (trimmed.starts_with("Differ at offset ")
        || trimmed.starts_with("at location ")
        || trimmed.starts_with("at ['"))
        && excerpt.iter().any(|l| l.starts_with("Which:"))
        && excerpt.len() < MAX_EXCERPT
    {
        excerpt.push(short(trimmed, 200));
        return;
    }
    if location.is_none()
        && trimmed.contains(".dart:")
        && let Some(cap) = DART_INLINE_LOC.captures(trimmed)
        && !is_dart_framework_frame(&cap[1])
    {
        *location = Some(strip_file_uri(&cap[1]).to_owned());
    }
    if error.is_empty() || error == "Test failed. See exception logs above." {
        *error = short(trimmed, 220);
    } else if excerpt.len() < MAX_EXCERPT
        && (error.starts_with("Failed to load ")
            || is_assertion_excerpt(trimmed)
            || trimmed.contains("Error:")
            || trimmed.contains("Exception:"))
    {
        excerpt.push(short(trimmed, 200));
    }
}

// ---------------------------------------------------------------------------
// 12. Bazel `bazel test` Scanner
// ---------------------------------------------------------------------------

const BAZEL_OUTPUT_BUFFER_LIMIT: usize = 256;

struct BazelCapturedOutput {
    stream: Stream,
    start: usize,
    end: usize,
    error: String,
    location: Option<String>,
    excerpt: Vec<String>,
}

struct BazelOpenOutput {
    target: String,
    captured: BazelCapturedOutput,
}

#[derive(Default)]
struct BazelScan {
    failures: Vec<RawFailure>,
    failure_by_target: HashMap<String, usize>,
    has_inline_cause: HashSet<usize>,
    open_output: Option<BazelOpenOutput>,
    buffered_outputs: HashMap<String, BazelCapturedOutput>,
    /// Recent build compiler errors before `Target //pkg:test failed to build`.
    pending_build_errors: Vec<(Stream, usize, String)>,
    build_fail_notes: HashMap<String, BazelCapturedOutput>,
    open_summary_target: Option<(usize, Stream)>,
    passed_range: [LineRange; 2],
    progress_range: [LineRange; 2],
    passed_count: usize,
    cached_passed_count: usize,
    failed_count: usize,
    flaky_count: usize,
    skipped_count: usize,
    reported_passed: usize,
    reported_failed: usize,
    reported_flaky: usize,
    reported_skipped: usize,
    build_completed_failed: usize,
    saw_executed: bool,
    saw_build_completed: bool,
    saw_build_failed: bool,
    saw_result_line: bool,
    has_test_stderr: bool,
    totals: Vec<String>,
    other: [Other; 2],
    overflowed: bool,
}

impl BazelScan {
    fn observe(&mut self, line: &str, n: usize, stream: Stream) {
        let trimmed = line.trim();
        let idx = stream as usize;

        // Handle active `==================== Test output for <target>:` block.
        if let Some(open) = self.open_output.as_mut() {
            if open.captured.stream == stream {
                if trimmed.len() >= 10 && trimmed.bytes().all(|b| b == b'=') {
                    open.captured.end = n;
                    let finished = self.open_output.take().unwrap();
                    self.store_test_output(finished.target, finished.captured);
                    return;
                }
                if !trimmed.is_empty() {
                    open.captured.end = n;
                    observe_bazel_inline_line(&mut open.captured, trimmed);
                }
                return;
            }
            // Stream switched before closing banner.
            let finished = self.open_output.take().unwrap();
            self.store_test_output(finished.target, finished.captured);
        }

        if trimmed.is_empty() {
            self.open_summary_target = None;
            return;
        }
        if self.open_summary_target.is_some_and(|(_, s)| s != stream) {
            self.open_summary_target = None;
        }

        // Start of `--test_output=errors` / `--test_output=all` block.
        if trimmed.starts_with("==========")
            && let Some(cap) = BAZEL_TEST_OUTPUT_START.captures(trimmed)
        {
            self.open_summary_target = None;
            if stream == Stream::Stderr {
                self.has_test_stderr = true;
            }
            self.open_output = Some(BazelOpenOutput {
                target: cap[1].trim().to_owned(),
                captured: BazelCapturedOutput {
                    stream,
                    start: n,
                    end: n,
                    error: String::new(),
                    location: None,
                    excerpt: Vec::new(),
                },
            });
            return;
        }

        // Indented continuation under a `FAILED` / `TIMEOUT` / `FLAKY` summary entry
        // (test log paths, attempt stats, `--test_summary=testcase` lines).
        if let Some((f_idx, _)) = self.open_summary_target {
            if line.starts_with([' ', '\t']) {
                let f = &mut self.failures[f_idx];
                // Only advance `end` if the failure points to this summary block
                // (not an earlier inline `Test output for` block on another range).
                if !self.has_inline_cause.contains(&f_idx) && f.stream == stream {
                    f.end = n;
                }
                if looks_like_bazel_log_path(trimmed) {
                    let log_note = format!("log: {}", short(trimmed, 240));
                    if !f.excerpt.contains(&log_note) {
                        if f.excerpt.len() >= 3 {
                            f.excerpt.truncate(2);
                        }
                        f.excerpt.push(log_note);
                    }
                } else if (trimmed.starts_with("FAILED:")
                    || trimmed.starts_with("ERROR:")
                    || trimmed.starts_with("TIMEOUT:"))
                    && f.excerpt.len() < MAX_EXCERPT
                {
                    f.excerpt.push(short(trimmed, 200));
                }
                return;
            }
            self.open_summary_target = None;
        }

        // Final Bazel test summary line:
        // `Executed 118 out of 120 tests: 118 tests pass and 2 fail locally.`
        if trimmed.starts_with("Executed ")
            && let Some(cap) = BAZEL_EXECUTED.captures(trimmed)
        {
            self.saw_executed = true;
            if stream == Stream::Stderr {
                self.has_test_stderr = true;
            }
            let detail = &cap[3];
            if let Some(m) = BAZEL_EXECUTED_PASS.captures(detail) {
                self.reported_passed += m[1].parse::<usize>().unwrap_or(0);
            }
            for m in BAZEL_EXECUTED_FAIL.captures_iter(detail) {
                self.reported_failed += m[1].parse::<usize>().unwrap_or(0);
            }
            if let Some(m) = BAZEL_EXECUTED_FLAKY.captures(detail) {
                self.reported_flaky += m[1].parse::<usize>().unwrap_or(0);
            }
            if let Some(m) = BAZEL_EXECUTED_SKIPPED.captures(detail) {
                self.reported_skipped += m[1].parse::<usize>().unwrap_or(0);
            }
            self.totals.push(short(trimmed, 220));
            return;
        }

        // Per-target summary table line:
        // `//services/auth:token_test   (cached) PASSED in 0.2s`
        // `//services/orders:checkout_test       FAILED in 1.4s`
        if (trimmed.starts_with("//") || trimmed.starts_with('@'))
            && let Some(cap) = BAZEL_RESULT_LINE.captures(trimmed)
        {
            self.saw_result_line = true;
            if stream == Stream::Stderr {
                self.has_test_stderr = true;
            }
            let target = cap[1].trim();
            let cached = cap.get(2).is_some();
            let status = &cap[3];
            let extra = cap.get(4).map_or("", |m| m.as_str().trim());
            match status {
                "PASSED" => {
                    self.passed_count += 1;
                    if cached {
                        self.cached_passed_count += 1;
                    }
                    self.passed_range[idx].add(n);
                    // Discard any `--test_output=all` buffer for a passing target.
                    if let Some(buf) = self.buffered_outputs.remove(target) {
                        self.passed_range[buf.stream as usize].add(buf.start);
                        self.passed_range[buf.stream as usize].add(buf.end);
                    }
                }
                "SKIPPED" | "NO STATUS" => {
                    self.skipped_count += 1;
                    self.passed_range[idx].add(n);
                }
                "FAILED" | "TIMEOUT" | "FLAKY" | "FAILED TO BUILD" | "INCOMPLETE" => {
                    let is_flaky = status == "FLAKY";
                    let status_text = if extra.is_empty() {
                        status.to_owned()
                    } else {
                        format!("{status} {extra}")
                    };
                    if let Some(&f_idx) = self.failure_by_target.get(target) {
                        let f = &mut self.failures[f_idx];
                        if !self.has_inline_cause.contains(&f_idx) {
                            f.error = short(&status_text, 220);
                            f.stream = stream;
                            f.start = n;
                            f.end = n;
                        }
                        self.open_summary_target = Some((f_idx, stream));
                    } else {
                        if is_flaky {
                            self.flaky_count += 1;
                        } else {
                            self.failed_count += 1;
                        }
                        let mut f = RawFailure::new(target.to_owned(), stream, n);
                        f.error = short(&status_text, 220);
                        if let Some(f_idx) =
                            push_failure_bounded(&mut self.failures, &mut self.overflowed, f)
                        {
                            self.failure_by_target.insert(target.to_owned(), f_idx);
                            if let Some(buf) = self.buffered_outputs.remove(target) {
                                self.apply_captured_output(f_idx, buf, &status_text);
                            }
                            self.open_summary_target = Some((f_idx, stream));
                        }
                    }
                }
                _ => {}
            }
            return;
        }

        // Streaming event during execution:
        // `FAIL: //services/orders:checkout_test (see /private/var/tmp/.../test.log)`
        // `FLAKY: //services/flaky:net_test (Attempt 1 of 3) (see /.../attempt_1.log)`
        if (trimmed.starts_with("FAIL:")
            || trimmed.starts_with("TIMEOUT:")
            || trimmed.starts_with("FLAKY:")
            || trimmed.starts_with("PASS:"))
            && let Some(cap) = BAZEL_STREAM_EVENT.captures(trimmed)
        {
            if stream == Stream::Stderr {
                self.has_test_stderr = true;
            }
            let kind = &cap[1];
            let target = cap[2].trim();
            if kind == "PASS" {
                self.progress_range[idx].add(n);
                return;
            }
            let log_path = extract_bazel_see_log(&cap[3]);
            if let Some(&f_idx) = self.failure_by_target.get(target) {
                if let Some(path) = log_path {
                    let log_note = format!("log: {}", short(path, 240));
                    let f = &mut self.failures[f_idx];
                    if f.excerpt.len() < MAX_EXCERPT && !f.excerpt.contains(&log_note) {
                        f.excerpt.push(log_note);
                    }
                }
            } else {
                if kind == "FLAKY" {
                    self.flaky_count += 1;
                } else {
                    self.failed_count += 1;
                }
                let mut f = RawFailure::new(target.to_owned(), stream, n);
                f.error = kind.to_owned();
                if let Some(path) = log_path {
                    f.excerpt.push(format!("log: {}", short(path, 240)));
                }
                if let Some(f_idx) =
                    push_failure_bounded(&mut self.failures, &mut self.overflowed, f)
                {
                    self.failure_by_target.insert(target.to_owned(), f_idx);
                    if let Some(buf) = self.buffered_outputs.remove(target) {
                        let status_text = kind.to_owned();
                        self.apply_captured_output(f_idx, buf, &status_text);
                    }
                }
            }
            return;
        }

        // `Target //services/billing:tax_test failed to build`: link preceding
        // compiler errors to this target so `FAILED TO BUILD` pins the compile cause.
        if trimmed.starts_with("Target ")
            && let Some(cap) = BAZEL_TARGET_FAILED_TO_BUILD.captures(trimmed)
        {
            if stream == Stream::Stderr {
                self.has_test_stderr = true;
            }
            let target = cap[1].trim().to_owned();
            let pending = std::mem::take(&mut self.pending_build_errors);
            let same_stream: Vec<(Stream, usize, String)> = pending
                .into_iter()
                .filter(|(s, _, _)| *s == stream)
                .collect();
            if let Some(first) = same_stream.first() {
                let mut captured = BazelCapturedOutput {
                    stream,
                    start: first.1,
                    end: n,
                    error: String::new(),
                    location: None,
                    excerpt: Vec::new(),
                };
                for (_, _, err_line) in &same_stream {
                    if captured.location.is_none()
                        && let Some(loc_cap) = BAZEL_INLINE_LOC.captures(err_line)
                    {
                        captured.location = Some(loc_cap[1].to_owned());
                    }
                    if captured.error.is_empty() && !err_line.starts_with("ERROR: ") {
                        captured.error = short(err_line, 220);
                    } else if captured.excerpt.len() < MAX_EXCERPT {
                        captured.excerpt.push(short(err_line, 200));
                    }
                }
                if captured.error.is_empty()
                    && let Some((_, _, first_line)) = same_stream.first()
                {
                    captured.error = short(first_line, 220);
                }
                self.build_fail_notes.insert(target, captured);
            }
            self.progress_range[idx].add(n);
            return;
        }

        // `FAILED: Build did NOT complete successfully`
        if trimmed.starts_with("FAILED: Build did NOT complete successfully") {
            self.saw_build_failed = true;
            if stream == Stream::Stderr {
                self.has_test_stderr = true;
            }
            self.progress_range[idx].add(n);
            return;
        }

        // `INFO: Build completed, 2 tests FAILED, 120 total actions`
        if trimmed.starts_with("INFO: Build completed") {
            self.saw_build_completed = true;
            if stream == Stream::Stderr {
                self.has_test_stderr = true;
            }
            if let Some(cap) = BAZEL_BUILD_FAILED_COUNT.captures(trimmed) {
                self.build_completed_failed = self
                    .build_completed_failed
                    .max(cap[1].parse::<usize>().unwrap_or(0));
            }
            self.progress_range[idx].add(n);
            return;
        }

        // Standard Bazel build / loading / analysis / progress chatter.
        if is_bazel_chatter(trimmed, line) {
            if stream == Stream::Stderr {
                self.has_test_stderr = true;
            }
            self.progress_range[idx].add(n);
            return;
        }

        // Capture build/compile error lines so `Target //pkg:test failed to build`
        // can attach them directly to its `FAILED TO BUILD` entry.
        if trimmed.starts_with("ERROR: ")
            || (BAZEL_INLINE_LOC.is_match(trimmed)
                && (trimmed.contains(": error:") || trimmed.contains("error[")))
        {
            if stream == Stream::Stderr {
                self.has_test_stderr = true;
            }
            if self.pending_build_errors.len() < 16 {
                self.pending_build_errors
                    .push((stream, n, trimmed.to_owned()));
            }
        }

        self.other[idx].observe(line, n);
    }

    fn store_test_output(&mut self, target: String, captured: BazelCapturedOutput) {
        if let Some(&f_idx) = self.failure_by_target.get(&target) {
            let status_text = self.failures[f_idx].error.clone();
            self.apply_captured_output(f_idx, captured, &status_text);
            return;
        }
        if self.buffered_outputs.len() < BAZEL_OUTPUT_BUFFER_LIMIT {
            self.buffered_outputs.insert(target, captured);
        }
    }

    fn apply_captured_output(
        &mut self,
        f_idx: usize,
        captured: BazelCapturedOutput,
        status_text: &str,
    ) {
        let f = &mut self.failures[f_idx];
        // Point directly to the inline `Test output for` block so log replay shows
        // the failure details immediately.
        f.stream = captured.stream;
        f.start = captured.start;
        f.end = captured.end;
        if let Some(loc) = captured.location {
            f.location = Some(loc);
        }
        if !captured.error.is_empty() {
            self.has_inline_cause.insert(f_idx);
            let existing_logs: Vec<String> = f
                .excerpt
                .iter()
                .filter(|e| e.starts_with("log: "))
                .cloned()
                .collect();
            let status_prefix = ["FAILED TO BUILD", "TIMEOUT", "FLAKY"]
                .into_iter()
                .find(|&p| status_text.starts_with(p));
            f.error = match status_prefix {
                Some(prefix) if !captured.error.contains(prefix) => {
                    short(&format!("{prefix}: {}", captured.error), 220)
                }
                _ => captured.error,
            };
            let mut merged = Vec::new();
            let inline_cap = if existing_logs.is_empty() { 3 } else { 2 };
            if !status_text.is_empty()
                && status_text != "FAIL"
                && !f.error.contains(status_text)
                && merged.len() < inline_cap
            {
                merged.push(short(status_text, 120));
            }
            for ex in captured.excerpt {
                if merged.len() < inline_cap && !merged.contains(&ex) {
                    merged.push(ex);
                }
            }
            for log_line in existing_logs {
                if merged.len() < MAX_EXCERPT && !merged.contains(&log_line) {
                    merged.push(log_line);
                }
            }
            f.excerpt = merged;
        }
    }

    fn finish(mut self) -> Option<ParsedReport> {
        if let Some(open) = self.open_output.take() {
            self.store_test_output(open.target, open.captured);
        }
        if !(self.saw_executed
            || ((self.saw_build_completed || self.saw_build_failed) && self.saw_result_line))
        {
            return None;
        }
        // Attach build compiler errors collected before `Target //pkg:test failed to build`
        // onto their matching `FAILED TO BUILD` entries.
        let build_notes = std::mem::take(&mut self.build_fail_notes);
        for (target, note) in build_notes {
            if let Some(&f_idx) = self.failure_by_target.get(&target)
                && !self.has_inline_cause.contains(&f_idx)
            {
                let status_text = self.failures[f_idx].error.clone();
                self.apply_captured_output(f_idx, note, &status_text);
            }
        }
        // Distinct Bazel targets that only have status + log path (no inline error)
        // must keep their own grouping key so unrelated failures never merge, and
        // pin their primary `log: ...` path into `location` so it survives tight budgets.
        for (idx, f) in self.failures.iter_mut().enumerate() {
            if !self.has_inline_cause.contains(&idx) {
                f.key = format!("test:{}", f.test);
            }
            if f.location.is_none()
                && let Some(pos) = f.excerpt.iter().position(|e| e.starts_with("log: "))
            {
                f.location = Some(f.excerpt.remove(pos));
            }
        }

        let expected_failed = self.reported_failed.max(self.build_completed_failed);
        let expected_bad = expected_failed + self.reported_flaky;
        let shown_passed = if self.passed_count > 0 {
            self.passed_count
        } else {
            self.reported_passed
        };
        let shown_failed = self.failed_count.max(expected_failed);
        let shown_flaky = self.flaky_count.max(self.reported_flaky);
        let shown_skipped = self.skipped_count.max(self.reported_skipped);

        let mut summary_label = format!("bazel test: {shown_passed} passed");
        if self.cached_passed_count > 0 {
            let _ = write!(summary_label, " ({} cached)", self.cached_passed_count);
        }
        if shown_failed > 0 {
            let _ = write!(summary_label, ", {shown_failed} failed");
        }
        if shown_flaky > 0 {
            let _ = write!(summary_label, ", {shown_flaky} flaky");
        }
        if shown_skipped > 0 {
            let _ = write!(summary_label, ", {shown_skipped} skipped");
        }

        let mut passed = Vec::new();
        // Prefer the stream holding passed target lines; fall back to progress lines.
        let primary = Stream::BOTH
            .into_iter()
            .find(|&s| self.passed_range[s as usize].count > 0)
            .or_else(|| {
                Stream::BOTH
                    .into_iter()
                    .find(|&s| self.progress_range[s as usize].count > 0)
            });
        if let Some(stream) = primary {
            let pr = &self.passed_range[stream as usize];
            let gr = &self.progress_range[stream as usize];
            let (first, last) = match (pr.count > 0, gr.count > 0) {
                (true, true) => (pr.first.min(gr.first), pr.last.max(gr.last)),
                (true, false) => (pr.first, pr.last),
                (false, true) => (gr.first, gr.last),
                (false, false) => (1, 1),
            };
            passed.push(PassedSummary {
                label: summary_label,
                stream,
                first,
                last,
            });
        }

        Some(ParsedReport::build(
            self.failures,
            passed,
            self.totals,
            &self.other,
            self.has_test_stderr,
            (
                expected_failed > 0,
                expected_bad,
                expected_failed == 0 && self.reported_flaky == 0 && self.flaky_count == 0,
                self.overflowed,
            ),
        ))
    }
}

fn extract_bazel_see_log(rest: &str) -> Option<&str> {
    let (_, after) = rest.split_once("(see ")?;
    let (path, _) = after.split_once(')')?;
    let path = path.trim();
    (!path.is_empty()).then_some(path)
}

fn looks_like_bazel_log_path(trimmed: &str) -> bool {
    !trimmed.contains(' ')
        && (trimmed.ends_with(".log")
            || trimmed.contains("/testlogs/")
            || trimmed.contains("\\testlogs\\"))
}

fn is_bazel_chatter(trimmed: &str, raw: &str) -> bool {
    trimmed.starts_with("INFO: ")
        || trimmed.starts_with("Loading:")
        || trimmed.starts_with("Analyzing:")
        || trimmed.starts_with("Starting local Bazel server")
        || trimmed.starts_with("Target //")
        || trimmed.starts_with("Target @")
        || trimmed.starts_with("Use --sandbox_debug")
        || trimmed.starts_with("Use --verbose_failures")
        || trimmed.starts_with("There were tests whose specified size is too big")
        || BAZEL_PROGRESS.is_match(trimmed)
        || (raw.starts_with("  ")
            && (trimmed.starts_with("Testing //")
                || trimmed.starts_with("Compiling ")
                || trimmed.starts_with("Linking ")
                || trimmed.starts_with("bazel-bin/")
                || trimmed.starts_with("bazel-out/")))
}

fn observe_bazel_inline_line(captured: &mut BazelCapturedOutput, trimmed: &str) {
    if trimmed.starts_with("Running main() from ")
        || trimmed.starts_with("Executing tests from ")
        || trimmed.starts_with("[==========]")
        || trimmed.starts_with("[----------]")
        || trimmed.starts_with("[ RUN      ]")
        || trimmed.starts_with("[       OK ]")
        || trimmed.chars().all(|c| c == '-')
    {
        return;
    }
    if captured.location.is_none()
        && let Some(cap) = BAZEL_INLINE_LOC.captures(trimmed)
    {
        captured.location = Some(cap[1].to_owned());
    }
    let strong = trimmed.contains("Failure")
        || trimmed.contains("FAILED")
        || trimmed.contains("Error:")
        || trimmed.contains("Exception:")
        || trimmed.contains("timed out")
        || trimmed.contains("TIMEOUT")
        || trimmed.starts_with("Terminated")
        || trimmed.starts_with("Segmentation fault")
        || trimmed.starts_with("Assertion")
        || trimmed.starts_with("Expected")
        || trimmed.starts_with("panic:")
        || trimmed.starts_with("E   ");
    if captured.error.is_empty() {
        if strong {
            captured.error = short(trimmed, 220);
        }
        return;
    }
    if trimmed.starts_with("Actual:")
        && let Some(last) = captured.excerpt.last_mut()
        && last.starts_with("Expected:")
        && !last.contains("Actual:")
    {
        *last = short(&format!("{last}, {trimmed}"), 200);
        return;
    }
    if captured
        .location
        .as_deref()
        .is_some_and(|loc| trimmed == format!("{loc}: Failure"))
    {
        return;
    }
    if captured.excerpt.len() < MAX_EXCERPT
        && (is_assertion_excerpt(trimmed)
            || trimmed.starts_with("Which is:")
            || trimmed.starts_with("expected")
            || trimmed.starts_with("actual")
            || strong)
    {
        captured.excerpt.push(short(trimmed, 200));
    }
}

// ---------------------------------------------------------------------------
// 13. Ruby Minitest / `rails test` Scanner
// ---------------------------------------------------------------------------

struct MinitestOpen {
    index: usize,
    stream: Stream,
    is_error: bool,
    has_in_repo_loc: bool,
    saw_blank: bool,
    captured_app_frame: bool,
}

#[derive(Default)]
struct MinitestScan {
    failures: Vec<RawFailure>,
    open: Option<MinitestOpen>,
    pending_header: Option<(bool, Stream, usize)>,
    in_skipped: bool,
    run_seed: Option<String>,
    saw_total: bool,
    reported_failures: usize,
    reported_errors: usize,
    has_test_stderr: bool,
    passed: [LineRange; 2],
    totals: Vec<String>,
    other: [Other; 2],
    overflowed: bool,
}

impl MinitestScan {
    fn observe(&mut self, line: &str, n: usize, stream: Stream) {
        let trimmed = line.trim();
        let idx = stream as usize;

        if trimmed.is_empty() {
            if let Some(open) = self.open.as_mut()
                && open.stream == stream
            {
                open.saw_blank = true;
            }
            if self.in_skipped {
                self.in_skipped = false;
            }
            return;
        }
        if self.open.as_ref().is_some_and(|o| o.stream != stream) {
            self.open = None;
        }
        if self.pending_header.is_some_and(|(_, s, _)| s != stream) {
            self.pending_header = None;
        }

        // Totals line: `140 runs, 340 assertions, 1 failures, 1 errors, 1 skips`
        if trimmed.as_bytes().first().is_some_and(u8::is_ascii_digit)
            && trimmed.contains(" assertion")
            && let Some(cap) = MINITEST_TOTALS.captures(trimmed)
        {
            self.open = None;
            self.pending_header = None;
            self.in_skipped = false;
            self.saw_total = true;
            if stream == Stream::Stderr {
                self.has_test_stderr = true;
            }
            self.reported_failures += cap[3].parse::<usize>().unwrap_or(0);
            self.reported_errors += cap[4].parse::<usize>().unwrap_or(0);
            let total_line = match &self.run_seed {
                Some(seed) => format!("{} ({seed})", short(trimmed, 190)),
                None => short(trimmed, 220),
            };
            self.totals.push(total_line);
            return;
        }

        // `Finished in 4.123456s, 33.9521 runs/s, 82.4551 assertions/s.`
        if trimmed.starts_with("Finished in ")
            && trimmed.contains("runs/s")
            && trimmed.contains("assertions/s")
        {
            self.open = None;
            self.pending_header = None;
            self.in_skipped = false;
            return;
        }

        // `Run options: --seed 42109`
        if let Some(rest) = trimmed.strip_prefix("Run options:") {
            self.open = None;
            let rest = rest.trim();
            if !rest.is_empty() && self.run_seed.is_none() {
                self.run_seed = Some(short(rest, 80));
            }
            return;
        }

        // Standard Minitest / Rails preamble & rerun hints.
        if trimmed == "# Running:"
            || trimmed.starts_with("Running ")
                && (trimmed.contains(" tests in ")
                    || trimmed.starts_with("Running via Spring preloader"))
            || trimmed.starts_with("Fabulous run in ")
            || trimmed.starts_with("You have skipped tests.")
            || trimmed.starts_with("bin/rails test ")
            || trimmed.starts_with("rails test ")
        {
            self.open = None;
            self.pending_header = None;
            self.in_skipped = false;
            return;
        }

        // Block header: `  1) Failure:`, `  2) Error:`, `  3) Skipped:`, or Rails inline `Failure:` / `Error:`.
        if let Some(cap) = MINITEST_BLOCK_HEADER.captures(line) {
            self.open = None;
            self.pending_header = None;
            let kind = &cap[1];
            if kind == "Skipped" {
                self.in_skipped = true;
            } else {
                self.in_skipped = false;
                self.pending_header = Some((kind == "Error", stream, n));
            }
            return;
        }

        // Line right after `Failure:` / `Error:` should be `Class#test [file:line]:` or `Class#test:`.
        if let Some((is_error, p_stream, p_line)) = self.pending_header.take()
            && p_stream == stream
            && let Some(cap) = MINITEST_TEST_LINE.captures(trimmed)
        {
            let test_name = cap[1].to_owned();
            let loc = cap.get(2).map(|m| m.as_str().trim().to_owned());
            let mut f = RawFailure::new(test_name, stream, p_line);
            f.end = n;
            let has_loc = loc.is_some();
            f.location = loc;
            if let Some(index) = push_failure_bounded(&mut self.failures, &mut self.overflowed, f) {
                self.open = Some(MinitestOpen {
                    index,
                    stream,
                    is_error,
                    has_in_repo_loc: has_loc,
                    saw_blank: false,
                    captured_app_frame: false,
                });
            }
            return;
        }

        if self.in_skipped {
            return;
        }

        // Dot/status progress lines or `-v` verbose lines.
        if is_minitest_progress_line(trimmed) && self.open.as_ref().is_none_or(|o| o.saw_blank) {
            self.open = None;
            self.passed[idx].add(n);
            return;
        }
        if MINITEST_VERBOSE_LINE.is_match(trimmed) {
            self.open = None;
            self.passed[idx].add(n);
            return;
        }

        // Inside an active Failure/Error block.
        if let Some(open) = self.open.as_mut() {
            open.saw_blank = false;
            let f = &mut self.failures[open.index];
            f.end = n;

            // Ruby backtrace frame (`    app/services/checkout.rb:42:in `charge'`).
            if let Some(cap) = MINITEST_RUBY_FRAME.captures(line) {
                let loc = &cap[1];
                let in_repo = !is_ruby_stdlib_or_gem(loc);
                if f.location.is_none() && (in_repo || !open.has_in_repo_loc) {
                    f.location = Some(loc.to_owned());
                    if in_repo {
                        open.has_in_repo_loc = true;
                    }
                } else if open.is_error
                    && in_repo
                    && !open.captured_app_frame
                    && f.location.as_deref() != Some(loc)
                    && f.excerpt.len() < MAX_EXCERPT
                {
                    open.captured_app_frame = true;
                    f.excerpt.push(short(trimmed, 200));
                }
                return;
            }

            if trimmed.starts_with("Expected:") && f.error.is_empty() {
                f.error = short(trimmed, 220);
                return;
            }
            if trimmed.starts_with("Actual:") {
                if f.error.starts_with("Expected:") && !f.error.contains("Actual:") {
                    f.error = short(&format!("{}, {}", f.error, trimmed), 220);
                } else if f.error.is_empty() {
                    f.error = short(trimmed, 220);
                } else if f.excerpt.len() < MAX_EXCERPT {
                    f.excerpt.push(short(trimmed, 200));
                }
                return;
            }
            if f.error.is_empty() {
                f.error = short(trimmed, 220);
            } else if f.excerpt.len() < MAX_EXCERPT
                && trimmed != "--- expected"
                && trimmed != "+++ actual"
                && !trimmed.starts_with("@@ ")
            {
                f.excerpt.push(short(trimmed, 200));
            }
            return;
        }

        self.other[idx].observe(line, n);
    }

    fn finish(self) -> Option<ParsedReport> {
        if !self.saw_total {
            return None;
        }
        let expected_bad = self.reported_failures + self.reported_errors;
        let passed = passed_summaries(&self.passed, "minitest: ", "progress/pass line(s)");
        Some(ParsedReport::build(
            self.failures,
            passed,
            self.totals,
            &self.other,
            self.has_test_stderr,
            (
                expected_bad > 0,
                expected_bad,
                expected_bad == 0,
                self.overflowed,
            ),
        ))
    }
}

fn is_minitest_progress_line(trimmed: &str) -> bool {
    !trimmed.is_empty()
        && trimmed
            .bytes()
            .all(|b| matches!(b, b'.' | b'F' | b'E' | b'S' | b'P'))
        && (trimmed.len() >= 2 || trimmed == ".")
}

fn is_ruby_stdlib_or_gem(path: &str) -> bool {
    path.contains("/gems/")
        || path.contains("\\gems\\")
        || path.contains("/lib/ruby/")
        || path.contains("/minitest/")
        || path.contains("/rubies/")
        || path.starts_with("<internal:")
}

// ---------------------------------------------------------------------------
// 14. Zig (`zig test` / `zig build test`) Scanner
// ---------------------------------------------------------------------------

struct ZigOpen {
    index: usize,
    stream: Stream,
    has_in_repo_loc: bool,
    capture_next_source: bool,
}

struct ZigPendingInline {
    name: String,
    stream: Stream,
    start: usize,
    end: usize,
    msg: String,
    excerpt: Vec<String>,
}

#[derive(Default)]
struct ZigScan {
    failures: Vec<RawFailure>,
    open: Option<ZigOpen>,
    pending_inline: Option<ZigPendingInline>,
    skip_next_command_line: bool,
    saw_total: bool,
    saw_panic: bool,
    saw_terminated: bool,
    terminated_note: Option<String>,
    reported_failed: usize,
    reported_leaked: usize,
    has_test_stderr: bool,
    passed: [LineRange; 2],
    totals: Vec<String>,
    other: [Other; 2],
    overflowed: bool,
}

impl ZigScan {
    fn observe(&mut self, line: &str, n: usize, stream: Stream) {
        let trimmed = line.trim();
        let idx = stream as usize;

        if self.skip_next_command_line {
            self.skip_next_command_line = false;
            if !trimmed.is_empty() && !ZIG_SUMMARY_COUNTS.is_match(trimmed) {
                return;
            }
        }

        if trimmed.is_empty() {
            return;
        }
        if self.open.as_ref().is_some_and(|o| o.stream != stream) {
            self.open = None;
        }
        if self
            .pending_inline
            .as_ref()
            .is_some_and(|p| p.stream != stream)
        {
            self.pending_inline = None;
        }

        // `All 48 tests passed.`
        if trimmed.starts_with("All ") && ZIG_ALL_PASSED.is_match(trimmed) {
            self.open = None;
            self.pending_inline = None;
            self.saw_total = true;
            if stream == Stream::Stderr {
                self.has_test_stderr = true;
            }
            self.totals.push(short(trimmed, 220));
            return;
        }

        // `46 passed; 1 skipped; 1 failed.` (optional `; N leaked.`)
        if trimmed.as_bytes().first().is_some_and(u8::is_ascii_digit)
            && trimmed.contains(" passed;")
            && let Some(cap) = ZIG_SUMMARY_COUNTS.captures(trimmed)
        {
            self.open = None;
            self.pending_inline = None;
            self.saw_total = true;
            if stream == Stream::Stderr {
                self.has_test_stderr = true;
            }
            self.reported_failed += cap[3].parse::<usize>().unwrap_or(0);
            if let Some(leaked) = cap.get(4) {
                self.reported_leaked += leaked.as_str().parse::<usize>().unwrap_or(0);
            }
            self.totals.push(short(trimmed, 220));
            return;
        }

        // `Build Summary: 2/4 steps succeeded; 1 failed; 46/48 tests passed; 1 skipped; 1 failed`
        if trimmed.starts_with("Build Summary:")
            && let Some(cap) = ZIG_BUILD_SUMMARY.captures(trimmed)
        {
            self.open = None;
            self.pending_inline = None;
            self.saw_total = true;
            if stream == Stream::Stderr {
                self.has_test_stderr = true;
            }
            if let Some(failed) = cap.get(4) {
                self.reported_failed += failed.as_str().parse::<usize>().unwrap_or(0);
            }
            if let Some(leaked) = cap.get(5) {
                self.reported_leaked += leaked.as_str().parse::<usize>().unwrap_or(0);
            }
            self.totals.push(short(trimmed, 220));
            return;
        }

        // Trailing Zig runner exit/termination boilerplate:
        // `error: the following test command failed with exit code 1:`
        // `error: the following test command terminated with signal 6:`
        if trimmed.starts_with("error: the following test command failed")
            || trimmed.starts_with("error: the following test command terminated")
            || trimmed.starts_with("error: the following build command failed")
            || (trimmed.starts_with("error: while executing test ")
                && (trimmed.contains("the following test command failed")
                    || trimmed.contains("terminated with signal")))
        {
            self.open = None;
            if stream == Stream::Stderr {
                self.has_test_stderr = true;
            }
            if trimmed.contains("terminated with signal") {
                self.saw_terminated = true;
                self.terminated_note
                    .get_or_insert_with(|| short(trimmed.trim_end_matches(':'), 220));
            }
            self.skip_next_command_line = true;
            return;
        }

        // `zig build test` test failure header:
        // `error: 'test.calculate_vat' failed: expected 120, found 100`
        if trimmed.starts_with("error: '")
            && let Some(cap) = ZIG_BUILD_TEST_FAIL.captures(trimmed)
        {
            self.open = None;
            self.pending_inline = None;
            if stream == Stream::Stderr {
                self.has_test_stderr = true;
            }
            let mut f = RawFailure::new(cap[1].trim().to_owned(), stream, n);
            let msg = cap[2].trim();
            if is_zig_panic_line(msg) {
                self.saw_panic = true;
            }
            if !msg.is_empty() {
                f.error = short(msg, 220);
            } else {
                f.error = "FAIL".to_owned();
            }
            if let Some(index) = push_failure_bounded(&mut self.failures, &mut self.overflowed, f) {
                self.open = Some(ZigOpen {
                    index,
                    stream,
                    has_in_repo_loc: false,
                    capture_next_source: false,
                });
            }
            return;
        }

        // `1/48 test.parse_header...OK` / `...SKIP` / `...FAIL (TestExpectedEqual)`
        if trimmed.as_bytes().first().is_some_and(u8::is_ascii_digit) && trimmed.contains("...") {
            if let Some(cap) = ZIG_TEST_STATUS.captures(trimmed) {
                self.open = None;
                self.pending_inline = None;
                if stream == Stream::Stderr {
                    self.has_test_stderr = true;
                }
                let name = cap[3].trim();
                let status = cap[4].trim();
                if status == "OK" || status == "SKIP" {
                    self.passed[idx].add(n);
                } else {
                    let mut f = RawFailure::new(name.to_owned(), stream, n);
                    f.error = short(status, 220);
                    if let Some(index) =
                        push_failure_bounded(&mut self.failures, &mut self.overflowed, f)
                    {
                        self.open = Some(ZigOpen {
                            index,
                            stream,
                            has_in_repo_loc: false,
                            capture_next_source: false,
                        });
                    }
                }
                return;
            }
            // `3/48 test.overflow...thread 12345 panic: integer overflow` (immediate panic!)
            // or `3/48 test.calculate_vat...expected 120, found 100` (followed by `FAIL (...)`).
            if let Some(cap) = ZIG_TEST_INLINE_START.captures(trimmed) {
                self.open = None;
                if stream == Stream::Stderr {
                    self.has_test_stderr = true;
                }
                let name = cap[3].trim().to_owned();
                let msg = cap[4].trim();
                if is_zig_panic_line(msg) {
                    self.pending_inline = None;
                    self.saw_panic = true;
                    let mut f = RawFailure::new(name, stream, n);
                    f.error = short(msg, 220);
                    if let Some(index) =
                        push_failure_bounded(&mut self.failures, &mut self.overflowed, f)
                    {
                        self.open = Some(ZigOpen {
                            index,
                            stream,
                            has_in_repo_loc: false,
                            capture_next_source: false,
                        });
                    }
                    return;
                }
                self.pending_inline = Some(ZigPendingInline {
                    name,
                    stream,
                    start: n,
                    end: n,
                    msg: if msg.is_empty() || msg.starts_with("======") {
                        String::new()
                    } else {
                        short(msg, 220)
                    },
                    excerpt: Vec::new(),
                });
                return;
            }
        }

        // Standalone Zig panic line (`thread 8812 panic: ...` or `panic: ...`).
        if is_zig_panic_line(trimmed) {
            if stream == Stream::Stderr {
                self.has_test_stderr = true;
            }
            self.saw_panic = true;
            if let Some(pending) = self.pending_inline.take() {
                let mut f = RawFailure::new(pending.name, stream, pending.start);
                f.end = n;
                f.error = short(trimmed, 220);
                f.excerpt = pending.excerpt;
                if let Some(index) =
                    push_failure_bounded(&mut self.failures, &mut self.overflowed, f)
                {
                    self.open = Some(ZigOpen {
                        index,
                        stream,
                        has_in_repo_loc: false,
                        capture_next_source: false,
                    });
                }
                return;
            }
            if let Some(open) = self.open.as_mut() {
                let f = &mut self.failures[open.index];
                f.end = n;
                if f.error.is_empty() || f.error == "FAIL" {
                    f.error = short(trimmed, 220);
                } else if f.excerpt.len() < MAX_EXCERPT {
                    f.excerpt.push(short(trimmed, 200));
                }
                return;
            }
            let mut f = RawFailure::new("panic".to_owned(), stream, n);
            f.error = short(trimmed, 220);
            if let Some(index) = push_failure_bounded(&mut self.failures, &mut self.overflowed, f) {
                self.open = Some(ZigOpen {
                    index,
                    stream,
                    has_in_repo_loc: false,
                    capture_next_source: false,
                });
            }
            return;
        }

        // Standalone `FAIL (TestExpectedEqual)` closing a pending inline test expectation.
        if let Some(pending) = self.pending_inline.as_mut() {
            if let Some(cap) = ZIG_STANDALONE_FAIL.captures(trimmed) {
                let pending = self.pending_inline.take().unwrap();
                let err_code = cap.get(1).map_or("FAIL", |m| m.as_str().trim());
                let mut f = RawFailure::new(pending.name, stream, pending.start);
                f.end = n;
                f.error = if pending.msg.is_empty() {
                    format!("FAIL ({err_code})")
                } else {
                    short(&format!("FAIL ({err_code}): {}", pending.msg), 220)
                };
                f.excerpt = pending.excerpt;
                if let Some(index) =
                    push_failure_bounded(&mut self.failures, &mut self.overflowed, f)
                {
                    self.open = Some(ZigOpen {
                        index,
                        stream,
                        has_in_repo_loc: false,
                        capture_next_source: false,
                    });
                }
                return;
            }
            pending.end = n;
            if !trimmed.starts_with("======") && !trimmed.chars().all(|c| c == '^' || c == '=') {
                if pending.msg.is_empty() && !trimmed.starts_with("first difference") {
                    pending.msg = short(trimmed, 220);
                } else if pending.excerpt.len() < MAX_EXCERPT {
                    pending.excerpt.push(short(trimmed, 200));
                }
            }
            return;
        }

        // `zig build test` step-tree lines (`test`, `test success`, `test transitive failure`, `└─ run test ...`).
        if trimmed == "test"
            || trimmed == "test success"
            || trimmed == "test transitive failure"
            || trimmed.starts_with("└─ ")
            || trimmed.starts_with("├─ ")
            || trimmed.starts_with("│")
        {
            self.open = None;
            if stream == Stream::Stderr {
                self.has_test_stderr = true;
            }
            self.passed[idx].add(n);
            return;
        }

        // Inside an active Zig failure stack trace / snippet / `error.` message.
        if let Some(open) = self.open.as_mut() {
            if let Some(cap) = ZIG_STACK_FRAME.captures(trimmed) {
                let f = &mut self.failures[open.index];
                f.end = n;
                let loc = &cap[1];
                let is_stdlib = is_zig_stdlib_path(loc);
                if !is_stdlib && !open.has_in_repo_loc {
                    f.location = Some(loc.to_owned());
                    open.has_in_repo_loc = true;
                    open.capture_next_source = true;
                } else if f.location.is_none() {
                    f.location = Some(loc.to_owned());
                    open.capture_next_source = true;
                } else {
                    open.capture_next_source = !is_stdlib && f.excerpt.len() < 2;
                }
                return;
            }
            if line.starts_with("    ") || line.starts_with('\t') {
                let f = &mut self.failures[open.index];
                f.end = n;
                if trimmed.chars().all(|c| c == '^' || c == '~') {
                    return;
                }
                if open.capture_next_source {
                    open.capture_next_source = false;
                    let snippet = short(trimmed, 200);
                    if f.excerpt.len() < MAX_EXCERPT && !f.excerpt.contains(&snippet) {
                        f.excerpt.push(snippet);
                    }
                }
                return;
            }
            if trimmed.starts_with("error.")
                || trimmed.starts_with("expected ")
                || trimmed.starts_with("found ")
                || trimmed.starts_with("actual:")
                || trimmed.starts_with("expected:")
                || trimmed.starts_with("first difference")
                || trimmed.starts_with("======")
                || trimmed.starts_with("???:?:?:")
            {
                let f = &mut self.failures[open.index];
                f.end = n;
                if trimmed.starts_with("error.") && (f.error.is_empty() || f.error == "FAIL") {
                    f.error = short(trimmed, 220);
                } else if !trimmed.starts_with("???:?:?:")
                    && !trimmed.starts_with("======")
                    && f.excerpt.len() < MAX_EXCERPT
                {
                    let note = short(trimmed, 200);
                    if !f.error.contains(&note) && !f.excerpt.contains(&note) {
                        f.excerpt.push(note);
                    }
                }
                return;
            }
            self.open = None;
        }

        self.other[idx].observe(line, n);
    }

    fn finish(mut self) -> Option<ParsedReport> {
        if let Some(pending) = self.pending_inline.take()
            && (self.saw_panic || self.saw_terminated || self.reported_failed > 0)
        {
            let mut f = RawFailure::new(pending.name, pending.stream, pending.start);
            f.end = pending.end;
            f.error = if pending.msg.is_empty() {
                "FAIL".to_owned()
            } else {
                pending.msg
            };
            f.excerpt = pending.excerpt;
            push_failure_bounded(&mut self.failures, &mut self.overflowed, f);
        }
        if !(self.saw_total
            || ((self.saw_panic || self.saw_terminated) && !self.failures.is_empty()))
        {
            return None;
        }
        if self.totals.is_empty()
            && let Some(note) = self.terminated_note
        {
            self.totals.push(note);
        }
        let expected_bad = self.reported_failed + self.reported_leaked;
        let reported_failed = expected_bad > 0 || self.saw_panic || self.saw_terminated;
        let min_expected = if reported_failed {
            expected_bad.max(1)
        } else {
            0
        };
        let passed = passed_summaries(&self.passed, "zig test: ", "passed/progress line(s)");
        Some(ParsedReport::build(
            self.failures,
            passed,
            self.totals,
            &self.other,
            self.has_test_stderr,
            (
                reported_failed,
                min_expected,
                !reported_failed,
                self.overflowed,
            ),
        ))
    }
}

fn is_zig_panic_line(trimmed: &str) -> bool {
    trimmed.starts_with("panic:") || (trimmed.starts_with("thread ") && trimmed.contains(" panic:"))
}

fn is_zig_stdlib_path(path: &str) -> bool {
    path.contains("/lib/std/")
        || path.contains("\\lib\\std\\")
        || path.contains("/zig/std/")
        || path.ends_with("/std/testing.zig")
        || path.ends_with("/std/debug.zig")
        || path.ends_with("/std/start.zig")
        || path.ends_with("/std/builtin.zig")
}

// ---------------------------------------------------------------------------
// 15. Mocha (`mocha`) Scanner
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum MochaSection {
    #[default]
    Progress,
    Summary,
    Failures,
}

struct MochaOpen {
    index: usize,
    stream: Stream,
    in_title: bool,
    has_in_repo_loc: bool,
    in_stack: bool,
}

#[derive(Default)]
struct MochaScan {
    section: MochaSection,
    last_stream: Option<Stream>,
    failures: Vec<RawFailure>,
    open: Option<MochaOpen>,
    expected_fail_num: usize,
    saw_total: bool,
    reported_failing: usize,
    summary_parts: Vec<String>,
    has_test_stderr: bool,
    passed: [LineRange; 2],
    other: [Other; 2],
    overflowed: bool,
}

impl MochaScan {
    fn observe(&mut self, line: &str, n: usize, stream: Stream) {
        let trimmed = line.trim();
        let idx = stream as usize;

        if trimmed.is_empty() {
            if let Some(open) = self.open.as_mut()
                && open.stream == stream
            {
                open.in_title = false;
            }
            return;
        }
        if self.last_stream.is_some_and(|prev| prev != stream) {
            self.open = None;
            if self.section == MochaSection::Summary {
                self.section = MochaSection::Progress;
            }
        }
        self.last_stream = Some(stream);
        if self.open.as_ref().is_some_and(|o| o.stream != stream) {
            self.open = None;
        }

        // Totals lines: `  48 passing (182ms)`, `  1 pending`, `  1 failing`
        if self.section != MochaSection::Failures
            && let Some(_cap) = MOCHA_PASSING.captures(line)
        {
            self.open = None;
            self.saw_total = true;
            self.section = MochaSection::Summary;
            if stream == Stream::Stderr {
                self.has_test_stderr = true;
            }
            self.summary_parts.push(short(trimmed, 80));
            return;
        }
        if self.section == MochaSection::Summary {
            if MOCHA_PENDING.is_match(line) {
                self.summary_parts.push(short(trimmed, 40));
                return;
            }
            if let Some(cap) = MOCHA_FAILING.captures(line) {
                self.reported_failing += cap[1].parse::<usize>().unwrap_or(0);
                self.summary_parts.push(short(trimmed, 40));
                self.section = MochaSection::Failures;
                self.expected_fail_num = 1;
                return;
            }
            // Non-summary line after `N passing`: drop back to Progress/Other.
            self.section = MochaSection::Progress;
        }

        // Minimal / bail Mocha output can print `  N failing` right after progress
        // lines without a preceding `0 passing (...)` line.
        if self.section == MochaSection::Progress
            && (self.passed[0].count > 0 || self.passed[1].count > 0)
            && let Some(cap) = MOCHA_FAILING.captures(line)
        {
            self.open = None;
            self.saw_total = true;
            if stream == Stream::Stderr {
                self.has_test_stderr = true;
            }
            self.reported_failing += cap[1].parse::<usize>().unwrap_or(0);
            self.summary_parts.push(short(trimmed, 40));
            self.section = MochaSection::Failures;
            self.expected_fail_num = 1;
            return;
        }

        match self.section {
            MochaSection::Progress | MochaSection::Summary => {
                // `spec` / `list` passing (`✓`/`✔`/`√`/`․`), pending (`- `), dot progress,
                // nyan cat lines, and inline `N) ` spec failure previews.
                if is_mocha_progress_line(line, trimmed, stream) {
                    self.passed[idx].add(n);
                    return;
                }
                if line.starts_with("  ")
                    && MOCHA_FAILURE_NUM.is_match(line)
                    && stream == Stream::Stdout
                {
                    // Inline `  1) applies VAT to EU orders` inside spec tree;
                    // detailed failure block follows `N failing`.
                    self.passed[idx].add(n);
                    return;
                }
                self.other[idx].observe(line, n);
            }
            MochaSection::Failures => {
                // Sequential numbered failure header: `  1) OrderService` or `  1) test title:`
                if let Some(cap) = MOCHA_FAILURE_NUM.captures(line)
                    && cap[1].len() <= 4
                    && cap[2].parse::<usize>().ok() == Some(self.expected_fail_num)
                {
                    self.expected_fail_num += 1;
                    let raw_title = cap[3].trim();
                    let complete = raw_title.ends_with(':');
                    let clean_title = raw_title.strip_suffix(':').unwrap_or(raw_title).trim();
                    let f = RawFailure::new(clean_title.to_owned(), stream, n);
                    if let Some(index) =
                        push_failure_bounded(&mut self.failures, &mut self.overflowed, f)
                    {
                        self.open = Some(MochaOpen {
                            index,
                            stream,
                            in_title: !complete,
                            has_in_repo_loc: false,
                            in_stack: false,
                        });
                    }
                    return;
                }

                if let Some(open) = self.open.as_mut() {
                    let f = &mut self.failures[open.index];
                    f.end = n;

                    // Hook title lines (`"before each" hook ...`, `"before all" hook ...`,
                    // `"after each" hook ...`, `"after all" hook ...`) are ALWAYS part of
                    // the test title even if a parent `describe("API v1:")` ended with `:`.
                    if f.error.is_empty() && !open.in_stack && is_mocha_hook_title(trimmed) {
                        let complete = trimmed.ends_with(':');
                        let part = trimmed.strip_suffix(':').unwrap_or(trimmed).trim();
                        if !part.is_empty() {
                            f.test = short(&format!("{} > {part}", f.test), 260);
                        }
                        open.in_title = !complete;
                        return;
                    }

                    // Multi-line nested `describe` / test title until trailing `:`.
                    if open.in_title {
                        if looks_like_mocha_error_start(trimmed) {
                            open.in_title = false;
                        } else {
                            let complete = trimmed.ends_with(':');
                            let part = trimmed.strip_suffix(':').unwrap_or(trimmed).trim();
                            if !part.is_empty() {
                                f.test = short(&format!("{} > {part}", f.test), 260);
                            }
                            if complete {
                                open.in_title = false;
                            }
                            return;
                        }
                    }

                    // Stack frame line: `at Context.<anonymous> (test/orders.test.js:42:14)`
                    if trimmed.starts_with("at ") {
                        open.in_stack = true;
                        if let Some(cap) = MOCHA_STACK_LOC.captures(trimmed) {
                            let loc = &cap[1];
                            let in_repo = !is_mocha_external_frame(loc);
                            if in_repo && !open.has_in_repo_loc {
                                f.location = Some(loc.to_owned());
                                open.has_in_repo_loc = true;
                            } else if f.location.is_none() {
                                f.location = Some(loc.to_owned());
                            }
                        }
                        return;
                    }

                    // Skip diff legend line `+ expected - actual`.
                    if trimmed == "+ expected - actual" {
                        return;
                    }

                    if f.error.is_empty() {
                        f.error = short(trimmed, 220);
                        // Fallback file location on Mocha timeout errors: `(.../test.js)`
                        if f.location.is_none()
                            && let Some(cap) = MOCHA_TIMEOUT_LOC.captures(trimmed)
                            && !is_mocha_external_frame(&cap[1])
                        {
                            f.location = Some(cap[1].to_owned());
                        }
                    } else if !open.in_stack
                        && f.excerpt.len() < MAX_EXCERPT
                        && (trimmed.starts_with('-')
                            || trimmed.starts_with('+')
                            || is_assertion_excerpt(trimmed)
                            || trimmed.starts_with("Expected")
                            || trimmed.starts_with("Actual")
                            || trimmed.starts_with("expected:")
                            || trimmed.starts_with("actual:")
                            || trimmed.starts_with("operator:"))
                    {
                        f.excerpt.push(short(trimmed, 200));
                    }
                    return;
                }

                self.other[idx].observe(line, n);
            }
        }
    }

    fn finish(self) -> Option<ParsedReport> {
        if !self.saw_total {
            return None;
        }
        let totals = if self.summary_parts.is_empty() {
            Vec::new()
        } else {
            vec![self.summary_parts.join(", ")]
        };
        let passed = passed_summaries(&self.passed, "mocha: ", "passed/progress line(s)");
        Some(ParsedReport::build(
            self.failures,
            passed,
            totals,
            &self.other,
            self.has_test_stderr,
            (
                self.reported_failing > 0,
                self.reported_failing,
                self.reported_failing == 0,
                self.overflowed,
            ),
        ))
    }
}

fn is_mocha_progress_line(raw: &str, trimmed: &str, stream: Stream) -> bool {
    if trimmed.starts_with("✓ ")
        || trimmed.starts_with("✔ ")
        || trimmed.starts_with("√ ")
        || trimmed.starts_with("․ ")
        || (raw.starts_with("  ") && trimmed.starts_with("- "))
    {
        return true;
    }
    // `dot` reporter progress lines (`.`, `․`, `,`, `!`).
    if trimmed.chars().all(|c| matches!(c, '.' | '․' | ',' | '!')) {
        return true;
    }
    // `nyan` reporter ASCII art lines.
    if trimmed.contains("_,------,")
        || trimmed.starts_with("_-")
        || trimmed.starts_with("_-_")
        || trimmed.contains("|/\\_/\\")
        || trimmed.contains("^ .^")
    {
        return true;
    }
    // Indented `spec` suite header lines on stdout (never swallowing warnings/errors).
    if stream == Stream::Stdout
        && raw.starts_with("  ")
        && !trimmed.starts_with("Error:")
        && !trimmed.starts_with("Warning:")
        && !trimmed.starts_with("(node:")
        && !trimmed.starts_with("Unhandled")
        && !trimmed.starts_with("FATAL")
        && !justless_shell::filters::diagnostic(trimmed)
    {
        return true;
    }
    false
}

fn is_mocha_hook_title(trimmed: &str) -> bool {
    trimmed.starts_with("\"before each\" hook")
        || trimmed.starts_with("\"before all\" hook")
        || trimmed.starts_with("\"after each\" hook")
        || trimmed.starts_with("\"after all\" hook")
}

fn looks_like_mocha_error_start(trimmed: &str) -> bool {
    if trimmed.starts_with("at ")
        || trimmed.starts_with("+ expected")
        || trimmed.starts_with("AssertionError")
        || trimmed.starts_with("Error:")
        || trimmed.starts_with("Error [")
        || trimmed.starts_with("TypeError:")
        || trimmed.starts_with("ReferenceError:")
        || trimmed.starts_with("RangeError:")
        || trimmed.starts_with("SyntaxError:")
        || trimmed.starts_with("Uncaught ")
    {
        return true;
    }
    let head = trimmed.split([':', ' ']).next().unwrap_or("");
    !head.is_empty()
        && head.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && (head.ends_with("Error") || head.ends_with("Exception"))
        && trimmed
            .get(head.len()..)
            .is_some_and(|rest| rest.starts_with(':') || rest.starts_with(" ["))
}

fn is_mocha_external_frame(path: &str) -> bool {
    path.starts_with("node:")
        || path.starts_with("internal/")
        || path.contains("/node_modules/")
        || path.contains("\\node_modules\\")
}

// ---------------------------------------------------------------------------
// Comprehensive Unit Tests (All 15 Runners)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    const DEFAULT_BUDGET: usize = 8192;

    /// Extract 1-based inclusive line slice `[start..=end]` from a stream.
    fn slice_lines(raw: &str, start: usize, end: usize) -> String {
        let lines: Vec<&str> = raw.lines().collect();
        assert!(start >= 1, "start must be 1-based, got {start}");
        assert!(end >= start, "end {end} < start {start}");
        assert!(
            end <= lines.len(),
            "end {end} exceeds stream line count {}",
            lines.len()
        );
        lines[start - 1..end].join("\n")
    }

    fn assert_valid_pointers(report: &CompactReport, stdout: &str, stderr: &str) {
        for item in &report.items {
            let src = match item.stream {
                "stdout" => stdout,
                "stderr" => stderr,
                other => panic!("unexpected stream {other}"),
            };
            let excerpt = slice_lines(src, item.start, item.end);
            assert!(
                !excerpt.trim().is_empty(),
                "empty slice for {} at {}:{}-{}",
                item.test,
                item.stream,
                item.start,
                item.end
            );
        }
    }

    // -----------------------------------------------------------------------
    // 1. Pytest
    // -----------------------------------------------------------------------

    #[test]
    fn pytest_clean_pass_compacts_verbose_output() {
        let mut out = String::from(
            "============================= test session starts ==============================\n\
             platform linux -- Python 3.12.3, pytest-8.2.0, pluggy-1.5.0\n\
             rootdir: /repo\n\
             collected 40 items\n\n",
        );
        for i in 1..=40 {
            out.push_str(&format!(
                "tests/test_orders.py::test_order_case_{i:02} PASSED [{:>3}%]\n",
                i * 100 / 40
            ));
        }
        out.push_str(
            "\n============================== 40 passed in 1.24s ==============================\n",
        );

        let report = format(Runner::Pytest, &out, "", Some(0), DEFAULT_BUDGET).unwrap();
        assert!(report.items.is_empty());
        assert!(report.covers_stderr);
        assert!(
            report.text.contains("40 passed in 1.24s"),
            "{}",
            report.text
        );
        assert!(
            report
                .text
                .contains("pytest: 40 progress/pass line(s) [stdout:6-45]"),
            "{}",
            report.text
        );
        assert!(
            report.text.len() < out.len() / 5,
            "got {} vs {}",
            report.text.len(),
            out.len()
        );
    }

    #[test]
    fn pytest_failures_errors_and_parametrized_grouping() {
        let mut out = String::from(
            "============================= test session starts ==============================\n\
             platform linux -- Python 3.12.3, pytest-8.2.0, pluggy-1.5.0\n\
             collected 55 items / 1 error\n\n\
             tests/test_parser.py FFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF [ 90%]\n\
             tests/test_billing.py .F.. [100%]\n\n\
             ==================================== ERRORS ====================================\n\
             _____________________ ERROR collecting tests/test_broken.py ____________________\n\
             tests/test_broken.py:3: in <module>\n\
                 import missing_pkg\n\
             E   ModuleNotFoundError: No module named 'missing_pkg'\n\
             =================================== FAILURES ===================================\n",
        );
        for i in 1..=50 {
            out.push_str(&format!(
                "___________________________ test_parse[case_{i}] ___________________________\n\
                 x = 'case_{i}'\n\n\
                     def test_parse(x):\n\
                 >       assert parse(x) == 200\n\
                 E       AssertionError: expected status 200, got 500 at 0x7f123456{i:04x}\n\
                 E       assert 500 == 200\n\n\
                 tests/test_parser.py:42: AssertionError\n"
            ));
        }
        out.push_str(
            "___________________________ test_charge_tax ____________________________\n\
                 def test_charge_tax():\n\
             >       compute_tax(-1)\n\
             E       ValueError: negative amount not allowed\n\n\
             src/billing.py:88: ValueError\n\
             =========================== short test summary info ============================\n",
        );
        for i in 1..=50 {
            out.push_str(&format!(
                "FAILED tests/test_parser.py::test_parse[case_{i}] - AssertionError: expected status 200, got 500\n"
            ));
        }
        out.push_str(
            "FAILED tests/test_billing.py::test_charge_tax - ValueError: negative amount not allowed\n\
             ERROR tests/test_broken.py - ModuleNotFoundError: No module named 'missing_pkg'\n\
             =================== 51 failed, 3 passed, 1 error in 2.41s ======================\n",
        );

        let report = format(Runner::Pytest, &out, "", Some(1), DEFAULT_BUDGET).unwrap();
        assert_eq!(report.items.len(), 52);
        assert_valid_pointers(&report, &out, "");

        // Parametrized family collapsed with normalized hex address.
        assert!(
            report
                .text
                .contains("50 test(s): tests/test_parser.py::test_parse[...]"),
            "{}",
            report.text
        );
        assert!(
            report
                .text
                .contains("AssertionError: expected status 200, got 500"),
            "{}",
            report.text
        );
        // Collection error & distinct ValueError both preserved with root causes.
        assert!(
            report
                .text
                .contains("ModuleNotFoundError: No module named 'missing_pkg'"),
            "{}",
            report.text
        );
        assert!(
            report
                .text
                .contains("ValueError: negative amount not allowed"),
            "{}",
            report.text
        );
        assert!(
            report
                .text
                .contains("51 failed, 3 passed, 1 error in 2.41s"),
            "{}",
            report.text
        );

        // Verify exact line pointers for collection error and test_charge_tax.
        let broken = report
            .items
            .iter()
            .find(|i| i.test == "tests/test_broken.py")
            .unwrap();
        let broken_slice = slice_lines(&out, broken.start, broken.end);
        assert!(broken_slice.contains("ERROR collecting tests/test_broken.py"));
        assert!(broken_slice.contains("ModuleNotFoundError"));

        let tax = report
            .items
            .iter()
            .find(|i| i.test == "tests/test_billing.py::test_charge_tax")
            .unwrap();
        let tax_slice = slice_lines(&out, tax.start, tax.end);
        assert!(tax_slice.contains("test_charge_tax"));
        assert!(tax_slice.contains("ValueError: negative amount not allowed"));

        assert!(
            report.text.len() * 10 < out.len(),
            "expected >90% reduction: {} vs {}",
            report.text.len(),
            out.len()
        );
    }

    #[test]
    fn pytest_line_tracebacks_count_each_failure_once() {
        // `--tb=line` prints one crash line per failure, with an absolute path that
        // may be outside the test file, then the short summary names each test.
        let out = "============================= test session starts ==============================\n\
             platform linux -- Python 3.12.3, pytest-8.2.0, pluggy-1.5.0\n\
             rootdir: /repo\n\
             collected 3 items\n\n\
             tests/test_orders.py FF.                                                 [100%]\n\n\
             =================================== FAILURES ===================================\n\
             /repo/tests/test_orders.py:5: assert 1 == 2\n\
             /repo/src/orders.py:12: ZeroDivisionError: division by zero\n\
             =========================== short test summary info ============================\n\
             FAILED tests/test_orders.py::test_total - assert 1 == 2\n\
             FAILED tests/test_orders.py::test_split - ZeroDivisionError: division by zero\n\
             ========================= 2 failed, 1 passed in 0.03s ==========================\n";
        let report = format(Runner::Pytest, out, "", Some(1), DEFAULT_BUDGET).unwrap();
        let tests: Vec<&str> = report.items.iter().map(|item| item.test.as_str()).collect();
        assert_eq!(
            tests,
            [
                "tests/test_orders.py::test_total",
                "tests/test_orders.py::test_split"
            ],
            "{}",
            report.text
        );
        assert_valid_pointers(&report, out, "");
        assert!(
            report.text.contains("/repo/src/orders.py:12"),
            "{}",
            report.text
        );
    }

    #[test]
    fn pytest_line_tracebacks_pair_by_message_and_a_block_is_named_once() {
        // `-ra` lists a teardown ERROR before the same test's FAILED line.
        let out = "============================= test session starts ==============================
collected 3 items

tests/test_t.py FEF.                                                     [100%]

==================================== ERRORS ====================================
_________________________ ERROR at teardown of test_a __________________________
E   RuntimeError: teardown boom
=================================== FAILURES ===================================
/repo/tests/test_t.py:10: assert 1 == 2
/repo/tests/test_t.py:14: ValueError: b
=========================== short test summary info ============================
ERROR tests/test_t.py::test_a - RuntimeError: teardown boom
FAILED tests/test_t.py::test_a - assert 1 == 2
FAILED tests/test_t.py::test_b - ValueError: b
==================== 2 failed, 1 passed, 1 error in 0.05s =====================
";
        let report = format(Runner::Pytest, out, "", Some(1), DEFAULT_BUDGET).unwrap();
        // Each test is named on its own crash line: `test_a` fails on line 10 and
        // `test_b` on line 11.
        let named: Vec<(&str, usize)> = report
            .items
            .iter()
            .map(|item| (item.test.as_str(), item.start))
            .collect();
        assert!(
            named.contains(&("tests/test_t.py::test_a", 10)),
            "{}",
            report.text
        );
        assert!(
            named.contains(&("tests/test_t.py::test_b", 11)),
            "{}",
            report.text
        );
        assert_eq!(report.items.len(), 3, "{}", report.text);

        // A crash line no summary message matches is left as it is, not given to
        // the next test.
        let shifted = "============================= test session starts ==============================\n\
             collected 2 items\n\n\
             tests/test_s.py FF                                                       [100%]\n\n\
             =================================== FAILURES ===================================\n\
             /repo/tests/test_s.py:9: KeyError: 'id'\n\
             =========================== short test summary info ============================\n\
             FAILED tests/test_s.py::test_strict - [XPASS(strict)] should fail\n\
             FAILED tests/test_s.py::test_key - KeyError: 'id'\n\
             ========================= 2 failed in 0.02s ==========================\n";
        let report = format(Runner::Pytest, shifted, "", Some(1), DEFAULT_BUDGET).unwrap();
        let key = report
            .items
            .iter()
            .find(|item| item.test == "tests/test_s.py::test_key")
            .expect("test_key is named");
        assert_eq!(key.start, 7, "{}", report.text);
    }

    #[test]
    fn pytest_fails_closed_on_crash_and_count_contradiction() {
        // Nonzero exit with zero failures parsed (e.g. startup crash).
        let crash =
            "INTERNALERROR> Traceback (most recent call last):\nRuntimeError: broken plugin\n";
        assert!(format(Runner::Pytest, crash, "", Some(3), DEFAULT_BUDGET).is_none());

        // Truncated output: claims 5 failed, only 1 failure present.
        let truncated = "\
            =================================== FAILURES ===================================\n\
            _________________________________ test_only_one ________________________________\n\
            E   AssertionError: boom\n\
            tests/test_a.py:10: AssertionError\n\
            =========================== 5 failed, 10 passed in 0.50s =======================\n";
        assert!(format(Runner::Pytest, truncated, "", Some(1), DEFAULT_BUDGET).is_none());
    }

    // -----------------------------------------------------------------------
    // 2. Python unittest
    // -----------------------------------------------------------------------

    #[test]
    fn unittest_clean_pass_on_stderr() {
        let mut err = String::new();
        for i in 1..=30 {
            err.push_str(&format!(
                "test_case_{i:02} (tests.test_service.TestService) ... ok\n"
            ));
        }
        err.push_str(
            "\n----------------------------------------------------------------------\n\
             Ran 30 tests in 0.142s\n\n\
             OK\n",
        );

        let report = format(Runner::Unittest, "", &err, Some(0), DEFAULT_BUDGET).unwrap();
        assert!(report.items.is_empty());
        assert!(report.covers_stderr);
        assert!(
            report.text.contains("Ran 30 tests in 0.142s"),
            "{}",
            report.text
        );
        assert!(report.text.contains("OK"), "{}", report.text);
        assert!(report.text.contains("[stderr:1-30]"), "{}", report.text);
        assert!(report.text.len() < err.len() / 5);
    }

    #[test]
    fn unittest_failures_and_errors_with_dedup_and_pointers() {
        let mut err = String::new();
        for i in 1..=20 {
            err.push_str(&format!(
                "test_ok_{i:02} (tests.test_calc.TestCalc) ... ok\n"
            ));
        }
        err.push_str(
            "test_div_a (tests.test_calc.TestCalc) ... FAIL\n\
             test_div_b (tests.test_calc.TestCalc) ... FAIL\n\
             test_connect (tests.test_db.TestDb) ... ERROR\n\
             ======================================================================\n\
             ERROR: test_connect (tests.test_db.TestDb)\n\
             ----------------------------------------------------------------------\n\
             Traceback (most recent call last):\n\
               File \"/repo/tests/test_db.py\", line 19, in test_connect\n\
                 connect('/tmp/tmp8a9b1c/db.sock')\n\
               File \"/repo/src/db.py\", line 44, in connect\n\
                 raise ConnectionError('socket missing at /tmp/tmp8a9b1c/db.sock')\n\
             ConnectionError: socket missing at /tmp/tmp8a9b1c/db.sock\n\n\
             ======================================================================\n\
             FAIL: test_div_a (tests.test_calc.TestCalc)\n\
             ----------------------------------------------------------------------\n\
             Traceback (most recent call last):\n\
               File \"/repo/tests/test_calc.py\", line 31, in test_div_a\n\
                 self.assertEqual(div(10, 2), 6)\n\
             AssertionError: 5 != 6\n\n\
             ======================================================================\n\
             FAIL: test_div_b (tests.test_calc.TestCalc)\n\
             ----------------------------------------------------------------------\n\
             Traceback (most recent call last):\n\
               File \"/repo/tests/test_calc.py\", line 31, in test_div_b\n\
                 self.assertEqual(div(10, 2), 6)\n\
             AssertionError: 5 != 6\n\n\
             ----------------------------------------------------------------------\n\
             Ran 23 tests in 0.088s\n\n\
             FAILED (failures=2, errors=1)\n",
        );

        let report = format(Runner::Unittest, "", &err, Some(1), DEFAULT_BUDGET).unwrap();
        assert_eq!(report.items.len(), 3);
        assert!(report.covers_stderr);
        assert_valid_pointers(&report, "", &err);
        assert!(
            report.text.contains("2 test(s): AssertionError: 5 != 6"),
            "{}",
            report.text
        );
        assert!(
            report.text.contains("ConnectionError: socket missing"),
            "{}",
            report.text
        );
        assert!(
            report.text.contains("FAILED (failures=2, errors=1)"),
            "{}",
            report.text
        );

        let conn = report
            .items
            .iter()
            .find(|i| i.test.contains("test_connect"))
            .unwrap();
        assert_eq!(conn.stream, "stderr");
        let conn_slice = slice_lines(&err, conn.start, conn.end);
        assert!(conn_slice.contains("ERROR: test_connect"));
        assert!(conn_slice.contains("ConnectionError: socket missing"));
        assert!(report.text.len() < err.len() / 2);
    }

    #[test]
    fn unittest_fails_closed_on_crash() {
        let err = "Traceback (most recent call last):\nImportError: cannot import name 'foo'\n";
        assert!(format(Runner::Unittest, "", err, Some(1), DEFAULT_BUDGET).is_none());
    }

    // -----------------------------------------------------------------------
    // 3. Go `go test`
    // -----------------------------------------------------------------------

    #[test]
    fn go_test_collapses_many_ok_packages() {
        let mut out = String::new();
        for i in 1..=35 {
            out.push_str(&format!(
                "ok  \tgithub.com/acme/platform/pkg/service{i:02}\t0.{i:03}s\n"
            ));
        }
        out.push_str("?\tgithub.com/acme/platform/cmd/cli\t[no test files]\n");
        out.push_str("?\tgithub.com/acme/platform/cmd/worker\t[no test files]\n");

        let report = format(Runner::GoTest, &out, "", Some(0), DEFAULT_BUDGET).unwrap();
        assert!(report.items.is_empty());
        assert!(
            report
                .text
                .contains("go test: 35 passed package(s), 2 without tests [stdout:1-37]"),
            "{}",
            report.text
        );
        assert!(report.text.len() * 10 < out.len());
    }

    #[test]
    fn go_test_failures_data_race_panic_and_build_error() {
        let mut out = String::new();
        for i in 1..=25 {
            out.push_str(&format!("ok  \tgithub.com/acme/app/pkg/p{i:02}\t0.012s\n"));
        }
        out.push_str(concat!(
            "--- FAIL: TestOrder (0.02s)\n",
            "    --- FAIL: TestOrder/case_1 (0.01s)\n",
            "        order_test.go:42: expected status 200, got 500\n",
            "    --- FAIL: TestOrder/case_2 (0.01s)\n",
            "        order_test.go:42: expected status 200, got 500\n",
            "==================\n",
            "WARNING: DATA RACE\n",
            "Write at 0x00c00012a010 by goroutine 7:\n",
            "  github.com/acme/app/cache.(*Store).Set()\n",
            "      /repo/cache/store.go:42 +0x88\n\n",
            "Previous read at 0x00c00012a010 by goroutine 6:\n",
            "  github.com/acme/app/cache.(*Store).Get()\n",
            "      /repo/cache/store.go:28 +0x64\n",
            "==================\n",
            "panic: runtime error: index out of range [3] with length 2\n\n",
            "goroutine 19 [running]:\n",
            "github.com/acme/app/parser.Parse(...)\n",
            "\t/repo/parser/parse.go:91 +0x120\n",
            "FAIL\tgithub.com/acme/app/order\t0.140s\n",
            "FAIL\tgithub.com/acme/app/broken [build failed]\n",
        ));
        let err = "\
            # github.com/acme/app/broken [github.com/acme/app/broken.test]\n\
            broken/main_test.go:15:10: undefined: MissingSymbol\n";

        let report = format(Runner::GoTest, &out, err, Some(1), DEFAULT_BUDGET).unwrap();
        // 2 subtests (empty parent TestOrder folded away) + 1 DATA RACE + 1 panic + 1 build failed = 5
        assert_eq!(report.items.len(), 5, "{:#?}", report.items);
        assert_valid_pointers(&report, &out, err);
        assert!(
            report
                .text
                .contains("go test: 25 passed package(s) [stdout:1-25]"),
            "{}",
            report.text
        );
        assert!(
            report
                .text
                .contains("2 test(s): expected status 200, got 500"),
            "{}",
            report.text
        );
        assert!(
            report.text.contains("WARNING: DATA RACE"),
            "{}",
            report.text
        );
        assert!(
            report
                .text
                .contains("panic: runtime error: index out of range"),
            "{}",
            report.text
        );
        assert!(
            report
                .text
                .contains("[build failed] broken/main_test.go:15:10: undefined: MissingSymbol"),
            "{}",
            report.text
        );
        assert!(report.text.len() < out.len() + err.len());
    }

    #[test]
    fn go_test_fails_closed_on_missing_failure_details() {
        let out = "FAIL\tgithub.com/acme/app/mystery\t0.010s\n";
        assert!(format(Runner::GoTest, out, "", Some(1), DEFAULT_BUDGET).is_none());
    }

    // -----------------------------------------------------------------------
    // 4. .NET `dotnet test`
    // -----------------------------------------------------------------------

    #[test]
    fn dotnet_clean_pass_and_multi_failure_with_workspace_frame() {
        let mut pass_out = String::from(
            "  Determining projects to restore...\n\
               All projects are up-to-date for restore.\n\
               MyApp -> /repo/src/MyApp/bin/Debug/net8.0/MyApp.dll\n\
               MyApp.Tests -> /repo/tests/MyApp.Tests/bin/Debug/net8.0/MyApp.Tests.dll\n\
             Test run for /repo/tests/MyApp.Tests/bin/Debug/net8.0/MyApp.Tests.dll (.NETCoreApp,Version=v8.0)\n\
             Microsoft (R) Test Execution Command Line Tool Version 17.9.0\n\
             Starting test execution, please wait...\n\
             A total of 1 test files matched the specified pattern.\n",
        );
        for i in 1..=25 {
            pass_out.push_str(&format!(
                "  Passed MyApp.Tests.OrderTests.TestCase{i:02} [3 ms]\n"
            ));
        }
        pass_out.push_str(
            "\nPassed!  - Failed:     0, Passed:    25, Skipped:     0, Total:    25, Duration: 412 ms - MyApp.Tests.dll (net8.0)\n",
        );
        let pass = format(Runner::Dotnet, &pass_out, "", Some(0), DEFAULT_BUDGET).unwrap();
        assert!(pass.items.is_empty());
        assert!(
            pass.text
                .contains("Passed!  - Failed:     0, Passed:    25")
        );
        assert!(pass.text.len() < pass_out.len() / 5);

        let mut fail_out = String::from(
            "  Determining projects to restore...\n\
               All projects are up-to-date for restore.\n\
             Test run for /repo/tests/MyApp.Tests/bin/Debug/net8.0/MyApp.Tests.dll (.NETCoreApp,Version=v8.0)\n\
             Starting test execution, please wait...\n",
        );
        for i in 1..=15 {
            fail_out.push_str(&format!(
                "  Passed MyApp.Tests.OrderTests.Ok{i:02} [2 ms]\n"
            ));
        }
        fail_out.push_str(
            "  Failed MyApp.Tests.OrderTests.Create(qty: -1) [12 ms]\n\
               Error Message:\n\
                Assert.Equal() Failure: Values differ\n\
                Expected: 200\n\
                Actual:   400\n\
               Stack Trace:\n\
                  at System.RuntimeMethodHandle.InvokeMethod(Object target)\n\
                  at MyApp.Tests.OrderTests.Create(Int32 qty) in /repo/tests/OrderTests.cs:line 42\n\
               Failed MyApp.Tests.OrderTests.Create(qty: 0) [9 ms]\n\
               Error Message:\n\
                Assert.Equal() Failure: Values differ\n\
                Expected: 200\n\
                Actual:   400\n\
               Stack Trace:\n\
                  at MyApp.Tests.OrderTests.Create(Int32 qty) in /repo/tests/OrderTests.cs:line 42\n\
               Failed MyApp.Tests.BillingTests.Tax [15 ms]\n\
               Error Message:\n\
                System.InvalidOperationException : Currency not configured\n\
               Stack Trace:\n\
                  at MyApp.Billing.Calculate() in /repo/src/Billing.cs:line 77\n\n\
             Failed!  - Failed:     3, Passed:    15, Skipped:     0, Total:    18, Duration: 280 ms - MyApp.Tests.dll (net8.0)\n",
        );
        let report = format(Runner::Dotnet, &fail_out, "", Some(1), DEFAULT_BUDGET).unwrap();
        assert_eq!(report.items.len(), 3);
        assert_valid_pointers(&report, &fail_out, "");
        assert!(
            report
                .text
                .contains("2 test(s): MyApp.Tests.OrderTests.Create(...)"),
            "{}",
            report.text
        );
        assert!(
            report.text.contains("/repo/tests/OrderTests.cs:42"),
            "{}",
            report.text
        );
        assert!(
            report.text.contains("Currency not configured"),
            "{}",
            report.text
        );
        assert!(report.text.len() < fail_out.len() / 2);

        // Fail-closed on build crash before tests.
        let compile_err = "src/Order.cs(10,5): error CS1002: ; expected\nBuild FAILED.\n";
        assert!(format(Runner::Dotnet, compile_err, "", Some(1), DEFAULT_BUDGET).is_none());
    }

    // -----------------------------------------------------------------------
    // 5. Maven `mvn test`
    // -----------------------------------------------------------------------

    #[test]
    fn maven_pass_failures_reconciliation_and_fail_closed() {
        let mut pass_out = String::from(
            "[INFO] Scanning for projects...\n\
             [INFO] --- surefire:3.2.5:test (default-test) @ demo-app ---\n\
             [INFO] -------------------------------------------------------\n\
             [INFO]  T E S T S\n\
             [INFO] -------------------------------------------------------\n",
        );
        for i in 1..=20 {
            pass_out.push_str(&format!(
                "[INFO] Running com.example.Service{i:02}Test\n\
                 [INFO] Tests run: 5, Failures: 0, Errors: 0, Skipped: 0, Time elapsed: 0.120 s -- in com.example.Service{i:02}Test\n"
            ));
        }
        pass_out.push_str(
            "[INFO] \n\
             [INFO] Results:\n\
             [INFO] \n\
             [INFO] Tests run: 100, Failures: 0, Errors: 0, Skipped: 0\n\
             [INFO] \n\
             [INFO] BUILD SUCCESS\n",
        );
        let pass = format(Runner::Maven, &pass_out, "", Some(0), DEFAULT_BUDGET).unwrap();
        assert!(pass.items.is_empty());
        assert!(pass.text.contains("mvn test: 20 passed test class(es)"));
        assert!(
            pass.text
                .contains("Tests run: 100, Failures: 0, Errors: 0, Skipped: 0")
        );
        assert!(pass.text.len() < pass_out.len() / 8);

        let mut fail_out = String::from(
            "[INFO] Scanning for projects...\n\
             [INFO] --- surefire:3.2.5:test (default-test) @ demo-app ---\n\
             [INFO]  T E S T S\n",
        );
        for i in 1..=12 {
            fail_out.push_str(&format!(
                "[INFO] Running com.example.Pass{i:02}Test\n\
                 [INFO] Tests run: 4, Failures: 0, Errors: 0, Skipped: 0, Time elapsed: 0.050 s -- in com.example.Pass{i:02}Test\n"
            ));
        }
        fail_out.push_str(
            "[INFO] Running com.example.OrderTest\n\
             [ERROR] Tests run: 5, Failures: 2, Errors: 1, Skipped: 0, Time elapsed: 0.210 s <<< FAILURE! -- in com.example.OrderTest\n\
             [ERROR] com.example.OrderTest.testCreate -- Time elapsed: 0.041 s <<< FAILURE!\n\
             org.opentest4j.AssertionFailedError: expected: <200> but was: <500>\n\
             \tat org.junit.jupiter.api.AssertionFailureBuilder.build(AssertionFailureBuilder.java:151)\n\
             \tat com.example.OrderTest.testCreate(OrderTest.java:42)\n\
             [ERROR] com.example.OrderTest.testUpdate -- Time elapsed: 0.039 s <<< FAILURE!\n\
             org.opentest4j.AssertionFailedError: expected: <200> but was: <500>\n\
             \tat com.example.OrderTest.testUpdate(OrderTest.java:42)\n\
             [ERROR] com.example.OrderTest.testCharge -- Time elapsed: 0.022 s <<< ERROR!\n\
             java.lang.NullPointerException: Cannot invoke \"Gateway.pay()\" because \"gw\" is null\n\
             \tat com.example.OrderTest.testCharge(OrderTest.java:91)\n\
             [INFO] \n\
             [INFO] Results:\n\
             [INFO] \n\
             [ERROR] Failures: \n\
             [ERROR]   OrderTest.testCreate:42 expected: <200> but was: <500>\n\
             [ERROR]   OrderTest.testUpdate:42 expected: <200> but was: <500>\n\
             [ERROR] Errors: \n\
             [ERROR]   OrderTest.testCharge:91 » NullPointer Cannot invoke \"Gateway.pay()\"\n\
             [INFO] \n\
             [ERROR] Tests run: 53, Failures: 2, Errors: 1, Skipped: 0\n\
             [INFO] \n\
             [INFO] BUILD FAILURE\n",
        );

        let report = format(Runner::Maven, &fail_out, "", Some(1), DEFAULT_BUDGET).unwrap();
        // Must reconcile inline + summary blocks to exact 3 failures (never 6!).
        assert_eq!(report.items.len(), 3, "{:#?}", report.items);
        assert_valid_pointers(&report, &fail_out, "");
        assert!(
            report
                .text
                .contains("2 test(s): org.opentest4j.AssertionFailedError: expected: <200> but was: <500> · OrderTest.java:42"),
            "{}",
            report.text
        );
        assert!(
            report.text.contains("NullPointerException"),
            "{}",
            report.text
        );
        assert!(
            report
                .text
                .contains("[ERROR] Tests run: 53, Failures: 2, Errors: 1, Skipped: 0"),
            "{}",
            report.text
        );
        assert!(report.text.len() < fail_out.len() / 2);

        // Fail-closed on javac compilation failure.
        let compile_fail = "\
            [INFO] Compiling 12 source files\n\
            [ERROR] COMPILATION ERROR :\n\
            [ERROR] /repo/src/Foo.java:[10,5] cannot find symbol\n\
            [INFO] BUILD FAILURE\n";
        assert!(format(Runner::Maven, compile_fail, "", Some(1), DEFAULT_BUDGET).is_none());
    }

    // -----------------------------------------------------------------------
    // 6. Gradle `gradle test`
    // -----------------------------------------------------------------------

    #[test]
    fn gradle_pass_failures_and_fail_closed() {
        let mut pass_out = String::from(
            "> Task :core:compileJava UP-TO-DATE\n\
             > Task :core:compileTestJava UP-TO-DATE\n\
             > Task :core:test\n",
        );
        for i in 1..=25 {
            pass_out.push_str(&format!("com.example.CoreTest > testCase{i:02}() PASSED\n"));
        }
        pass_out.push_str(
            "\nBUILD SUCCESSFUL in 2s\n\
             3 actionable tasks: 1 executed, 2 up-to-date\n",
        );
        let pass = format(Runner::Gradle, &pass_out, "", Some(0), DEFAULT_BUDGET).unwrap();
        assert!(pass.items.is_empty());
        assert!(pass.text.contains("gradle test: 25 passed/skipped test(s)"));
        assert!(pass.text.contains("BUILD SUCCESSFUL in 2s"));
        assert!(pass.text.len() < pass_out.len() / 5);

        let mut fail_out = String::from(
            "> Task :api:compileJava UP-TO-DATE\n\
             > Task :api:test\n",
        );
        for i in 1..=20 {
            fail_out.push_str(&format!("com.example.ApiTest > testPass{i:02}() PASSED\n"));
        }
        fail_out.push_str(
            "\ncom.example.ApiTest > parse(String)[1] FAILED\n\
             \torg.opentest4j.AssertionFailedError: expected: <200> but was: <500> at ApiTest.java:42\n\
             \t\tCaused by: java.lang.IllegalStateException: empty body\n\n\
             com.example.ApiTest > parse(String)[2] FAILED\n\
             \torg.opentest4j.AssertionFailedError: expected: <200> but was: <500> at ApiTest.java:42\n\
             \t\tCaused by: java.lang.IllegalStateException: empty body\n\n\
             com.example.BillingTest > charge() FAILED\n\
             \tjava.lang.RuntimeException: timeout\n\
             \t\tat app//com.example.BillingTest.charge(BillingTest.java:71)\n\n\
             23 tests completed, 3 failed\n\n\
             > Task :api:test FAILED\n\n\
             BUILD FAILED in 4s\n",
        );
        let fail_err = "\
            FAILURE: Build failed with an exception.\n\n\
            * What went wrong:\n\
            Execution failed for task ':api:test'.\n\
            > There were failing tests. See the report at: file:///repo/api/build/reports/tests/test/index.html\n\n\
            * Try:\n\
            > Run with --stacktrace option to get the stack trace.\n";

        let report = format(Runner::Gradle, &fail_out, fail_err, Some(1), DEFAULT_BUDGET).unwrap();
        assert_eq!(report.items.len(), 3);
        assert!(report.covers_stderr);
        assert_valid_pointers(&report, &fail_out, fail_err);
        assert!(
            report
                .text
                .contains("2 test(s): com.example.ApiTest > parse(String)[...]"),
            "{}",
            report.text
        );
        assert!(
            report.text.contains("> Task :api:test FAILED"),
            "{}",
            report.text
        );
        assert!(
            report.text.contains("23 tests completed, 3 failed"),
            "{}",
            report.text
        );
        assert!(report.text.len() < (fail_out.len() + fail_err.len()) / 2);

        // Fail-closed on compileJava failure.
        let compile_fail = "> Task :api:compileJava FAILED\nBUILD FAILED in 1s\n";
        assert!(format(Runner::Gradle, compile_fail, "", Some(1), DEFAULT_BUDGET).is_none());
    }

    // -----------------------------------------------------------------------
    // 7. Swift `swift test` (XCTest + Swift Testing)
    // -----------------------------------------------------------------------

    #[test]
    fn swift_xctest_and_swift_testing_pass_fail_and_fail_closed() {
        let mut pass_out = String::from(
            "Building for debugging...\n\
             [1/3] Compiling MyPkg Order.swift\n\
             Build complete! (0.85s)\n\
             Test Suite 'All tests' started at 2026-11-25 10:00:00.000.\n\
             Test Suite 'MyPkgTests.xctest' started at 2026-11-25 10:00:00.001.\n\
             Test Suite 'OrderTests' started at 2026-11-25 10:00:00.002.\n",
        );
        for i in 1..=25 {
            pass_out.push_str(&format!(
                "Test Case '-[MyPkgTests.OrderTests testCase{i:02}]' started.\n\
                 Test Case '-[MyPkgTests.OrderTests testCase{i:02}]' passed (0.001 seconds).\n"
            ));
        }
        pass_out.push_str(
            "Test Suite 'OrderTests' passed at 2026-11-25 10:00:00.050.\n\
             \t Executed 25 tests, with 0 failures (0 unexpected) in 0.025 (0.048) seconds\n\
             Test Suite 'All tests' passed at 2026-11-25 10:00:00.051.\n\
             \t Executed 25 tests, with 0 failures (0 unexpected) in 0.025 (0.050) seconds\n",
        );
        let pass = format(Runner::Swift, &pass_out, "", Some(0), DEFAULT_BUDGET).unwrap();
        assert!(pass.items.is_empty());
        assert!(pass.text.contains("swift test: 25 passed test(s)"));
        assert!(pass.text.contains("Executed 25 tests, with 0 failures"));
        assert!(pass.text.len() < pass_out.len() / 10);

        // Mixed XCTest + Swift Testing failures!
        let mut fail_out = String::from(
            "Building for debugging...\n\
             Build complete! (0.40s)\n\
             Test Suite 'All tests' started at 2026-11-25 10:00:00.000.\n",
        );
        for i in 1..=15 {
            fail_out.push_str(&format!(
                "Test Case 'OrderTests.testOk{i:02}' started.\n\
                 Test Case 'OrderTests.testOk{i:02}' passed (0.001 seconds).\n"
            ));
        }
        fail_out.push_str(
            "Test Case 'OrderTests.testTotal' started.\n\
             /repo/Tests/OrderTests.swift:42: error: OrderTests.testTotal : XCTAssertEqual failed: (\"500\") is not equal to (\"200\")\n\
             Test Case 'OrderTests.testTotal' failed (0.003 seconds).\n\
             Test Suite 'All tests' failed at 2026-11-25 10:00:00.100.\n\
             \t Executed 16 tests, with 1 failure (0 unexpected) in 0.020 (0.030) seconds\n\
             ◇ Test run started.\n\
             ◇ Suite \"ParserTests\" started.\n\
             ✔ Test \"parses valid header\" passed after 0.001 seconds.\n\
             ✘ Test \"rejects empty body\" recorded an issue at ParserTests.swift:18:5: Expectation failed: (code → 500) == 400\n\
             ✘ Test \"rejects empty body\" failed after 0.002 seconds with 1 issue.\n\
             ✘ Test run with 2 tests failed after 0.005 seconds with 1 issue.\n",
        );
        let report = format(Runner::Swift, &fail_out, "", Some(1), DEFAULT_BUDGET).unwrap();
        assert_eq!(report.items.len(), 2, "{:#?}", report.items);
        assert_valid_pointers(&report, &fail_out, "");
        assert!(
            report.text.contains("XCTAssertEqual failed"),
            "{}",
            report.text
        );
        assert!(
            report
                .text
                .contains("Expectation failed: (code → 500) == 400"),
            "{}",
            report.text
        );
        assert!(
            report.text.contains("Executed 16 tests, with 1 failure"),
            "{}",
            report.text
        );
        assert!(
            report.text.contains("Test run with 2 tests failed"),
            "{}",
            report.text
        );
        assert!(report.text.len() < fail_out.len() / 2);

        // Fail-closed on Swift compiler error.
        let compile_err = "/repo/Sources/App.swift:12:5: error: cannot find 'foo' in scope\n";
        assert!(format(Runner::Swift, "", compile_err, Some(1), DEFAULT_BUDGET).is_none());
    }

    // -----------------------------------------------------------------------
    // 8. CTest
    // -----------------------------------------------------------------------

    #[test]
    fn ctest_pass_failures_and_fail_closed() {
        let mut pass_out = String::from("Test project /repo/build\n");
        for i in 1..=30 {
            let tag = format!("#{i}");
            pass_out.push_str(&format!(
                "      Start {i:>2}: test_unit_{i:02}\n\
                 {i:>2}/30 Test {tag:>3}: test_unit_{i:02} ......................   Passed    0.01 sec\n"
            ));
        }
        pass_out.push_str(
            "\n100% tests passed, 0 tests failed out of 30\n\n\
             Total Test time (real) =   0.35 sec\n",
        );
        let pass = format(Runner::Ctest, &pass_out, "", Some(0), DEFAULT_BUDGET).unwrap();
        assert!(pass.items.is_empty());
        assert!(pass.text.contains("ctest: 30 passed test(s)"));
        assert!(
            pass.text
                .contains("100% tests passed, 0 tests failed out of 30")
        );
        assert!(pass.text.len() < pass_out.len() / 10);

        let mut fail_out = String::from("Test project /repo/build\n");
        for i in 1..=18 {
            let tag = format!("#{i}");
            fail_out.push_str(&format!(
                "      Start {i:>2}: test_ok_{i:02}\n\
                 {i:>2}/20 Test {tag:>3}: test_ok_{i:02} ........................   Passed    0.01 sec\n"
            ));
        }
        fail_out.push_str(
            "      Start 19: test_parser\n\
             19/20 Test #19: test_parser ......................***Failed    0.15 sec\n\
             Running parser suite...\n\
             tests/parser_test.cpp:42: Assertion `status == 200` failed.\n\
                   Start 20: test_network\n\
             20/20 Test #20: test_network .....................***Timeout   5.00 sec\n\n\
             90% tests passed, 2 tests failed out of 20\n\n\
             Total Test time (real) =   5.35 sec\n\n\
             The following tests FAILED:\n\
             \t 19 - test_parser (Failed)\n\
             \t 20 - test_network (Timeout)\n",
        );
        let fail_err = "Errors while running CTest\n";

        let report = format(Runner::Ctest, &fail_out, fail_err, Some(8), DEFAULT_BUDGET).unwrap();
        assert_eq!(report.items.len(), 2, "{:#?}", report.items);
        assert!(report.covers_stderr);
        assert_valid_pointers(&report, &fail_out, fail_err);
        assert!(
            report
                .text
                .contains("tests/parser_test.cpp:42: Assertion `status == 200` failed."),
            "{}",
            report.text
        );
        assert!(
            report.text.contains("test_network · Timeout"),
            "{}",
            report.text
        );
        assert!(
            report
                .text
                .contains("90% tests passed, 2 tests failed out of 20")
        );
        assert!(report.text.len() < fail_out.len() / 3);

        // Fail-closed if summary reports 3 failed but only 1 parsed.
        let bad = "1/3 Test #1: only_one ...***Failed 0.1 sec\n67% tests passed, 3 tests failed out of 3\n";
        assert!(format(Runner::Ctest, bad, "", Some(8), DEFAULT_BUDGET).is_none());
    }

    // -----------------------------------------------------------------------
    // 9. Elixir `mix test`
    // -----------------------------------------------------------------------

    #[test]
    fn mix_pass_failures_and_fail_closed() {
        let mut pass_out = String::from(
            "Compiling 2 files (.ex)\n\
             Running ExUnit with seed: 123456, max_cases: 16\n\n",
        );
        for i in 1..=25 {
            pass_out.push_str(&format!("  * test order case {i:02} (1.2ms) [L#{i}]\n"));
        }
        pass_out.push_str(
            "\nFinished in 0.4 seconds (0.1s async, 0.3s sync)\n\
             25 tests, 0 failures\n\n\
             Randomized with seed 123456\n",
        );
        let pass = format(Runner::Mix, &pass_out, "", Some(0), DEFAULT_BUDGET).unwrap();
        assert!(pass.items.is_empty());
        assert!(pass.text.contains("mix test: 25 passed/progress line(s)"));
        assert!(pass.text.contains("25 tests, 0 failures"));
        assert!(pass.text.len() < pass_out.len() / 6);

        let fail_out = concat!(
            "Running ExUnit with seed: 987654, max_cases: 16\n\n",
            "......................\n\n",
            "  1) test creates an order (MyApp.OrderTest)\n",
            "     test/my_app/order_test.exs:42\n",
            "     Assertion with == failed\n",
            "     code:  assert Order.create(params) == {:ok, 200}\n",
            "     left:  {:error, :invalid}\n",
            "     right: {:ok, 200}\n",
            "     stacktrace:\n",
            "       test/my_app/order_test.exs:45: (test)\n\n",
            "  2) test updates an order (MyApp.OrderTest)\n",
            "     test/my_app/order_test.exs:42\n",
            "     Assertion with == failed\n",
            "     code:  assert Order.create(params) == {:ok, 200}\n",
            "     left:  {:error, :invalid}\n",
            "     right: {:ok, 200}\n",
            "     stacktrace:\n",
            "       test/my_app/order_test.exs:60: (test)\n\n",
            "  3) test charges card (MyApp.BillingTest)\n",
            "     test/my_app/billing_test.exs:18\n",
            "     ** (RuntimeError) gateway unavailable\n",
            "     stacktrace:\n",
            "       (my_app 0.1.0) lib/my_app/billing.ex:33: MyApp.Billing.charge/1\n",
            "       test/my_app/billing_test.exs:20: (test)\n\n",
            "Finished in 0.5 seconds (0.2s async, 0.3s sync)\n",
            "25 tests, 3 failures\n\n",
            "Randomized with seed 987654\n",
        );

        let report = format(Runner::Mix, fail_out, "", Some(2), DEFAULT_BUDGET).unwrap();
        assert_eq!(report.items.len(), 3, "{:#?}", report.items);
        assert_valid_pointers(&report, fail_out, "");
        assert!(
            report
                .text
                .contains("2 test(s): Assertion with == failed · test/my_app/order_test.exs:42"),
            "{}",
            report.text
        );
        assert!(
            report
                .text
                .contains("** (RuntimeError) gateway unavailable"),
            "{}",
            report.text
        );
        assert!(
            report.text.contains("25 tests, 3 failures"),
            "{}",
            report.text
        );
        assert!(report.text.len() < fail_out.len());

        // Fail-closed on Elixir CompileError.
        let compile_err = "** (CompileError) lib/my_app/order.ex:12: undefined function foo/1\n";
        assert!(format(Runner::Mix, "", compile_err, Some(1), DEFAULT_BUDGET).is_none());
    }

    // -----------------------------------------------------------------------
    // 10. Deno `deno test`
    // -----------------------------------------------------------------------

    #[test]
    fn deno_pass_failures_and_fail_closed() {
        let mut pass_out = String::from("running 30 tests from ./tests/orders_test.ts\n");
        for i in 1..=30 {
            pass_out.push_str(&format!("order case {i:02} ... ok (2ms)\n"));
        }
        pass_out.push_str("\nok | 30 passed | 0 failed (88ms)\n");
        let pass = format(Runner::Deno, &pass_out, "", Some(0), DEFAULT_BUDGET).unwrap();
        assert!(pass.items.is_empty());
        assert!(pass.text.contains("deno test: 30 passed/ignored test(s)"));
        assert!(pass.text.contains("ok | 30 passed | 0 failed (88ms)"));
        assert!(pass.text.len() < pass_out.len() / 6);

        let mut fail_out = String::from("running 22 tests from ./tests/parser_test.ts\n");
        for i in 1..=20 {
            fail_out.push_str(&format!("valid case {i:02} ... ok (1ms)\n"));
        }
        fail_out.push_str(
            "parses header ... FAILED (4ms)\n\
             validates email ... FAILED (3ms)\n\n\
             ERRORS\n\n\
             parses header => ./tests/parser_test.ts:14:6\n\
             error: AssertionError: Values are not equal.\n\n\n\
                 [Diff] Actual / Expected\n\n\n\
             -   500\n\
             +   200\n\n\
               throw new AssertionError(message);\n\
                     ^\n\
                 at assertEquals (https://deno.land/std@0.224.0/assert/assert_equals.ts:51:9)\n\
                 at file:///repo/tests/parser_test.ts:18:3\n\n\
             validates email => ./tests/user_test.ts:22:6\n\
             error: TypeError: Cannot read properties of undefined (reading 'trim')\n\
                 at validateEmail (file:///repo/src/user.ts:9:14)\n\
                 at file:///repo/tests/user_test.ts:24:3\n\n\
             FAILURES\n\n\
             parses header => ./tests/parser_test.ts:14:6\n\
             validates email => ./tests/user_test.ts:22:6\n\n\
             FAILED | 20 passed | 2 failed (64ms)\n",
        );

        let report = format(Runner::Deno, &fail_out, "", Some(1), DEFAULT_BUDGET).unwrap();
        // Must deduplicate FAILURES section against ERRORS (exact 2 failures!).
        assert_eq!(report.items.len(), 2, "{:#?}", report.items);
        assert_valid_pointers(&report, &fail_out, "");
        assert!(
            report.text.contains(
                "AssertionError: Values are not equal. · /repo/tests/parser_test.ts:18:3"
            ),
            "{}",
            report.text
        );
        assert!(
            report
                .text
                .contains("TypeError: Cannot read properties of undefined"),
            "{}",
            report.text
        );
        assert!(report.text.contains("FAILED | 20 passed | 2 failed (64ms)"));
        assert!(report.text.len() < fail_out.len() / 2);

        // Fail-closed on Deno typecheck failure before tests run.
        let ts_err = "TS2345 [ERROR]: Argument of type 'string' is not assignable to parameter of type 'number'.\n";
        assert!(format(Runner::Deno, "", ts_err, Some(1), DEFAULT_BUDGET).is_none());
    }

    // -----------------------------------------------------------------------
    // Cross-Cutting Invariants: ANSI stripping, Budget, Summary Item Bridge
    // -----------------------------------------------------------------------

    #[test]
    fn ansi_codes_budget_tightening_and_summary_item_conversion() {
        let mut colored = String::from(
            "\x1b[1m============================= test session starts ==============================\x1b[0m\n\
             collected 10 items\n\n\
             =================================== FAILURES ===================================\n",
        );
        for i in 1..=10 {
            colored.push_str(&format!(
                "\x1b[31m___________________________ test_item_{i:02} ___________________________\x1b[0m\n\
                 \x1b[31mE       RuntimeError: db pool exhausted at 2026-11-25T16:57:{i:02}Z\x1b[0m\n\
                 tests/test_db.py:77: RuntimeError\n"
            ));
        }
        colored.push_str(
            "\x1b[31m============================== 10 failed in 0.42s ==============================\x1b[0m\n",
        );

        // Tight budget forces headline-tier compaction while staying strictly <= budget.
        let tight = format(Runner::Pytest, &colored, "", Some(1), 240).unwrap();
        assert!(
            tight.text.len() <= 240,
            "got {}:\n{}",
            tight.text.len(),
            tight.text
        );
        assert_eq!(tight.items.len(), 10);
        // Volatile timestamps normalized -> all 10 items share identical grouping key!
        assert!(tight.items.iter().all(|i| i.key == tight.items[0].key));
        // Impossibly tiny budget fails closed rather than truncating arbitrarily.
        assert!(format(Runner::Pytest, &colored, "", Some(1), 20).is_none());

        // Verify bridge to `summary::Item`.
        let summary_item = tight.items[0].to_summary_item();
        assert_eq!(summary_item.name, tight.items[0].test);
        assert_eq!(summary_item.first, tight.items[0].start);
        assert_eq!(summary_item.last, tight.items[0].end);
        assert!(!summary_item.digest.is_empty());
    }

    #[test]
    fn additional_edge_cases_verbose_go_tb_no_stderr_preservation_and_size_guard() {
        // 1. Go `-v` mode attaches pre-fail logs printed between `=== RUN` and `--- FAIL:`.
        let mut go_v = String::new();
        for i in 1..=15 {
            go_v.push_str(&format!(
                "=== RUN   TestOk{i:02}\n--- PASS: TestOk{i:02} (0.00s)\n"
            ));
        }
        go_v.push_str(concat!(
            "=== RUN   TestRefund\n",
            "    refund_test.go:27: expected refund 100, got 0\n",
            "--- FAIL: TestRefund (0.01s)\n",
            "FAIL\n",
            "FAIL\texample.com/app/refund\t0.042s\n",
        ));
        let go_rep = format(Runner::GoTest, &go_v, "", Some(1), DEFAULT_BUDGET).unwrap();
        assert_eq!(go_rep.items.len(), 1);
        assert_eq!(go_rep.items[0].test, "TestRefund");
        assert!(
            go_rep.items[0]
                .cause
                .contains("expected refund 100, got 0 · refund_test.go:27"),
            "{:?}",
            go_rep.items[0]
        );
        assert_valid_pointers(&go_rep, &go_v, "");

        // 2. Pytest `--tb=no` falls back to `short test summary info`, and huge unrelated
        //    stderr keeps `covers_stderr == false` so stderr diagnostics are never hidden.
        let mut pytest_tb_no = String::from(
            "============================= test session starts ==============================\n\
             collected 20 items\n\n",
        );
        for i in 1..=18 {
            pytest_tb_no.push_str(&format!("tests/test_x.py::test_ok_{i:02} PASSED\n"));
        }
        pytest_tb_no.push_str(concat!(
            "tests/test_x.py::test_a FAILED\n",
            "tests/test_x.py::test_b FAILED\n",
            "=========================== short test summary info ============================\n",
            "FAILED tests/test_x.py::test_a - KeyError: 'token'\n",
            "FAILED tests/test_x.py::test_b - KeyError: 'token'\n",
            "========================= 2 failed, 18 passed in 0.30s =========================\n",
        ));
        let mut big_stderr = String::new();
        for i in 1..=30 {
            big_stderr.push_str(&format!("custom stderr warning line {i:02}\n"));
        }
        let py_rep = format(
            Runner::Pytest,
            &pytest_tb_no,
            &big_stderr,
            Some(1),
            DEFAULT_BUDGET,
        )
        .unwrap();
        assert_eq!(py_rep.items.len(), 2);
        assert!(
            !py_rep.covers_stderr,
            "large unrelated stderr must not be marked covered"
        );
        assert!(
            py_rep.text.contains("2 test(s): KeyError: 'token'"),
            "{}",
            py_rep.text
        );

        // 3. Strict size-reduction guard: compact output must be strictly smaller than raw.
        let tiny_pass = "ok  \tpkg/a\t0.01s\n";
        assert!(format(Runner::GoTest, tiny_pass, "", Some(0), DEFAULT_BUDGET).is_none());

        // 4. Nonzero exit code contradicting a clean passing summary fails closed
        //    even when the input would otherwise compact cleanly on exit 0.
        let mut clean_pass = String::from("running 30 tests from ./tests/orders_test.ts\n");
        for i in 1..=30 {
            clean_pass.push_str(&format!("order case {i:02} ... ok (2ms)\n"));
        }
        clean_pass.push_str("\nok | 30 passed | 0 failed (50ms)\n");
        assert!(format(Runner::Deno, &clean_pass, "", Some(0), DEFAULT_BUDGET).is_some());
        assert!(format(Runner::Deno, &clean_pass, "", Some(1), DEFAULT_BUDGET).is_none());

        // 5. Swift Testing: 1 failing test with 2 `#expect` issues must pass fail-closed check.
        let mut swift_multi = String::from("◇ Test run started.\n");
        for i in 1..=15 {
            swift_multi.push_str(&format!(
                "✔ Test \"ok case {i:02}\" passed after 0.001 seconds.\n"
            ));
        }
        swift_multi.push_str(concat!(
            "✘ Test \"validates payload\" recorded an issue at PayloadTests.swift:12:5: Expectation failed: a == 1\n",
            "✘ Test \"validates payload\" recorded an issue at PayloadTests.swift:14:5: Expectation failed: b == 2\n",
            "✘ Test \"validates payload\" failed after 0.002 seconds with 2 issues.\n",
            "✘ Test run with 16 tests failed after 0.020 seconds with 2 issues.\n",
        ));
        let sw_rep = format(Runner::Swift, &swift_multi, "", Some(1), DEFAULT_BUDGET).unwrap();
        assert_eq!(sw_rep.items.len(), 1);
        assert!(sw_rep.text.contains("Expectation failed: a == 1"));
        assert!(sw_rep.text.contains("Expectation failed: b == 2"));
        assert_valid_pointers(&sw_rep, &swift_multi, "");
    }

    #[test]
    fn measured_byte_reductions_all_ten_runners() {
        // Measure realistic pass & failure reductions for all 10 runners.
        let mut cases: Vec<(&str, Runner, String, String, Option<i32>)> = Vec::new();

        // 1. Pytest (50 parametrized + 1 error + 1 failure)
        let mut py = String::from(
            "============================= test session starts ==============================\n\
             collected 55 items / 1 error\n\n\
             ==================================== ERRORS ====================================\n\
             _____________________ ERROR collecting tests/test_broken.py ____________________\n\
             tests/test_broken.py:3: in <module>\n\
                 import missing_pkg\n\
             E   ModuleNotFoundError: No module named 'missing_pkg'\n\
             =================================== FAILURES ===================================\n",
        );
        for i in 1..=50 {
            py.push_str(&format!(
                "___________________________ test_parse[case_{i}] ___________________________\n\
                 E       AssertionError: expected status 200, got 500\n\
                 tests/test_parser.py:42: AssertionError\n"
            ));
        }
        py.push_str(
            "=========================== short test summary info ============================\n",
        );
        for i in 1..=50 {
            py.push_str(&format!(
                "FAILED tests/test_parser.py::test_parse[case_{i}] - AssertionError: expected status 200, got 500\n"
            ));
        }
        py.push_str(
            "ERROR tests/test_broken.py - ModuleNotFoundError: No module named 'missing_pkg'\n",
        );
        py.push_str(
            "=================== 50 failed, 3 passed, 1 error in 2.41s ======================\n",
        );
        cases.push((
            "pytest (50 param + err)",
            Runner::Pytest,
            py,
            String::new(),
            Some(1),
        ));

        // 2. Unittest (20 ok + 2 dup fail + 1 error on stderr)
        let mut ut = String::new();
        for i in 1..=20 {
            ut.push_str(&format!(
                "test_ok_{i:02} (tests.test_calc.TestCalc) ... ok\n"
            ));
        }
        ut.push_str(concat!(
            "======================================================================\n",
            "FAIL: test_a (tests.test_calc.TestCalc)\n",
            "----------------------------------------------------------------------\n",
            "Traceback (most recent call last):\n",
            "  File \"/repo/tests/test_calc.py\", line 31, in test_a\n",
            "    self.assertEqual(div(10, 2), 6)\n",
            "AssertionError: 5 != 6\n\n",
            "======================================================================\n",
            "FAIL: test_b (tests.test_calc.TestCalc)\n",
            "----------------------------------------------------------------------\n",
            "Traceback (most recent call last):\n",
            "  File \"/repo/tests/test_calc.py\", line 31, in test_b\n",
            "    self.assertEqual(div(10, 2), 6)\n",
            "AssertionError: 5 != 6\n\n",
            "----------------------------------------------------------------------\n",
            "Ran 22 tests in 0.088s\n\n",
            "FAILED (failures=2)\n",
        ));
        cases.push((
            "unittest (22 tests, 2 fail)",
            Runner::Unittest,
            String::new(),
            ut,
            Some(1),
        ));

        // 3. Go test (35 ok pkgs + 2 subtests + race + panic)
        let mut go = String::new();
        for i in 1..=35 {
            go.push_str(&format!(
                "ok  \tgithub.com/acme/platform/pkg/service{i:02}\t0.015s\n"
            ));
        }
        go.push_str(concat!(
            "--- FAIL: TestOrder (0.02s)\n",
            "    --- FAIL: TestOrder/case_1 (0.01s)\n",
            "        order_test.go:42: expected 200, got 500\n",
            "    --- FAIL: TestOrder/case_2 (0.01s)\n",
            "        order_test.go:42: expected 200, got 500\n",
            "FAIL\tgithub.com/acme/platform/pkg/order\t0.100s\n",
        ));
        cases.push((
            "go test (35 ok + 2 fail)",
            Runner::GoTest,
            go,
            String::new(),
            Some(1),
        ));

        // 4. Dotnet (25 passed + 2 failed)
        let mut dn = String::from(
            "  Determining projects to restore...\n\
             Test run for /repo/tests/MyApp.Tests/bin/Debug/net8.0/MyApp.Tests.dll (.NETCoreApp,Version=v8.0)\n",
        );
        for i in 1..=25 {
            dn.push_str(&format!(
                "  Passed MyApp.Tests.OrderTests.Ok{i:02} [2 ms]\n"
            ));
        }
        dn.push_str(concat!(
            "  Failed MyApp.Tests.OrderTests.Create(qty: -1) [12 ms]\n",
            "  Error Message:\n",
            "   Assert.Equal() Failure: Expected 200, Actual 400\n",
            "  Stack Trace:\n",
            "     at MyApp.Tests.OrderTests.Create(Int32 qty) in /repo/tests/OrderTests.cs:line 42\n",
            "  Failed MyApp.Tests.OrderTests.Create(qty: 0) [9 ms]\n",
            "  Error Message:\n",
            "   Assert.Equal() Failure: Expected 200, Actual 400\n",
            "  Stack Trace:\n",
            "     at MyApp.Tests.OrderTests.Create(Int32 qty) in /repo/tests/OrderTests.cs:line 42\n",
            "Failed!  - Failed:     2, Passed:    25, Skipped:     0, Total:    27, Duration: 280 ms - MyApp.Tests.dll (net8.0)\n",
        ));
        cases.push((
            "dotnet test (25 ok + 2 fail)",
            Runner::Dotnet,
            dn,
            String::new(),
            Some(1),
        ));

        // 5. Maven (20 classes + 2 failures)
        let mut mv = String::from("[INFO] Scanning for projects...\n[INFO]  T E S T S\n");
        for i in 1..=20 {
            mv.push_str(&format!(
                "[INFO] Running com.example.Pass{i:02}Test\n\
                 [INFO] Tests run: 5, Failures: 0, Errors: 0, Skipped: 0, Time elapsed: 0.050 s -- in com.example.Pass{i:02}Test\n"
            ));
        }
        mv.push_str(concat!(
            "[INFO] Results:\n",
            "[ERROR] Failures:\n",
            "[ERROR]   OrderTest.testCreate:42 expected: <200> but was: <500>\n",
            "[ERROR]   OrderTest.testUpdate:42 expected: <200> but was: <500>\n",
            "[ERROR] Tests run: 102, Failures: 2, Errors: 0, Skipped: 0\n",
            "[INFO] BUILD FAILURE\n",
        ));
        cases.push((
            "mvn test (20 cls + 2 fail)",
            Runner::Maven,
            mv,
            String::new(),
            Some(1),
        ));

        // 6. Gradle (25 passed + 2 failed)
        let mut gr = String::from("> Task :api:test\n");
        for i in 1..=25 {
            gr.push_str(&format!("com.example.ApiTest > testPass{i:02}() PASSED\n"));
        }
        gr.push_str(concat!(
            "com.example.ApiTest > parse(String)[1] FAILED\n",
            "\torg.opentest4j.AssertionFailedError: expected 200 at ApiTest.java:42\n",
            "com.example.ApiTest > parse(String)[2] FAILED\n",
            "\torg.opentest4j.AssertionFailedError: expected 200 at ApiTest.java:42\n",
            "27 tests completed, 2 failed\n",
            "> Task :api:test FAILED\n",
            "BUILD FAILED in 4s\n",
        ));
        cases.push((
            "gradle test (25 ok + 2 fail)",
            Runner::Gradle,
            gr,
            String::new(),
            Some(1),
        ));

        // 7. Swift (25 XCTest ok + 1 fail)
        let mut sw = String::from(
            "Building for debugging...\nBuild complete! (0.40s)\nTest Suite 'All tests' started at 2026-11-25 10:00:00.000.\n",
        );
        for i in 1..=25 {
            sw.push_str(&format!(
                "Test Case 'OrderTests.testOk{i:02}' started.\nTest Case 'OrderTests.testOk{i:02}' passed (0.001 seconds).\n"
            ));
        }
        sw.push_str(concat!(
            "Test Case 'OrderTests.testTotal' started.\n",
            "/repo/Tests/OrderTests.swift:42: error: OrderTests.testTotal : XCTAssertEqual failed: (\"500\") is not equal to (\"200\")\n",
            "Test Case 'OrderTests.testTotal' failed (0.003 seconds).\n",
            "Test Suite 'All tests' failed at 2026-11-25 10:00:00.100.\n",
            "\t Executed 26 tests, with 1 failure (0 unexpected) in 0.020 (0.030) seconds\n",
        ));
        cases.push((
            "swift test (25 ok + 1 fail)",
            Runner::Swift,
            sw,
            String::new(),
            Some(1),
        ));

        // 8. CTest (25 passed + 2 failed)
        let mut ct = String::from("Test project /repo/build\n");
        for i in 1..=25 {
            let tag = format!("#{i}");
            ct.push_str(&format!(
                "      Start {i:>2}: test_ok_{i:02}\n{i:>2}/27 Test {tag:>3}: test_ok_{i:02} ........................   Passed    0.01 sec\n"
            ));
        }
        ct.push_str(concat!(
            "      Start 26: test_parser\n",
            "26/27 Test #26: test_parser ......................***Failed    0.15 sec\n",
            "tests/parser_test.cpp:42: Assertion `status == 200` failed.\n",
            "      Start 27: test_network\n",
            "27/27 Test #27: test_network .....................***Timeout   5.00 sec\n",
            "93% tests passed, 2 tests failed out of 27\n",
            "Total Test time (real) =   5.35 sec\n",
        ));
        cases.push((
            "ctest (25 ok + 2 fail)",
            Runner::Ctest,
            ct,
            String::new(),
            Some(8),
        ));

        // 9. Mix (25 trace pass + 2 dup failures)
        let mut mx = String::from("Running ExUnit with seed: 123456, max_cases: 16\n");
        for i in 1..=25 {
            mx.push_str(&format!("  * test order case {i:02} (1.2ms) [L#{i}]\n"));
        }
        mx.push_str(concat!(
            "  1) test creates an order (MyApp.OrderTest)\n",
            "     test/my_app/order_test.exs:42\n",
            "     Assertion with == failed\n",
            "     left:  {:error, :invalid}\n",
            "     right: {:ok, 200}\n",
            "     stacktrace:\n",
            "       test/my_app/order_test.exs:45: (test)\n\n",
            "  2) test updates an order (MyApp.OrderTest)\n",
            "     test/my_app/order_test.exs:42\n",
            "     Assertion with == failed\n",
            "     left:  {:error, :invalid}\n",
            "     right: {:ok, 200}\n",
            "     stacktrace:\n",
            "       test/my_app/order_test.exs:60: (test)\n\n",
            "Finished in 0.5 seconds (0.2s async, 0.3s sync)\n",
            "27 tests, 2 failures\n",
        ));
        cases.push((
            "mix test (25 ok + 2 fail)",
            Runner::Mix,
            mx,
            String::new(),
            Some(2),
        ));

        // 10. Deno (25 ok + 2 failures)
        let mut dn_ts = String::from("running 27 tests from ./tests/parser_test.ts\n");
        for i in 1..=25 {
            dn_ts.push_str(&format!("valid case {i:02} ... ok (1ms)\n"));
        }
        dn_ts.push_str(concat!(
            "parses header ... FAILED (4ms)\n",
            "validates email ... FAILED (3ms)\n\n",
            "ERRORS\n\n",
            "parses header => ./tests/parser_test.ts:14:6\n",
            "error: AssertionError: Values are not equal.\n",
            "    at file:///repo/tests/parser_test.ts:18:3\n\n",
            "validates email => ./tests/user_test.ts:22:6\n",
            "error: TypeError: Cannot read properties of undefined\n",
            "    at file:///repo/src/user.ts:9:14\n\n",
            "FAILURES\n\n",
            "parses header => ./tests/parser_test.ts:14:6\n",
            "validates email => ./tests/user_test.ts:22:6\n\n",
            "FAILED | 25 passed | 2 failed (64ms)\n",
        ));
        cases.push((
            "deno test (25 ok + 2 fail)",
            Runner::Deno,
            dn_ts,
            String::new(),
            Some(1),
        ));

        for (label, runner, out, err, code) in cases {
            let raw = out.len() + err.len();
            let rep = format(runner, &out, &err, code, DEFAULT_BUDGET)
                .unwrap_or_else(|| panic!("{label} unexpectedly returned None"));
            let pct = 100.0 * (1.0 - (rep.text.len() as f64 / raw as f64));
            println!(
                "BYTE_REDUCTION | {label:<28} | raw={raw:>5} B -> compact={:>4} B ({pct:.1}% saved)",
                rep.text.len()
            );
            assert!(rep.text.len() < raw, "{label} not smaller");
            assert_valid_pointers(&rep, &out, &err);
        }
    }

    // -----------------------------------------------------------------------
    // 11. Flutter & Dart (`flutter test` / `dart test`)
    // -----------------------------------------------------------------------

    #[test]
    fn flutter_test_passing_run_and_multi_failure_dedup() {
        // 1. Noisy passing progress run collapses to clean pass summary.
        let mut pass_out = String::from("00:00 +0: loading test/widget_test.dart\n");
        for i in 1..=40 {
            pass_out.push_str(&format!(
                "00:{:02} +{i}: test/widget_test.dart: widget scenario {i:02} renders expected state\n",
                i / 10
            ));
        }
        pass_out.push_str("00:05 +40: All tests passed!\n");

        let pass = format(Runner::DartTest, &pass_out, "", Some(0), DEFAULT_BUDGET).unwrap();
        let pass_pct = 100.0 * (1.0 - (pass.text.len() as f64 / pass_out.len() as f64));
        println!(
            "flutter test pass: {} B -> {} B (-{pass_pct:.1}%)",
            pass_out.len(),
            pass.text.len()
        );
        assert!(pass.items.is_empty());
        assert!(pass.covers_stderr);
        assert!(
            pass.text
                .contains("dart test: 41 progress/pass line(s) [stdout:1-41]"),
            "{}",
            pass.text
        );
        assert!(
            pass.text.contains("00:05 +40: All tests passed!"),
            "{}",
            pass.text
        );
        assert!(pass.text.len() < pass_out.len() / 5, "{}", pass.text);

        // 2. Multi-failure run: two identical root causes (volatile ts/hex normalized) + Flutter widget exception.
        let mut fail_out = String::from("00:00 +0: loading test/auth_test.dart\n");
        for i in 1..=25 {
            fail_out.push_str(&format!(
                "00:01 +{i}: test/auth_test.dart: valid auth case {i:02}\n"
            ));
        }
        fail_out.push_str(concat!(
            "00:03 +25 -1: test/auth_test.dart: rejects expired token [E]\n",
            "  Expected: <200>\n",
            "    Actual: <401> at 2026-11-25T10:00:01Z (0x7f1234560001)\n",
            "\n",
            "  package:matcher                                     expect\n",
            "  package:flutter_test/src/widget_tester.dart 473:18  expect\n",
            "  test/auth_test.dart 42:5                            main.<fn>\n",
            "\n",
            "00:03 +25 -2: test/auth_test.dart: rejects revoked token [E]\n",
            "  Expected: <200>\n",
            "    Actual: <401> at 2026-11-25T10:00:02Z (0x7f1234560002)\n",
            "\n",
            "  package:matcher                                     expect\n",
            "  package:flutter_test/src/widget_tester.dart 473:18  expect\n",
            "  test/auth_test.dart 42:5                            main.<fn>\n",
            "\n",
            "00:04 +26 -2: test/widget_test.dart: counter increments\n",
            "══╡ EXCEPTION CAUGHT BY FLUTTER TEST FRAMEWORK ╞════════════════════════════════════\n",
            "The following TestFailure object was thrown running a test:\n",
            "  Expected: exactly one matching candidate\n",
            "  Actual: _TextWidgetFinder:<Found 0 widgets with text \"1\": []>\n",
            "   Which: means none were found but one was expected\n",
            "\n",
            "When the exception was thrown, this was the stack:\n",
            "#0      fail (package:matcher/src/expect/expect.dart:149:31)\n",
            "#1      expect (package:flutter_test/src/widget_tester.dart:473:18)\n",
            "#2      main.<anonymous closure> (file:///repo/test/widget_test.dart:28:5)\n",
            "<asynchronous suspension>\n",
            "\n",
            "The test description was:\n",
            "  counter increments\n",
            "════════════════════════════════════════════════════════════════════════════════════\n",
            "00:04 +26 -3: test/widget_test.dart: counter increments [E]\n",
            "  Test failed. See exception logs above.\n",
            "  The test description was: counter increments\n",
            "\n",
            "00:05 +26 -3: Some tests failed.\n",
            "Consider enabling the flag chain-stack-traces to receive more detailed exceptions.\n",
            "For example, 'flutter test --chain-stack-traces'.\n",
        ));

        let rep = format(Runner::DartTest, &fail_out, "", Some(1), DEFAULT_BUDGET).unwrap();
        let fail_pct = 100.0 * (1.0 - (rep.text.len() as f64 / fail_out.len() as f64));
        println!(
            "flutter test fail: {} B -> {} B (-{fail_pct:.1}%)",
            fail_out.len(),
            rep.text.len()
        );
        assert!(rep.text.len() < fail_out.len(), "{}", rep.text);
        assert_eq!(rep.items.len(), 3);
        assert_valid_pointers(&rep, &fail_out, "");

        // Identical root causes deduplicate into a single `2 test(s)` group.
        assert!(
            rep.text.contains("3 reported failing test(s)"),
            "{}",
            rep.text
        );
        assert!(
            rep.text
                .contains("2 test(s): Expected: <200>, Actual: <401>"),
            "{}",
            rep.text
        );
        assert!(
            rep.text.contains("test/auth_test.dart:42:5"),
            "{}",
            rep.text
        );
        assert!(
            rep.text
                .contains("test/auth_test.dart: rejects expired token [stdout:27-33]"),
            "{}",
            rep.text
        );
        assert!(
            rep.text
                .contains("test/auth_test.dart: rejects revoked token [stdout:35-41]"),
            "{}",
            rep.text
        );
        // Flutter exception block merges cleanly into the widget test failure with exact span.
        assert!(
            rep.text
                .contains("1 test(s): test/widget_test.dart: counter increments"),
            "{}",
            rep.text
        );
        assert!(
            rep.text
                .contains("Expected: exactly one matching candidate"),
            "{}",
            rep.text
        );
        assert!(
            rep.text.contains("/repo/test/widget_test.dart:28:5"),
            "{}",
            rep.text
        );
        assert!(
            rep.text.contains("00:05 +26 -3: Some tests failed."),
            "{}",
            rep.text
        );
        let widget_slice = slice_lines(&fail_out, rep.items[2].start, rep.items[2].end);
        assert!(
            widget_slice.contains("EXCEPTION CAUGHT BY FLUTTER TEST FRAMEWORK")
                && widget_slice.contains("Test failed. See exception logs above."),
            "{widget_slice}"
        );
    }

    #[test]
    fn dart_test_fail_closed_and_runner_detection() {
        // 1. Nonzero exit with unparsed crash fails closed.
        let crash = "Error: Unable to find pubspec.yaml in /repo.\nUnhandled exception:\nBad state: No element\n";
        assert!(format(Runner::DartTest, "", crash, Some(1), DEFAULT_BUDGET).is_none());

        // 2. Nonzero exit even if stdout claims All tests passed! fails closed.
        let mut pass_out = String::from("00:00 +0: loading test/a_test.dart\n");
        for i in 1..=20 {
            pass_out.push_str(&format!("00:01 +{i}: test/a_test.dart: case {i}\n"));
        }
        pass_out.push_str("00:02 +20: All tests passed!\n");
        assert!(format(Runner::DartTest, &pass_out, "", Some(0), DEFAULT_BUDGET).is_some());
        assert!(format(Runner::DartTest, &pass_out, "", Some(1), DEFAULT_BUDGET).is_none());

        // 3. Summary failure count contradicting parsed `[E]` count fails closed.
        let contradict = concat!(
            "00:00 +0: loading test/a_test.dart\n",
            "00:01 +1 -1: test/a_test.dart: fails once [E]\n",
            "  Expected: <1>\n",
            "    Actual: <2>\n",
            "00:02 +1 -2: Some tests failed.\n",
        );
        assert!(format(Runner::DartTest, contradict, "", Some(1), DEFAULT_BUDGET).is_none());

        // 4. `runner_for_words` accepts display invocations and skips machine reporters.
        for words in [
            &["flutter", "test"][..],
            &["dart", "test"][..],
            &[
                "flutter",
                "test",
                "test/widget_test.dart",
                "--update-goldens",
            ][..],
            &["dart", "test", "-r", "expanded"][..],
            &["dart", "test", "--reporter=compact"][..],
        ] {
            assert_eq!(
                runner_for_words(words),
                Some(Runner::DartTest),
                "expected DartTest for {words:?}"
            );
        }
        for words in [
            &["dart", "test", "-r", "json"][..],
            &["dart", "test", "--reporter=json"][..],
            &["dart", "test", "--reporter", "json"][..],
            &["flutter", "test", "-rjson"][..],
            &["flutter", "test", "--reporter=github"][..],
            &["flutter", "test", "--machine"][..],
            &["flutter", "test", "--help"][..],
            &["dart", "test", "-h"][..],
            &["flutter", "analyze"][..],
        ] {
            assert_eq!(runner_for_words(words), None, "expected None for {words:?}");
        }
    }

    #[test]
    fn ansi_fast_path_and_volatile_normalizer_parity() {
        // Zero-alloc Cow::Borrowed when clean; owned stripping when ESC is present.
        assert!(matches!(
            strip_ansi_cow("plain test line"),
            Cow::Borrowed("plain test line")
        ));
        assert_eq!(
            strip_ansi_cow("\x1b[31mFAILED\x1b[0m tests/a_test.py").as_ref(),
            "FAILED tests/a_test.py"
        );

        // Volatile normalizer preserves exact replacements across all token families
        // while taking the zero-regex path on plain digit-free diagnostics.
        assert_eq!(
            normalize_root_cause("  AssertionError:   expected   true  "),
            "AssertionError: expected true"
        );
        for (input, expected) in [
            (
                "2026-11-26T12:34:56.789Z goroutine 42 at 0x7fffaabbccdd+0x1a in /var/tmp/pytest-of-ci/tmp_xyz/a.py uuid aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee took 12.5 ms",
                "<ts> goroutine <id> at 0x<addr>+<off> in <tmp>/a.py uuid <uuid> took <time>",
            ),
            (
                "panic at /private/var/folders/ab/cd/T/TestRun123/x.go (0.42s)",
                "panic at <tmp>/x.go (<time>)",
            ),
            (
                r"open C:\Users\alice\AppData\Local\Temp\t1\f.txt failed",
                r"open <tmp>\f.txt failed",
            ),
        ] {
            let reference = {
                let s = VOLATILE_TS.replace_all(input, "<ts>");
                let s = EPHEMERAL_PATH.replace_all(&s, "<tmp>");
                let s = VOLATILE_UUID.replace_all(&s, "<uuid>");
                let s = VOLATILE_OFFSET.replace_all(&s, "+<off>");
                let s = VOLATILE_HEX.replace_all(&s, "0x<addr>");
                let s = VOLATILE_GOROUTINE.replace_all(&s, "goroutine <id>");
                let s = VOLATILE_TIME.replace_all(&s, "<time>");
                s.split_whitespace().collect::<Vec<_>>().join(" ")
            };
            let actual = normalize_root_cause(input);
            assert_eq!(actual, reference, "fast-path drift for {input}");
            assert_eq!(actual, expected, "unexpected normalization for {input}");
        }
    }

    #[test]
    fn pytest_passes_section_of_report_all_is_not_a_failure() {
        // `pytest -rA` shows the captured output of passing tests under `PASSES`.
        let out = "\
============================= test session starts ==============================
collected 3 items

tests/test_a.py F..                                                      [100%]

=================================== FAILURES ===================================
___________________________________ test_one ___________________________________

    def test_one():
>       assert 1 == 2
E       assert 1 == 2

tests/test_a.py:5: AssertionError
==================================== PASSES ====================================
___________________________________ test_two ___________________________________
----------------------------- Captured stdout call -----------------------------
connecting to db
___________________________________ test_three _________________________________
----------------------------- Captured stdout call -----------------------------
loaded 3 rows
=========================== short test summary info ============================
PASSED tests/test_a.py::test_two
PASSED tests/test_a.py::test_three
FAILED tests/test_a.py::test_one - assert 1 == 2
========================= 1 failed, 2 passed in 0.02s ==========================
";
        let report = format(Runner::Pytest, out, "", Some(1), DEFAULT_BUDGET).unwrap();
        assert_eq!(report.items.len(), 1, "{:#?}", report.items);
        assert_valid_pointers(&report, out, "");
        assert!(
            report.items[0].test.contains("test_one"),
            "{:#?}",
            report.items
        );
    }

    #[test]
    fn go_test_panic_counts_once_for_its_failing_test() {
        // Go 1.24 and earlier print `panic: X [recovered]` and an indented
        // `panic: X` under the test's `--- FAIL:` line: one failing test.
        let out = "=== RUN   TestPanics\n--- FAIL: TestPanics (0.00s)\npanic: boom [recovered]\n\tpanic: boom\n\ngoroutine 18 [running]:\ntesting.tRunner.func1.2({0x4f6b40, 0x55c0e0})\n\t/usr/lib/go/src/testing/testing.go:1545 +0x238\nexample.com/pkg.TestPanics(0xc000007ba0)\n\t/home/u/pkg/a_test.go:7 +0x27\nFAIL\texample.com/pkg\t0.003s\n=== RUN   TestOther\n--- FAIL: TestOther (0.00s)\n    b_test.go:5: bad value\nFAIL\texample.com/other\t0.002s\nFAIL\n";
        let report = format(Runner::GoTest, out, "", Some(1), DEFAULT_BUDGET).unwrap();
        assert_eq!(report.items.len(), 2, "{:#?}", report.items);
        assert_valid_pointers(&report, out, "");
        let panic = &report.items[0];
        assert_eq!((panic.start, panic.end), (2, 10), "{panic:#?}");
        assert!(panic.cause.contains("panic: boom"), "{panic:#?}");
    }

    #[test]
    fn go_external_test_package_build_errors_stay_with_their_package() {
        // `package parser_test` fails to compile under its own header, which names
        // the test binary of the package that `FAIL ... [build failed]` reports.
        let out = "FAIL\texample.com/app/parser [build failed]\nok  \texample.com/app/lexer\t0.004s\nFAIL\n";
        let err = "\
# example.com/app/parser_test [example.com/app/parser.test]
parser/parser_test.go:14:9: undefined: parser.ParseAll
parser/parser_test.go:20:2: too many arguments in call to parser.New
";
        let report = format(Runner::GoTest, out, err, Some(1), DEFAULT_BUDGET).unwrap();
        assert_eq!(report.items.len(), 1, "{:#?}", report.items);
        assert_valid_pointers(&report, out, err);
        let item = &report.items[0];
        assert_eq!(
            (item.stream, item.start, item.end),
            ("stderr", 2, 3),
            "{item:#?}"
        );
        assert!(
            item.cause.contains("undefined: parser.ParseAll"),
            "{item:#?}"
        );
    }

    // -----------------------------------------------------------------------
    // 12. Bazel `bazel test`
    // -----------------------------------------------------------------------

    #[test]
    fn bazel_test_clean_pass_and_cached_collapse() {
        let err = "\
INFO: Analyzed 120 targets (42 packages loaded, 1840 targets configured).\n\
INFO: Found 120 test targets...\n\
[12 / 120] Testing //services/auth:token_test; 0s darwin-sandbox\n\
[85 / 120] Testing //services/billing:tax_test; 0s darwin-sandbox\n\
INFO: Elapsed time: 6.412s, Critical Path: 1.82s\n\
INFO: 120 processes: 40 internal, 80 darwin-sandbox.\n\
INFO: Build completed successfully, 120 total actions\n";
        let mut out = String::new();
        for i in 1..=40 {
            out.push_str(&format!(
                "//services/auth:token_test_{i:02}                                  (cached) PASSED in 0.1s\n"
            ));
        }
        for i in 1..=80 {
            out.push_str(&format!(
                "//services/billing:tax_test_{i:02}                                          PASSED in 0.4s\n"
            ));
        }
        out.push_str("Executed 80 out of 120 tests: 120 tests pass.\n");

        let report = format(Runner::Bazel, &out, err, Some(0), DEFAULT_BUDGET).unwrap();
        let raw = out.len() + err.len();
        let pct = 100.0 * (1.0 - (report.text.len() as f64 / raw as f64));
        println!(
            "bazel test pass: {raw} B -> {} B (-{pct:.1}%)",
            report.text.len()
        );
        assert!(report.items.is_empty());
        assert!(report.covers_stderr);
        assert!(
            report
                .text
                .contains("bazel test: 120 passed (40 cached) [stdout:1-120]"),
            "{}",
            report.text
        );
        assert!(
            report
                .text
                .contains("Executed 80 out of 120 tests: 120 tests pass."),
            "{}",
            report.text
        );
        assert!(pct >= 90.0, "expected >=90% reduction, got {pct:.1}%");
    }

    #[test]
    fn bazel_test_pins_failed_timeout_flaky_and_inline_errors() {
        let mut out = String::from(
            "INFO: Analyzed 120 targets (42 packages loaded, 1840 targets configured).\n\
             INFO: Found 120 test targets...\n\
             [42 / 120] Testing //services/orders:checkout_test; 1s darwin-sandbox\n\
             FAIL: //services/orders:checkout_test (see /private/var/tmp/_bazel_dev/execroot/app/bazel-out/testlogs/services/orders/checkout_test/test.log)\n\
             INFO: From Testing //services/orders:checkout_test:\n\
             ==================== Test output for //services/orders:checkout_test:\n\
             Running main() from gmock_main.cc\n\
             [==========] Running 12 tests from 1 test suite.\n\
             [  FAILED  ] OrderTest.AppliesVat (3 ms)\n\
             services/orders/checkout_test.cc:42: Failure\n\
             Expected: 120\n\
             Actual: 100\n\
             ================================================================================\n",
        );
        for i in 1..=40 {
            out.push_str(&format!(
                "//services/auth:token_test_{i:02}                                  (cached) PASSED in 0.2s\n"
            ));
        }
        for i in 1..=77 {
            out.push_str(&format!(
                "//services/billing:tax_test_{i:02}                                          PASSED in 0.8s\n"
            ));
        }
        out.push_str(concat!(
            "//services/orders:checkout_test                                          FAILED in 1.4s\n",
            "  /private/var/tmp/_bazel_dev/execroot/app/bazel-out/testlogs/services/orders/checkout_test/test.log\n",
            "//services/shipping:rate_test                                           TIMEOUT in 30.0s\n",
            "  /private/var/tmp/_bazel_dev/execroot/app/bazel-out/testlogs/services/shipping/rate_test/test.log\n",
            "//services/flaky:net_test                                                FLAKY, failed in 1 out of 3 in 2.1s\n",
            "  /private/var/tmp/_bazel_dev/execroot/app/bazel-out/testlogs/services/flaky/net_test/test.log\n",
            "Executed 118 out of 120 tests: 117 tests pass, 1 was flaky and 2 fail locally.\n",
        ));

        let report = format(Runner::Bazel, &out, "", Some(3), DEFAULT_BUDGET).unwrap();
        let pct = 100.0 * (1.0 - (report.text.len() as f64 / out.len() as f64));
        println!(
            "bazel test fail: {} B -> {} B (-{pct:.1}%)",
            out.len(),
            report.text.len()
        );
        assert_eq!(report.items.len(), 3, "{:#?}", report.items);
        assert_valid_pointers(&report, &out, "");

        // Failures are pinned FIRST with inline error + log path + exact pointers.
        assert!(
            report.text.starts_with("3 reported failing test(s)\n"),
            "{}",
            report.text
        );
        assert!(
            report.text.contains("//services/orders:checkout_test"),
            "{}",
            report.text
        );
        assert!(
            report.text.contains("services/orders/checkout_test.cc:42"),
            "{}",
            report.text
        );
        assert!(
            report
                .text
                .contains("log: /private/var/tmp/_bazel_dev/execroot/app/bazel-out/testlogs/services/orders/checkout_test/test.log"),
            "{}",
            report.text
        );
        assert!(
            report
                .text
                .contains("//services/shipping:rate_test · TIMEOUT in 30.0s"),
            "{}",
            report.text
        );
        assert!(
            report
                .text
                .contains("//services/flaky:net_test · FLAKY failed in 1 out of 3 in 2.1s"),
            "{}",
            report.text
        );
        assert!(
            report
                .text
                .contains("bazel test: 117 passed (40 cached), 2 failed, 1 flaky"),
            "{}",
            report.text
        );
        assert!(pct >= 85.0, "expected >=85% reduction, got {pct:.1}%");

        // Exact pointer check for inline `--test_output=errors` block.
        let order = &report.items[0];
        let order_slice = slice_lines(&out, order.start, order.end);
        assert!(order_slice.contains("Test output for //services/orders:checkout_test:"));
        assert!(order_slice.contains("services/orders/checkout_test.cc:42: Failure"));

        // Exact pointer check for TIMEOUT summary block + log path.
        let rate = &report.items[1];
        let rate_slice = slice_lines(&out, rate.start, rate.end);
        assert!(rate_slice.contains("//services/shipping:rate_test"));
        assert!(rate_slice.contains("TIMEOUT in 30.0s"));
        assert!(rate_slice.contains("shipping/rate_test/test.log"));
    }

    #[test]
    fn bazel_test_fails_closed_on_build_crash_and_contradiction() {
        // Nonzero exit on build compile error with no test execution fails closed.
        let compile_crash = "\
ERROR: /repo/services/orders/BUILD:10:12: Compiling services/orders/checkout.cc failed: (Exit 1)\n\
services/orders/checkout.cc:42:5: error: use of undeclared identifier 'vat'\n\
FAILED: Build did NOT complete successfully\n";
        assert!(format(Runner::Bazel, "", compile_crash, Some(1), DEFAULT_BUDGET).is_none());

        // Count contradiction (claims 3 fail locally, only 1 target present) fails closed.
        let contradict = "\
//services/orders:checkout_test                                          FAILED in 1.4s\n\
Executed 10 out of 10 tests: 7 tests pass and 3 fail locally.\n";
        assert!(format(Runner::Bazel, contradict, "", Some(3), DEFAULT_BUDGET).is_none());

        // `runner_for_words` checks.
        for ok in [
            &["bazel", "test", "//..."][..],
            &["bazel", "test", "--test_output=errors", "//pkg:all"][..],
            &["bazel", "test", "--build_event_json_file=bep.json", "//..."][..],
            &["bazel", "--batch", "test", "//..."][..],
            &["bazelisk", "test", "//..."][..],
        ] {
            assert_eq!(runner_for_words(ok), Some(Runner::Bazel), "{ok:?}");
        }
        for skip in [
            &["bazel", "build", "//..."][..],
            &["bazel", "test", "--help"][..],
            &["bazel", "test", "-h"][..],
            &["bazel", "test", "--nobuild", "//..."][..],
            &["bazel", "test", "--test_output=streamed", "//..."][..],
            &["bazel", "test", "--test_output", "streamed", "//..."][..],
        ] {
            assert_eq!(runner_for_words(skip), None, "{skip:?}");
        }
    }

    // -----------------------------------------------------------------------
    // 13. Ruby Minitest / `rails test`
    // -----------------------------------------------------------------------

    #[test]
    fn minitest_passing_verbose_and_failure_grouping_with_seed() {
        // 1. Verbose passing run compresses dramatically while keeping totals & seed.
        let mut pass_out = String::from(
            "Running 60 tests in a single process (parallelization threshold is 50)\n\
             Run options: --seed 42109\n\n\
             # Running:\n\n",
        );
        for i in 1..=60 {
            pass_out.push_str(&format!("OrderTest#test_valid_case_{i:02} = 0.01 s = .\n"));
        }
        pass_out.push_str(
            "\nFinished in 0.842100s, 71.2504 runs/s, 213.7513 assertions/s.\n\n\
             60 runs, 180 assertions, 0 failures, 0 errors, 0 skips\n",
        );
        let pass = format(Runner::Minitest, &pass_out, "", Some(0), DEFAULT_BUDGET).unwrap();
        let pass_pct = 100.0 * (1.0 - (pass.text.len() as f64 / pass_out.len() as f64));
        println!(
            "minitest pass: {} B -> {} B (-{pass_pct:.1}%)",
            pass_out.len(),
            pass.text.len()
        );
        assert!(pass.items.is_empty());
        assert!(
            pass.text
                .contains("60 runs, 180 assertions, 0 failures, 0 errors, 0 skips (--seed 42109)"),
            "{}",
            pass.text
        );
        assert!(
            pass_pct >= 90.0,
            "expected >=90% reduction, got {pass_pct:.1}%"
        );

        // 2. Failing run with verbose pass noise + grouped identical failures + Error + Skipped.
        let mut fail_out = String::from(
            "Running 140 tests in a single process (parallelization threshold is 50)\n\
             Run options: --seed 42109\n\n\
             # Running:\n\n",
        );
        for i in 1..=80 {
            fail_out.push_str(&format!("OrderTest#test_ok_scenario_{i:02} = 0.01 s = .\n"));
        }
        fail_out.push_str(concat!(
            "........................................F...............................................E.............S.....\n\n",
            "Finished in 4.123456s, 33.9521 runs/s, 82.4551 assertions/s.\n\n",
            "  1) Failure:\n",
            "OrderTest#test_applies_vat_eu [test/models/order_test.rb:14]:\n",
            "Expected: 120\n",
            "  Actual: 100\n\n",
            "  2) Failure:\n",
            "OrderTest#test_applies_vat_uk [test/models/order_test.rb:14]:\n",
            "Expected: 120\n",
            "  Actual: 100\n\n",
            "  3) Error:\n",
            "CheckoutTest#test_empty_cart [test/services/checkout_test.rb:28]:\n",
            "NoMethodError: undefined method `total' for nil\n",
            "    app/services/checkout.rb:42:in `charge'\n",
            "    test/services/checkout_test.rb:29:in `block in <class:CheckoutTest>'\n\n",
            "  4) Skipped:\n",
            "LegacyTest#test_old [test/legacy_test.rb:8]:\n",
            "skipped pending migration\n\n",
            "140 runs, 340 assertions, 2 failures, 1 errors, 1 skips\n",
        ));

        let rep = format(Runner::Minitest, &fail_out, "", Some(1), DEFAULT_BUDGET).unwrap();
        let fail_pct = 100.0 * (1.0 - (rep.text.len() as f64 / fail_out.len() as f64));
        println!(
            "minitest fail: {} B -> {} B (-{fail_pct:.1}%)",
            fail_out.len(),
            rep.text.len()
        );
        // 2 failures + 1 error = 3 items (Skipped is NOT a failure!).
        assert_eq!(rep.items.len(), 3, "{:#?}", rep.items);
        assert_valid_pointers(&rep, &fail_out, "");
        assert!(
            rep.text
                .contains("2 test(s): Expected: 120, Actual: 100 · test/models/order_test.rb:14"),
            "{}",
            rep.text
        );
        assert!(
            rep.text.contains("OrderTest#test_applies_vat_eu [stdout:"),
            "{}",
            rep.text
        );
        assert!(
            rep.text.contains("OrderTest#test_applies_vat_uk [stdout:"),
            "{}",
            rep.text
        );
        assert!(
            rep.text
                .contains("CheckoutTest#test_empty_cart · NoMethodError: undefined method `total' for nil · test/services/checkout_test.rb:28"),
            "{}",
            rep.text
        );
        assert!(
            rep.text.contains("app/services/checkout.rb:42:in `charge'"),
            "{}",
            rep.text
        );
        assert!(
            rep.text
                .contains("140 runs, 340 assertions, 2 failures, 1 errors, 1 skips (--seed 42109)"),
            "{}",
            rep.text
        );
        assert!(
            fail_pct >= 80.0,
            "expected >=80% reduction, got {fail_pct:.1}%"
        );

        // Verify exact line slice for CheckoutTest error.
        let err_item = &rep.items[2];
        let err_slice = slice_lines(&fail_out, err_item.start, err_item.end);
        assert!(err_slice.contains("3) Error:"));
        assert!(err_slice.contains("CheckoutTest#test_empty_cart"));
        assert!(err_slice.contains("app/services/checkout.rb:42"));
    }

    #[test]
    fn minitest_rails_inline_format_and_fail_closed() {
        let mut out = String::from(
            "Running 50 tests in a single process (parallelization threshold is 50)\n\
             Run options: --seed 9912\n\n\
             # Running:\n\n",
        );
        for _ in 0..10 {
            out.push_str("............................................................\n");
        }
        out.push_str(concat!(
            "F\n\n",
            "Failure:\n",
            "OrderTest#test_applies_vat [test/models/order_test.rb:14]:\n",
            "Expected: 120\n",
            "  Actual: 100\n\n\n",
            "bin/rails test test/models/order_test.rb:14\n\n",
            ".........E\n\n",
            "Error:\n",
            "CheckoutTest#test_empty_cart:\n",
            "NoMethodError: undefined method `total' for nil\n",
            "    /usr/local/bundle/gems/minitest-5.22.0/lib/minitest/test.rb:94:in `run'\n",
            "    app/services/checkout.rb:42:in `charge'\n\n\n",
            "bin/rails test test/services/checkout_test.rb:28\n\n",
            "Finished in 1.234567s, 40.5000 runs/s, 81.0000 assertions/s.\n",
            "50 runs, 100 assertions, 1 failures, 1 errors, 0 skips\n",
        ));
        let rep = format(Runner::Minitest, &out, "", Some(1), DEFAULT_BUDGET).unwrap();
        assert_eq!(rep.items.len(), 2, "{:#?}", rep.items);
        assert_valid_pointers(&rep, &out, "");
        assert!(
            rep.text.contains("app/services/checkout.rb:42"),
            "{}",
            rep.text
        );

        // Nonzero exit with crash (no totals) fails closed.
        let crash = "LoadError: cannot load such file -- test_helper\n";
        assert!(format(Runner::Minitest, "", crash, Some(1), DEFAULT_BUDGET).is_none());

        // `runner_for_words` checks.
        for ok in [
            &["rails", "test"][..],
            &["bin/rails", "test", "-v", "test/models/order_test.rb"][..],
            &["bundle", "exec", "rails", "test"][..],
            &["rake", "test"][..],
            &["bundle", "exec", "rake", "test"][..],
            &["ruby", "-Itest", "test/order_test.rb"][..],
            &["ruby", "-Ilib:test", "test/order_test.rb"][..],
        ] {
            assert_eq!(runner_for_words(ok), Some(Runner::Minitest), "{ok:?}");
        }
        for skip in [
            &["rails", "test", "--help"][..],
            &["rails", "test", "--json"][..],
            &["rake", "test", "--dry-run"][..],
            &["ruby", "script.rb"][..],
        ] {
            assert_eq!(runner_for_words(skip), None, "{skip:?}");
        }
    }

    // -----------------------------------------------------------------------
    // 14. Zig `zig test` / `zig build test`
    // -----------------------------------------------------------------------

    #[test]
    fn zig_test_pass_fail_build_summary_and_pointers() {
        // 1. Verbose passing `zig test` on stderr collapses cleanly.
        let mut pass_err = String::new();
        for i in 1..=48 {
            pass_err.push_str(&format!("{i}/48 test.parse_case_{i:02}...OK\n"));
        }
        pass_err.push_str("All 48 tests passed.\n");
        let pass = format(Runner::Zig, "", &pass_err, Some(0), DEFAULT_BUDGET).unwrap();
        let pass_pct = 100.0 * (1.0 - (pass.text.len() as f64 / pass_err.len() as f64));
        println!(
            "zig test pass: {} B -> {} B (-{pass_pct:.1}%)",
            pass_err.len(),
            pass.text.len()
        );
        assert!(pass.items.is_empty());
        assert!(pass.covers_stderr);
        assert!(
            pass.text
                .contains("zig test: 48 passed/progress line(s) [stderr:1-48]"),
            "{}",
            pass.text
        );
        assert!(pass.text.contains("All 48 tests passed."), "{}", pass.text);
        assert!(
            pass_pct >= 90.0,
            "expected >=90% reduction, got {pass_pct:.1}%"
        );

        // 2. Failing `zig test` on stderr with stack frames + volatile hex addresses + grouping.
        let mut fail_err = String::new();
        for i in 1..=45 {
            fail_err.push_str(&format!("{i}/48 test.ok_case_{i:02}...OK\n"));
        }
        fail_err.push_str(concat!(
            "46/48 test.skip_legacy...SKIP\n",
            "47/48 test.calculate_vat_eu...FAIL (TestExpectedEqual)\n",
            "/workspace/src/tax.zig:42:5: 0x104a2b3c in calculateVat (test)\n",
            "    return error.TestExpectedEqual;\n",
            "/workspace/src/tax.zig:88:5: 0x104a2d10 in test.calculate_vat_eu (test)\n",
            "    try std.testing.expectEqual(@as(u64, 120), total);\n",
            "48/48 test.calculate_vat_uk...FAIL (TestExpectedEqual)\n",
            "/workspace/src/tax.zig:42:5: 0x104a2f99 in calculateVat (test)\n",
            "    return error.TestExpectedEqual;\n",
            "/workspace/src/tax.zig:96:5: 0x104a3010 in test.calculate_vat_uk (test)\n",
            "    try std.testing.expectEqual(@as(u64, 120), total);\n",
            "45 passed; 1 skipped; 2 failed.\n",
            "error: the following test command failed with exit code 1:\n",
            "/Users/dev/.cache/zig/o/abcdef0123456789/test\n",
        ));

        let rep = format(Runner::Zig, "", &fail_err, Some(1), DEFAULT_BUDGET).unwrap();
        let fail_pct = 100.0 * (1.0 - (rep.text.len() as f64 / fail_err.len() as f64));
        println!(
            "zig test fail: {} B -> {} B (-{fail_pct:.1}%)",
            fail_err.len(),
            rep.text.len()
        );
        assert_eq!(rep.items.len(), 2, "{:#?}", rep.items);
        assert!(rep.covers_stderr);
        assert_valid_pointers(&rep, "", &fail_err);
        assert!(
            rep.text
                .contains("2 test(s): FAIL (TestExpectedEqual) · /workspace/src/tax.zig:42:5"),
            "{}",
            rep.text
        );
        assert!(
            rep.text.contains("return error.TestExpectedEqual;"),
            "{}",
            rep.text
        );
        assert!(
            rep.text.contains("test.calculate_vat_eu [stderr:47-51]"),
            "{}",
            rep.text
        );
        assert!(
            rep.text.contains("test.calculate_vat_uk [stderr:52-56]"),
            "{}",
            rep.text
        );
        assert!(
            rep.text.contains("45 passed; 1 skipped; 2 failed."),
            "{}",
            rep.text
        );
        assert!(
            fail_pct >= 75.0,
            "expected >=75% reduction, got {fail_pct:.1}%"
        );

        let first_slice = slice_lines(&fail_err, rep.items[0].start, rep.items[0].end);
        assert!(first_slice.contains("47/48 test.calculate_vat_eu...FAIL (TestExpectedEqual)"));
        assert!(first_slice.contains("expectEqual(@as(u64, 120), total)"));

        // 3. `zig build test` failure format + `Build Summary:`.
        let mut build_err = String::from("test\n");
        for i in 1..=30 {
            build_err.push_str(&format!("└─ run test step_{i:02} passed 2ms\n"));
        }
        build_err.push_str(concat!(
            "error: 'test.calculate_vat' failed: expected 120, found 100\n",
            "/usr/local/zig/lib/std/testing.zig:101:5: 0x10400010 in expectEqual (test)\n",
            "    return error.TestExpectedEqual;\n",
            "/workspace/src/tax.zig:88:5: 0x104a2d10 in test.calculate_vat (test)\n",
            "    try std.testing.expectEqual(@as(u64, 120), total);\n",
            "error: while executing test 'test.calculate_vat', the following test command failed:\n",
            ".zig-cache/o/abcdef/test --listen=-\n",
            "Build Summary: 2/4 steps succeeded; 1 failed; 46/48 tests passed; 1 skipped; 1 failed\n",
            "test transitive failure\n",
            "└─ run test 1 failed\n",
            "error: the following build command failed with exit code 1:\n",
            ".zig-cache/o/123456/build ...\n",
        ));
        let build_rep = format(Runner::Zig, "", &build_err, Some(1), DEFAULT_BUDGET).unwrap();
        assert_eq!(build_rep.items.len(), 1, "{:#?}", build_rep.items);
        assert_valid_pointers(&build_rep, "", &build_err);
        // Stdlib `/lib/std/testing.zig` frame skipped in favor of in-repo `/workspace/src/tax.zig:88:5`.
        assert!(
            build_rep.text.contains("/workspace/src/tax.zig:88:5"),
            "{}",
            build_rep.text
        );
        assert!(
            build_rep.text.contains("expected 120, found 100"),
            "{}",
            build_rep.text
        );
        assert!(
            build_rep
                .text
                .contains("Build Summary: 2/4 steps succeeded; 1 failed; 46/48 tests passed; 1 skipped; 1 failed"),
            "{}",
            build_rep.text
        );

        // 4. Fail closed on compile error (no test summary).
        let compile_err = "src/tax.zig:42:5: error: expected ';' after statement\n";
        assert!(format(Runner::Zig, "", compile_err, Some(1), DEFAULT_BUDGET).is_none());

        // 5. `runner_for_words` checks.
        for ok in [
            &["zig", "test", "src/tax.zig"][..],
            &["zig", "build", "test"][..],
            &["zig", "build", "test", "--summary", "all"][..],
            &["zig", "build", "-Doptimize=ReleaseSafe", "test"][..],
        ] {
            assert_eq!(runner_for_words(ok), Some(Runner::Zig), "{ok:?}");
        }
        for skip in [
            &["zig", "build"][..],
            &["zig", "test", "--help"][..],
            &["zig", "test", "--listen=-", "src/tax.zig"][..],
            &["zig", "test", "--test-no-exec", "src/tax.zig"][..],
            &["zig", "build", "--watch", "test"][..],
        ] {
            assert_eq!(runner_for_words(skip), None, "{skip:?}");
        }
    }

    // -----------------------------------------------------------------------
    // 15. Mocha (`mocha`)
    // -----------------------------------------------------------------------

    #[test]
    fn mocha_spec_pass_fail_grouping_and_machine_bypasses() {
        // 1. Passing `spec` run collapses suites & `✓` lines.
        let mut pass_out = String::from("\n  OrderService\n");
        for i in 1..=50 {
            pass_out.push_str(&format!(
                "    ✓ computes order subtotal scenario #{i:02} ({}ms)\n",
                i % 9 + 1
            ));
        }
        pass_out.push_str("\n  50 passing (182ms)\n");
        let pass = format(Runner::Mocha, &pass_out, "", Some(0), DEFAULT_BUDGET).unwrap();
        let pass_pct = 100.0 * (1.0 - (pass.text.len() as f64 / pass_out.len() as f64));
        println!(
            "mocha pass: {} B -> {} B (-{pass_pct:.1}%)",
            pass_out.len(),
            pass.text.len()
        );
        assert!(pass.items.is_empty());
        assert!(pass.text.contains("50 passing (182ms)"), "{}", pass.text);
        assert!(
            pass_pct >= 90.0,
            "expected >=90% reduction, got {pass_pct:.1}%"
        );

        // 2. Multi-failure `spec` run with nested suite titles, root-cause grouping, diff & pointers.
        let mut fail_out = String::from("\n  OrderService\n");
        for i in 1..=48 {
            fail_out.push_str(&format!("    ✓ computes valid order case #{i:02} (2ms)\n"));
        }
        fail_out.push_str(concat!(
            "    1) applies VAT to EU orders\n",
            "    2) applies VAT to UK orders\n",
            "    3) rejects expired coupon\n",
            "    - skips legacy tax\n\n",
            "  48 passing (182ms)\n",
            "  1 pending\n",
            "  3 failing\n\n",
            "  1) OrderService\n",
            "       applies VAT to EU orders:\n",
            "     AssertionError: expected 100 to equal 120\n",
            "      + expected - actual\n",
            "      -100\n",
            "      +120\n",
            "      at Context.<anonymous> (test/orders.test.js:42:14)\n",
            "      at processImmediate (node:internal/timers:478:21)\n\n",
            "  2) OrderService\n",
            "       applies VAT to UK orders:\n",
            "     AssertionError: expected 100 to equal 120\n",
            "      + expected - actual\n",
            "      -100\n",
            "      +120\n",
            "      at Context.<anonymous> (test/orders.test.js:42:14)\n",
            "      at processImmediate (node:internal/timers:478:21)\n\n",
            "  3) OrderService\n",
            "       \"before each\" hook for \"rejects expired coupon\":\n",
            "     Error: Timeout of 2000ms exceeded. For async tests and hooks, ensure \"done()\" is called. (test/coupons.test.js)\n",
            "      at listOnTimeout (node:internal/timers:573:17)\n",
        ));

        let rep = format(Runner::Mocha, &fail_out, "", Some(3), DEFAULT_BUDGET).unwrap();
        let fail_pct = 100.0 * (1.0 - (rep.text.len() as f64 / fail_out.len() as f64));
        println!(
            "mocha fail: {} B -> {} B (-{fail_pct:.1}%)",
            fail_out.len(),
            rep.text.len()
        );
        assert_eq!(rep.items.len(), 3, "{:#?}", rep.items);
        assert_valid_pointers(&rep, &fail_out, "");
        assert!(
            rep.text.contains(
                "2 test(s): AssertionError: expected 100 to equal 120 · test/orders.test.js:42:14"
            ),
            "{}",
            rep.text
        );
        assert!(
            rep.text
                .contains("OrderService > applies VAT to EU orders [stdout:"),
            "{}",
            rep.text
        );
        assert!(
            rep.text
                .contains("OrderService > applies VAT to UK orders [stdout:"),
            "{}",
            rep.text
        );
        assert!(rep.text.contains("  -100\n  +120\n"), "{}", rep.text);
        assert!(
            rep.text
                .contains("OrderService > \"before each\" hook for \"rejects expired coupon\""),
            "{}",
            rep.text
        );
        assert!(rep.text.contains("test/coupons.test.js"), "{}", rep.text);
        assert!(
            rep.text
                .contains("48 passing (182ms), 1 pending, 3 failing"),
            "{}",
            rep.text
        );
        assert!(
            fail_pct >= 75.0,
            "expected >=75% reduction, got {fail_pct:.1}%"
        );

        let first_slice = slice_lines(&fail_out, rep.items[0].start, rep.items[0].end);
        assert!(first_slice.contains("1) OrderService"));
        assert!(first_slice.contains("AssertionError: expected 100 to equal 120"));

        // 3. Fail closed on startup error & count contradiction.
        let crash = "Error: Cannot find module './missing'\n    at Module._resolveFilename (node:internal/modules/cjs/loader:1145:15)\n";
        assert!(format(Runner::Mocha, "", crash, Some(1), DEFAULT_BUDGET).is_none());
        let contradict = "  10 passing (12ms)\n  2 failing\n\n  1) only one:\n     Error: boom\n";
        assert!(format(Runner::Mocha, contradict, "", Some(2), DEFAULT_BUDGET).is_none());

        // 4. `runner_for_words` checks (display reporters allowed, machine reporters bypassed).
        for ok in [
            &["mocha"][..],
            &["mocha", "test/orders.test.js"][..],
            &["mocha", "-R", "spec", "test/"][..],
            &["mocha", "--reporter=dot"][..],
            &["mocha", "--reporter", "list"][..],
            &["npx", "mocha", "test/"][..],
            &["pnpm", "exec", "mocha", "test/"][..],
            &["yarn", "mocha", "test/"][..],
            &["./node_modules/.bin/mocha", "test/"][..],
        ] {
            assert_eq!(runner_for_words(ok), Some(Runner::Mocha), "{ok:?}");
        }
        for skip in [
            &["mocha", "-R", "json"][..],
            &["mocha", "--reporter=json-stream"][..],
            &["mocha", "--reporter", "xunit"][..],
            &["mocha", "-R", "tap"][..],
            &["mocha", "--reporter=markdown"][..],
            &["mocha", "-R", "landing"][..],
            &["mocha", "-w"][..],
            &["mocha", "--watch"][..],
            &["mocha", "--help"][..],
            &["mocha", "-h"][..],
            &["mocha", "--version"][..],
            &["yarn", "mocha", "-R", "json"][..],
        ] {
            assert_eq!(runner_for_words(skip), None, "{skip:?}");
        }
    }

    // -----------------------------------------------------------------------
    // Wave 29-5: Failure-First Precision Edge Cases (Go, Pytest, Bazel, Mocha, Zig)
    // -----------------------------------------------------------------------

    #[test]
    fn go_test_data_race_stderr_both_goroutines_and_fuzz_seed_corpus_pinned() {
        // 1. Real `go test -race`: stdout has passing pkgs + FAIL, stderr has DATA RACE
        //    with two racing goroutines and `Found 1 data race(s)`.
        let mut out = String::new();
        for i in 1..=15 {
            out.push_str(&format!("ok  \tgithub.com/acme/svc/pkg{i:02}\t0.015s\n"));
        }
        let err = "\
==================\n\
WARNING: DATA RACE\n\
Write at 0x00c00018a040 by goroutine 11:\n\
  runtime.mapassign_faststr()\n\
      /usr/local/go/src/runtime/map_faststr.go:203 +0x0\n\
  github.com/acme/svc/cache.(*Store).Put()\n\
      /repo/cache/store.go:48 +0x92\n\n\
Previous read at 0x00c00018a040 by goroutine 9:\n\
  github.com/acme/svc/cache.(*Store).Get()\n\
      /repo/cache/store.go:31 +0x54\n\
==================\n\
Found 1 data race(s)\n";
        // Even with exit code 66 and NO `FAIL\tpkg` line, DATA RACE is never dropped!
        let race_rep = format(Runner::GoTest, &out, err, Some(66), DEFAULT_BUDGET).unwrap();
        assert_eq!(race_rep.items.len(), 1, "{:#?}", race_rep.items);
        assert_valid_pointers(&race_rep, &out, err);
        assert!(
            race_rep.text.contains("WARNING: DATA RACE")
                && race_rep
                    .text
                    .contains("/repo/cache/store.go:48 vs /repo/cache/store.go:31")
                && race_rep
                    .text
                    .contains("Write at 0x00c00018a040 by goroutine 11 (/repo/cache/store.go:48)")
                && race_rep.text.contains(
                    "Previous read at 0x00c00018a040 by goroutine 9 (/repo/cache/store.go:31)"
                )
                && race_rep.text.contains("[stderr:2-12]"),
            "DATA RACE must pin both goroutine file:line locations:\n{}",
            race_rep.text
        );

        // 2. Real `go test -fuzz=FuzzParse` with progress lines, nested duplicate
        //    `--- FAIL: FuzzParse`, verbose logs, and `Failing input written to testdata/fuzz/...`.
        let mut fuzz_out = String::new();
        for sec in 0..12 {
            fuzz_out.push_str(&format!(
                "fuzz: elapsed: {sec}s, execs: {} ({}/sec), new interesting: 3 (total: 9)\n",
                sec * 12000,
                12000
            ));
        }
        fuzz_out.push_str(concat!(
            "--- FAIL: FuzzParse (12.14s)\n",
            "    --- FAIL: FuzzParse (0.00s)\n",
            "        parse_test.go:31: trace line 1\n",
            "        parse_test.go:32: trace line 2\n",
            "        parse_test.go:33: trace line 3\n",
            "        parse_test.go:34: trace line 4\n",
            "        parse_test.go:35: unexpected panic on input \"\\xff\\x00\"\n",
            "    Failing input written to testdata/fuzz/FuzzParse/a1b2c3d4e5f60718\n",
            "    To re-run:\n",
            "    go test -run=FuzzParse/a1b2c3d4e5f60718\n",
            "FAIL\n",
            "exit status 1\n",
            "FAIL\tgithub.com/acme/app/parser\t12.190s\n",
        ));
        let fuzz_rep = format(Runner::GoTest, &fuzz_out, "", Some(1), DEFAULT_BUDGET).unwrap();
        assert_eq!(
            fuzz_rep.items.len(),
            1,
            "nested FuzzParse must deduplicate to 1 failure: {:#?}",
            fuzz_rep.items
        );
        assert_valid_pointers(&fuzz_rep, &fuzz_out, "");
        assert!(
            fuzz_rep
                .text
                .contains("Failing input written to testdata/fuzz/FuzzParse/a1b2c3d4e5f60718"),
            "seed corpus path must never be evicted:\n{}",
            fuzz_rep.text
        );
        assert!(
            fuzz_rep
                .text
                .contains("go test: 12 fuzz progress line(s) [stdout:1-12]"),
            "{}",
            fuzz_rep.text
        );
    }

    #[test]
    fn pytest_fixture_setup_teardown_errors_missing_fixture_and_rn_nodeids() {
        // 1. Setup error + missing fixture error + teardown error + normal FAILED test
        //    (including default pytest FAILED-before-ERROR order in short summary).
        let out = "\
============================= test session starts ==============================
platform linux -- Python 3.12.3, pytest-8.2.0, pluggy-1.5.0
collected 40 items

tests/test_checkout.py ....................................E.FE          [100%]

==================================== ERRORS ====================================
______________ ERROR at setup of TestCheckout.test_refund[usd] _________________

    @pytest.fixture
    def db_conn():
>       raise ConnectionRefusedError(\"postgres unreachable on :5432\")
E       ConnectionRefusedError: postgres unreachable on :5432

tests/conftest.py:14: ConnectionRefusedError
____________________ ERROR at setup of test_missing_fixture ____________________
file /repo/tests/test_checkout.py, line 62
  def test_missing_fixture(db_session):
E       fixture 'db_session' not found
>       available fixtures: cache, tmp_path
>       use 'pytest --fixtures [testpath]' for help on them.

/repo/tests/test_checkout.py:62
____________________ ERROR at teardown of TestCheckout.test_discount ___________

    @pytest.fixture
    def tmp_bucket():
        yield \"bucket-1\"
>       raise RuntimeError(\"failed to delete bucket-1\")
E       RuntimeError: failed to delete bucket-1

tests/conftest.py:29: RuntimeError
=================================== FAILURES ===================================
_______________________ TestCheckout.test_discount _____________________________

    def test_discount(self):
>       assert apply_discount(100, 0.1) == 85
E       assert 90.0 == 85
E        +  where 90.0 = apply_discount(100, 0.1)

tests/test_checkout.py:41: AssertionError
=========================== short test summary info ============================
FAILED tests/test_checkout.py::TestCheckout::test_discount - assert 90.0 == 85
ERROR tests/test_checkout.py::TestCheckout::test_refund[usd] - ConnectionRefusedError: postgres unreachable on :5432
ERROR tests/test_checkout.py::test_missing_fixture
ERROR tests/test_checkout.py::TestCheckout::test_discount - RuntimeError: failed to delete bucket-1
=================== 1 failed, 37 passed, 3 errors in 0.42s =====================
";
        let rep = format(Runner::Pytest, out, "", Some(1), DEFAULT_BUDGET).unwrap();
        assert_eq!(rep.items.len(), 4, "{:#?}", rep.items);
        assert_valid_pointers(&rep, out, "");
        for expected in [
            "tests/test_checkout.py::TestCheckout::test_refund[usd] · ERROR at setup: ConnectionRefusedError: postgres unreachable on :5432 · tests/conftest.py:14",
            "tests/test_checkout.py::test_missing_fixture · ERROR at setup: fixture 'db_session' not found · /repo/tests/test_checkout.py:62",
            "tests/test_checkout.py::TestCheckout::test_discount · ERROR at teardown: RuntimeError: failed to delete bucket-1 · tests/conftest.py:29",
            "tests/test_checkout.py::TestCheckout::test_discount · assert 90.0 == 85 · tests/test_checkout.py:41",
        ] {
            assert!(
                rep.text.contains(expected),
                "missing `{expected}` in:\n{}",
                rep.text
            );
        }

        // 2. `-v -rN` (no short summary): verbose lines still resolve full node IDs!
        let mut rn_out = String::from(
            "============================= test session starts ==============================\n\
             collected 12 items\n\n",
        );
        for i in 1..=11 {
            rn_out.push_str(&format!(
                "tests/test_api.py::test_ok_{i:02} PASSED [{:>3}%]\n",
                i * 100 / 12
            ));
        }
        rn_out.push_str(concat!(
            "tests/test_api.py::TestAuth::test_login ERROR [100%]\n\n",
            "==================================== ERRORS ====================================\n",
            "__________________ ERROR at setup of TestAuth.test_login _______________________\n",
            "E   TimeoutError: redis setup timed out\n",
            "tests/conftest.py:8: TimeoutError\n",
            "======================== 11 passed, 1 error in 0.20s ===========================\n",
        ));
        let rn_rep = format(Runner::Pytest, &rn_out, "", Some(1), DEFAULT_BUDGET).unwrap();
        assert_eq!(rn_rep.items.len(), 1, "{:#?}", rn_rep.items);
        assert_eq!(
            rn_rep.items[0].test,
            "tests/test_api.py::TestAuth::test_login"
        );
        assert!(
            rn_rep
                .text
                .contains("ERROR at setup: TimeoutError: redis setup timed out"),
            "{}",
            rn_rep.text
        );
    }

    #[test]
    fn bazel_test_timeout_flaky_and_failed_to_build_pin_logs_and_compile_cause() {
        let err = "\
INFO: Analyzed 33 targets (8 packages loaded, 410 targets configured).\n\
INFO: Found 33 test targets...\n\
ERROR: /repo/services/billing/BUILD:12:10: Compiling services/billing/tax.cc failed: (Exit 1)\n\
services/billing/tax.cc:42:5: error: use of undeclared identifier 'vat_rate'\n\
Target //services/billing:tax_test failed to build\n\
Use --verbose_failures to see the command lines of failed build steps.\n\
TIMEOUT: //services/shipping:rate_test (Exit 124) (see /private/var/tmp/_bazel/testlogs/services/shipping/rate_test/test.log)\n\
FLAKY: //services/flaky:net_test (Attempt 1 of 3) (see /private/var/tmp/_bazel/testlogs/services/flaky/net_test/attempt_1.log)\n\
INFO: Elapsed time: 31.20s, Critical Path: 30.01s\n\
FAILED: Build did NOT complete successfully\n";
        let mut out = String::new();
        for i in 1..=30 {
            out.push_str(&format!(
                "//services/auth:token_test_{i:02}                                  (cached) PASSED in 0.1s\n"
            ));
        }
        out.push_str(concat!(
            "//services/billing:tax_test                                       FAILED TO BUILD\n",
            "//services/shipping:rate_test                                           TIMEOUT in 30.0s\n",
            "  /private/var/tmp/_bazel/testlogs/services/shipping/rate_test/test.log\n",
            "//services/flaky:net_test                                                FLAKY, failed in 1 out of 3 in 2.1s\n",
            "  /private/var/tmp/_bazel/testlogs/services/flaky/net_test/test.log\n",
            "Executed 32 out of 33 tests: 30 tests pass, 1 was flaky, 1 fails locally and 1 fails to build.\n",
        ));

        let rep = format(Runner::Bazel, &out, err, Some(3), DEFAULT_BUDGET).unwrap();
        assert_eq!(rep.items.len(), 3, "{:#?}", rep.items);
        assert_valid_pointers(&rep, &out, err);
        assert!(
            rep.text.contains(
                "//services/billing:tax_test · FAILED TO BUILD: services/billing/tax.cc:42:5: error: use of undeclared identifier 'vat_rate' [stderr:3-5]"
            ),
            "FAILED TO BUILD must pin compiler error + [stderr:A-B]:\n{}",
            rep.text
        );
        assert!(
            rep.text.contains(
                "//services/shipping:rate_test · TIMEOUT in 30.0s · log: /private/var/tmp/_bazel/testlogs/services/shipping/rate_test/test.log [stdout:32-33]"
            ),
            "TIMEOUT must pin test log path + [stdout:A-B]:\n{}",
            rep.text
        );
        assert!(
            rep.text.contains(
                "//services/flaky:net_test · FLAKY failed in 1 out of 3 in 2.1s · log: /private/var/tmp/_bazel/testlogs/services/flaky/net_test/test.log [stdout:34-35]"
            ),
            "FLAKY must pin test log path + [stdout:A-B]:\n{}",
            rep.text
        );
    }

    #[test]
    fn mocha_hooks_colon_suites_custom_errors_and_timeout_locations() {
        let mut out = String::from("\n  API v1:\n");
        for i in 1..=30 {
            out.push_str(&format!("    ✓ handles request #{i:02} (2ms)\n"));
        }
        out.push_str(concat!(
            "    1) \"before all\" hook for \"creates order\"\n",
            "    2) \"before each\" hook for \"charges card\"\n",
            "    3) computes receipt\n\n",
            "  30 passing (2.1s)\n",
            "  3 failing\n\n",
            "  1) API v1:\n",
            "       \"before all\" hook for \"creates order\":\n",
            "     DatabaseError: connect ECONNREFUSED 127.0.0.1:5432\n",
            "      at connectPool (test/db_setup.js:18:11)\n\n",
            "  2) API v1:\n",
            "       \"before each\" hook for \"charges card\":\n",
            "     Error: Timeout of 2000ms exceeded. For async tests and hooks, ensure \"done()\" is called; if returning a Promise, ensure it resolves. (/repo/my tests/card.test.ts:44:5)\n",
            "      at listOnTimeout (node:internal/timers:573:17)\n\n",
            "  3) API v1:\n",
            "       computes receipt:\n",
            "     AssertionError [ERR_ASSERTION]: Expected values to be strictly equal:\n",
            "     actual: 99\n",
            "     expected: 100\n",
            "      at Context.<anonymous> (test/receipt.test.js:27:12)\n",
        ));

        let rep = format(Runner::Mocha, &out, "", Some(3), DEFAULT_BUDGET).unwrap();
        assert_eq!(rep.items.len(), 3, "{:#?}", rep.items);
        assert_valid_pointers(&rep, &out, "");
        assert!(
            rep.text.contains(
                "API v1 > \"before all\" hook for \"creates order\" · DatabaseError: connect ECONNREFUSED 127.0.0.1:5432 · test/db_setup.js:18:11"
            ),
            "before all hook under colon-ending suite must stay pinned:\n{}",
            rep.text
        );
        assert!(
            rep.text.contains(
                "API v1 > \"before each\" hook for \"charges card\" · Error: Timeout of 2000ms exceeded"
            ) && rep.text.contains("/repo/my tests/card.test.ts:44:5"),
            "before each hook timeout + spaced path:line:col must stay pinned:\n{}",
            rep.text
        );
        assert!(
            rep.text.contains("actual: 99")
                && rep.text.contains("expected: 100")
                && rep.text.contains("test/receipt.test.js:27:12"),
            "{}",
            rep.text
        );
    }

    #[test]
    fn zig_test_panic_signal_termination_and_error_union_locations_stay_pinned() {
        // 1. `zig test` crashing mid-suite with `thread N panic:` and `terminated with signal 6`
        //    (NO final `N passed; ... failed.` summary line!).
        let mut panic_err = String::new();
        for i in 1..=25 {
            panic_err.push_str(&format!("{i}/30 test.ok_case_{i:02}...OK\n"));
        }
        panic_err.push_str(concat!(
            "26/30 test.overflow_add...thread 12345 panic: integer overflow\n",
            "/usr/local/zig/lib/std/debug.zig:342:14: 0x10400010 in panicExtra (test)\n",
            "    @trap();\n",
            "/workspace/src/math.zig:42:17: 0x104a1b20 in addChecked (test)\n",
            "    return a + b;\n",
            "                ^\n",
            "/workspace/src/math.zig:95:24: 0x104a1c88 in test.overflow_add (test)\n",
            "    _ = addChecked(std.math.maxInt(u64), 1);\n",
            "                  ^\n",
            "error: the following test command terminated with signal 6:\n",
            "/Users/dev/.cache/zig/o/abcdef0123456789/test\n",
        ));

        let panic_rep = format(Runner::Zig, "", &panic_err, Some(1), DEFAULT_BUDGET).unwrap();
        assert_eq!(panic_rep.items.len(), 1, "{:#?}", panic_rep.items);
        assert_valid_pointers(&panic_rep, "", &panic_err);
        assert!(
            panic_rep.text.contains(
                "test.overflow_add · thread 12345 panic: integer overflow · /workspace/src/math.zig:42:17 [stderr:26-34]"
            ) && panic_rep.text.contains("return a + b;")
                && panic_rep
                    .text
                    .contains("error: the following test command terminated with signal 6"),
            "Zig panic must pin message, in-repo source loc (skipping std/debug.zig), and exact stderr span:\n{}",
            panic_rep.text
        );

        // 2. `zig test` with `error.` failure line inside an open `FAIL` block.
        let mut err_union = String::new();
        for i in 1..=20 {
            err_union.push_str(&format!("{i}/21 test.pass_{i:02}...OK\n"));
        }
        err_union.push_str(concat!(
            "21/21 test.parse_bad...FAIL (InvalidSyntax)\n",
            "error.InvalidSyntax\n",
            "/workspace/src/parser.zig:54:9: 0x104a3300 in parseHeader (test)\n",
            "    return error.InvalidSyntax;\n",
            "           ^\n",
            "20 passed; 0 skipped; 1 failed.\n",
        ));
        let err_rep = format(Runner::Zig, "", &err_union, Some(1), DEFAULT_BUDGET).unwrap();
        assert_eq!(err_rep.items.len(), 1, "{:#?}", err_rep.items);
        assert_valid_pointers(&err_rep, "", &err_union);
        assert!(
            err_rep
                .text
                .contains("test.parse_bad · FAIL (InvalidSyntax) · /workspace/src/parser.zig:54:9 [stderr:21-25]")
                && err_rep.text.contains("error.InvalidSyntax"),
            "error.InvalidSyntax must keep stack frame capture alive:\n{}",
            err_rep.text
        );
    }

    #[test]
    fn pytest_xdist_worker_prefixed_progress_preserves_failures_errors_and_tracebacks() {
        // 1. `pytest -n auto -v` with `[gw0] FAILED`, `[gw1] PASSED`, `[gw2] ERROR`,
        //    parametrized test containing spaces & `PASSED` in parameter name, and `-rN` (no short summary).
        let mut out = String::from(concat!(
            "============================= test session starts ==============================\n",
            "platform linux -- Python 3.12.3, pytest-8.3.0, pluggy-1.5.0\n",
            "plugins: xdist-3.6.1\n",
            "created: 4/4 workers\n",
            "4 workers [22 items]\n",
            "scheduling tests via LoadScheduling\n",
            "[gw0] linux -- Python 3.12.3 /usr/bin/python3\n",
            "[gw1] linux -- Python 3.12.3 /usr/bin/python3\n",
        ));
        for i in 1..=19 {
            let w = i % 4;
            out.push_str(&format!(
                "[gw{w}] [{:>3}%] PASSED tests/test_orders.py::test_ok_{i:02}\n",
                i * 100 / 22
            ));
        }
        out.push_str(concat!(
            "[gw0] [ 90%] FAILED tests/test_orders.py::test_calc[when PASSED before]\n",
            "[gw1] [ 95%] PASSED tests/test_orders.py::test_ok_20\n",
            "[gw2] [100%] ERROR tests/test_orders.py::TestCheckout::test_charge\n\n",
            "==================================== ERRORS ====================================\n",
            "________________ ERROR at setup of TestCheckout.test_charge ____________________\n",
            "[gw2] linux -- Python 3.12.3 /usr/bin/python3\n\n",
            "    @pytest.fixture\n",
            "    def gateway():\n",
            ">       raise ConnectionError(\"payment host unreachable\")\n",
            "E       ConnectionError: payment host unreachable\n\n",
            "tests/conftest.py:19: ConnectionError\n",
            "=================================== FAILURES ===================================\n",
            "____________________ test_calc[when PASSED before] _____________________________\n",
            "[gw0] linux -- Python 3.12.3 /usr/bin/python3\n\n",
            "    def test_calc(label):\n",
            ">       assert compute(label) == 100\n",
            "E       assert 95 == 100\n\n",
            "tests/test_orders.py:44: AssertionError\n",
            "==================== 1 failed, 20 passed, 1 error in 1.12s =====================\n",
        ));

        let rep = format(Runner::Pytest, &out, "", Some(1), DEFAULT_BUDGET).unwrap();
        assert_eq!(rep.items.len(), 2, "{:#?}", rep.items);
        assert_valid_pointers(&rep, &out, "");
        assert!(
            rep.text.contains("tests/test_orders.py::TestCheckout::test_charge · ERROR at setup: ConnectionError: payment host unreachable · tests/conftest.py:19"),
            "xdist ERROR nodeid + traceback must stay pinned:\n{}",
            rep.text
        );
        assert!(
            rep.text.contains("tests/test_orders.py::test_calc[when PASSED before] · assert 95 == 100 · tests/test_orders.py:44"),
            "xdist FAILED nodeid with spaces and 'PASSED' token must stay pinned:\n{}",
            rep.text
        );
        assert!(
            rep.text
                .contains("pytest: 20 progress/pass line(s) [stdout:"),
            "{}",
            rep.text
        );
        assert!(
            !rep.text.contains("other line(s)"),
            "xdist startup headers must not leak into other lines:\n{}",
            rep.text
        );
        assert!(
            rep.text.len() * 2 < out.len(),
            "expected >50% savings on pytest-xdist ({} -> {} B):\n{}",
            out.len(),
            rep.text.len(),
            rep.text
        );

        // 2. `pytest -n auto -v --tb=no -rN`: worker progress lines alone preserve failing tests.
        let mut tb_no = String::from(
            "============================= test session starts ==============================\n\
             created: 3/3 workers\n\
             3 workers [12 items]\n",
        );
        for i in 1..=10 {
            tb_no.push_str(&format!(
                "[gw{}] PASSED tests/test_fast.py::test_ok_{i:02}\n",
                i % 3
            ));
        }
        tb_no.push_str(concat!(
            "[gw0] FAILED tests/test_fast.py::test_bad_total\n",
            "[gw2] ERROR tests/test_fast.py::test_db_fixture\n",
            "==================== 1 failed, 10 passed, 1 error in 0.45s =====================\n",
        ));
        let rep2 = format(Runner::Pytest, &tb_no, "", Some(1), DEFAULT_BUDGET).unwrap();
        assert_eq!(rep2.items.len(), 2, "{:#?}", rep2.items);
        assert_valid_pointers(&rep2, &tb_no, "");
        assert!(
            rep2.text
                .contains("tests/test_fast.py::test_bad_total · FAILED [stdout:14]"),
            "{}",
            rep2.text
        );
        assert!(
            rep2.text
                .contains("tests/test_fast.py::test_db_fixture · ERROR [stdout:15]"),
            "{}",
            rep2.text
        );
        assert!(rep2.text.len() < tb_no.len(), "{}", rep2.text);
    }

    #[test]
    fn mix_exunit_pins_code_left_right_and_stacktrace_while_folding_dots_and_trace() {
        let mut out = String::from(concat!(
            "Running ExUnit with seed: 424242, max_cases: 16\n",
            "Excluding tags: [:slow]\n\n",
        ));
        for _ in 0..8 {
            out.push_str("........................................\n");
        }
        out.push_str(concat!(
            "\n",
            "  1) test computes VAT (MyApp.BillingTest)\n",
            "     test/my_app/billing_test.exs:42\n",
            "     Assertion with == failed\n",
            "     code:  assert Billing.total(100) == 120\n",
            "     left:  115\n",
            "     right: 120\n",
            "     stacktrace:\n",
            "       (elixir 1.17.2) lib/enum.ex:987: Enum.reduce/3\n",
            "       (my_app 0.1.0) lib/my_app/billing.ex:33: MyApp.Billing.total/1\n",
            "       test/my_app/billing_test.exs:45: (test)\n\n",
            "  2) test formats invoice (MyApp.InvoiceTest)\n",
            "     test/my_app/invoice_test.exs:18\n",
            "     Assertion with == failed\n",
            "     code:  assert Invoice.render(order) == expected\n",
            "     left:\n",
            "       %{status: :draft, total: 115}\n",
            "     right:\n",
            "       %{status: :paid, total: 120}\n",
            "     stacktrace:\n",
            "       test/my_app/invoice_test.exs:22: (test)\n\n",
            "Finished in 0.8 seconds (0.3s async, 0.5s sync)\n",
            "322 tests, 2 failures\n\n",
            "Randomized with seed 424242\n",
        ));

        let rep = format(Runner::Mix, &out, "", Some(2), DEFAULT_BUDGET).unwrap();
        assert_eq!(rep.items.len(), 2, "{:#?}", rep.items);
        assert_valid_pointers(&rep, &out, "");
        for expected in [
            "test computes VAT (MyApp.BillingTest)",
            "code:  assert Billing.total(100) == 120",
            "left:  115",
            "right: 120",
            "stacktrace: (my_app 0.1.0) lib/my_app/billing.ex:33: MyApp.Billing.total/1",
            "test formats invoice (MyApp.InvoiceTest)",
            "left: %{status: :draft, total: 115}",
            "right: %{status: :paid, total: 120}",
            "stacktrace: test/my_app/invoice_test.exs:22: (test)",
            "mix test: 8 passed/progress line(s) [stdout:4-11]",
            "322 tests, 2 failures",
        ] {
            assert!(
                rep.text.contains(expected),
                "missing `{expected}` in:\n{}",
                rep.text
            );
        }
        assert!(
            !rep.text.contains("lib/enum.ex:987"),
            "elixir stdlib frame should be skipped in favor of app frame:\n{}",
            rep.text
        );
        assert!(
            !rep.text.contains("other line(s)"),
            "ExUnit chatter must fold cleanly:\n{}",
            rep.text
        );
        assert!(rep.text.len() < out.len(), "{}", rep.text);
    }

    #[test]
    fn swift_testing_parameterized_ctest_gtest_catch2_and_dart_expected_actual_which() {
        // 1. Swift Testing parameterized + unquoted + `↳` detail + XCTest column diagnostic.
        let mut swift_out = String::from(concat!(
            "Building for debugging...\n",
            "[1/3] Emitting module AppTests\n",
            "Build complete! (0.42s)\n",
            "◇ Test run started.\n",
            "↳ Testing Library Version: 102 (arm64-apple-macos14.0)\n",
            "◇ Suite \"OrderTests\" started.\n",
        ));
        for i in 1..=15 {
            swift_out.push_str(&format!(
                "✔ Test \"valid order {i:02}\" passed after 0.001 seconds.\n"
            ));
        }
        swift_out.push_str(concat!(
            "✔ Passing 1 argument \"USD\" to \"parses currencies\" passed after 0.001 seconds.\n",
            "✘ Passing 1 argument \"XYZ\" to \"parses currencies\" recorded an issue at OrderTests.swift:58:9: Expectation failed: currency != nil\n",
            "↳ input = \"XYZ\", result = nil\n",
            "✘ Passing 1 argument \"XYZ\" to \"parses currencies\" failed after 0.001 seconds with 1 issue.\n",
            "✘ Test \"parses currencies\" with 2 test cases failed after 0.003 seconds with 1 issue.\n",
            "✘ Test rejectsNegativeQty() recorded an issue at OrderTests.swift:72:5: Expectation failed: qty >= 0\n",
            "✘ Test rejectsNegativeQty() failed after 0.001 seconds with 1 issue.\n",
            "✘ Suite \"OrderTests\" failed after 0.025 seconds with 2 issues.\n",
            "✘ Test run with 17 tests in 1 suite failed after 0.028 seconds with 2 issues.\n",
        ));
        let swift_rep = format(Runner::Swift, &swift_out, "", Some(1), DEFAULT_BUDGET).unwrap();
        assert_eq!(swift_rep.items.len(), 2, "{:#?}", swift_rep.items);
        assert_valid_pointers(&swift_rep, &swift_out, "");
        for expected in [
            "parses currencies · Expectation failed: currency != nil · OrderTests.swift:58:9",
            "input = \"XYZ\", result = nil",
            "rejectsNegativeQty() · Expectation failed: qty >= 0 · OrderTests.swift:72:5",
            "swift test: 16 passed test(s) [stdout:",
        ] {
            assert!(
                swift_rep.text.contains(expected),
                "swift missing `{expected}` in:\n{}",
                swift_rep.text
            );
        }
        assert!(
            !swift_rep.text.contains("other line(s)"),
            "Swift Testing metadata/arg lines must not leak:\n{}",
            swift_rep.text
        );
        assert!(swift_rep.text.len() * 2 < swift_out.len());

        // 2. CTest with GoogleTest + Catch2 `--output-on-failure` and `***Exception: Exit code 0xc0000005`.
        let mut ctest_out = String::from("Test project /repo/build\n");
        for i in 1..=20 {
            let tag = format!("#{i}");
            ctest_out.push_str(&format!(
                "      Start {i:>2}: test_ok_{i:02}\n\
                 {i:>2}/23 Test {tag:>3}: test_ok_{i:02} ........................   Passed    0.01 sec\n"
            ));
        }
        ctest_out.push_str(concat!(
            "      Start 21: gtest_parser\n",
            "21/23 Test #21: gtest_parser ......................***Failed    0.08 sec\n",
            "[==========] Running 1 test from 1 test suite.\n",
            "[ RUN      ] ParserTest.RejectsBadHeader\n",
            "/repo/tests/parser_test.cpp:42: Failure\n",
            "Expected equality of these values:\n",
            "  parse(bad_input)\n",
            "    Which is: 500\n",
            "  200\n",
            "[  FAILED  ] ParserTest.RejectsBadHeader (2 ms)\n",
            "      Start 22: catch2_codec\n",
            "22/23 Test #22: catch2_codec ......................***Failed    0.04 sec\n",
            "tests/codec_test.cpp:88: FAILED:\n",
            "  REQUIRE( decode(buf) == 42 )\n",
            "with expansion:\n",
            "  0 == 42\n",
            "      Start 23: crash_test\n",
            "23/23 Test #23: crash_test ........................***Exception: Exit code 0xc0000005  0.02 sec\n\n",
            "87% tests passed, 3 tests failed out of 23\n\n",
            "Total Test time (real) =   0.45 sec\n\n",
            "The following tests FAILED:\n",
            "\t 21 - gtest_parser (Failed)\n",
            "\t 22 - catch2_codec (Failed)\n",
            "\t 23 - crash_test (SEGFAULT)\n",
        ));
        let ctest_rep = format(
            Runner::Ctest,
            &ctest_out,
            "Errors while running CTest\n",
            Some(8),
            DEFAULT_BUDGET,
        )
        .unwrap();
        assert_eq!(ctest_rep.items.len(), 3, "{:#?}", ctest_rep.items);
        assert_valid_pointers(&ctest_rep, &ctest_out, "Errors while running CTest\n");
        for expected in [
            "gtest_parser · /repo/tests/parser_test.cpp:42: Failure",
            "Expected equality of these values:",
            "Which is: 500",
            "catch2_codec · tests/codec_test.cpp:88: FAILED:",
            "REQUIRE( decode(buf) == 42 )",
            "0 == 42",
            "crash_test · Exception: Exit code 0xc0000005",
            "ctest: 20 passed test(s) [stdout:",
        ] {
            assert!(
                ctest_rep.text.contains(expected),
                "ctest missing `{expected}` in:\n{}",
                ctest_rep.text
            );
        }
        assert!(ctest_rep.text.len() * 2 < ctest_out.len());

        // 3. Dart test long `Expected:`/`Actual:` + `Which:` + `Differ at offset` + distinct `Which:` not merged.
        let mut dart_out = String::from("00:00 +0: loading test/diff_test.dart\n");
        for i in 1..=20 {
            dart_out.push_str(&format!(
                "00:01 +{i}: test/diff_test.dart: passing check {i:02}\n"
            ));
        }
        let long_expected = format!("Expected: '{}'", "alpha_beta_gamma_".repeat(8));
        let long_actual = format!("Actual: '{}'", "alpha_beta_delta_".repeat(8));
        dart_out.push_str(&format!(
            "00:02 +20 -1: test/diff_test.dart: compares long payload [E]\n\
             \x20\x20{long_expected}\n\
             \x20\x20\x20\x20{long_actual}\n\
             \x20\x20\x20\x20\x20Which: is different.\n\
             \x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20Expected: alpha_beta_gamma_\n\
             \x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20Actual: alpha_beta_delta_\n\
             \x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20^\n\
             \x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20Differ at offset 11\n\
             \x20\x20package:matcher            expect\n\
             \x20\x20test/diff_test.dart 64:5   main.<fn>\n\
             00:02 +20 -2: test/diff_test.dart: checks list item [E]\n\
             \x20\x20Expected: [1, 2, 3]\n\
             \x20\x20\x20\x20Actual: [1, 9, 3]\n\
             \x20\x20\x20\x20\x20Which: at location [1] is <9> instead of <2>\n\
             \x20\x20package:matcher            expect\n\
             \x20\x20test/diff_test.dart 78:5   main.<fn>\n\
             00:03 +20 -2: Some tests failed.\n"
        ));
        let dart_rep = format(Runner::DartTest, &dart_out, "", Some(1), DEFAULT_BUDGET).unwrap();
        assert_eq!(dart_rep.items.len(), 2, "{:#?}", dart_rep.items);
        assert_valid_pointers(&dart_rep, &dart_out, "");
        for expected in [
            "test/diff_test.dart: compares long payload",
            "Actual: 'alpha_beta_delta_",
            "Which: is different.",
            "Differ at offset 11",
            "test/diff_test.dart:64:5",
            "test/diff_test.dart: checks list item",
            "Expected: [1, 2, 3], Actual: [1, 9, 3]",
            "Which: at location [1] is <9> instead of <2>",
            "test/diff_test.dart:78:5",
            "dart test: 21 progress/pass line(s) [stdout:1-21]",
        ] {
            assert!(
                dart_rep.text.contains(expected),
                "dart missing `{expected}` in:\n{}",
                dart_rep.text
            );
        }
        assert!(dart_rep.text.len() < dart_out.len(), "{}", dart_rep.text);
    }

    #[test]
    fn render_group_headlines_guards_cross_stream_line_ranges() {
        let mut f1 = RawFailure::new("tests/alpha.rs::case_one".to_owned(), Stream::Stdout, 10);
        f1.end = 15;
        f1.error = "connection refused".to_owned();
        let mut f2 = RawFailure::new("tests/beta.rs::case_two".to_owned(), Stream::Stderr, 200);
        f2.end = 210;
        f2.error = "connection refused".to_owned();

        // Cross-stream group at Headlines level must emit head's own span (`[stdout:10-15]`),
        // never an out-of-range `[stdout:10-210]`.
        let mut cross_out = String::new();
        render_group(&mut cross_out, &[&f1, &f2], RenderLevel::Headlines);
        assert!(
            cross_out.contains("[stdout:10-15]"),
            "cross-stream headline must keep head span:\n{cross_out}"
        );
        assert!(
            !cross_out.contains("[stdout:10-210]"),
            "cross-stream headline must not leak stderr end line into stdout tag:\n{cross_out}"
        );

        // Same-stream group still spans `[stdout:10-210]`.
        let mut f3 = RawFailure::new("tests/gamma.rs::case_three".to_owned(), Stream::Stdout, 200);
        f3.end = 210;
        f3.error = "connection refused".to_owned();
        let mut same_out = String::new();
        render_group(&mut same_out, &[&f1, &f3], RenderLevel::Headlines);
        assert!(
            same_out.contains("[stdout:10-210]"),
            "same-stream headline should cover full range:\n{same_out}"
        );
    }

    #[test]
    fn mix_scan_sums_umbrella_child_app_failures_without_overwriting() {
        // 1. Umbrella run: app A has 1 failure, app B has 0 failures -> total is 1 (not overwritten to 0).
        let mut umbrella_ok = String::from("==> billing\n");
        for _ in 0..8 {
            umbrella_ok.push_str("........................................\n");
        }
        umbrella_ok.push_str(concat!(
            "\n  1) test charges card (Billing.ChargeTest)\n",
            "     test/billing/charge_test.exs:14\n",
            "     Assertion with == failed\n",
            "     code:  assert Charge.run(10) == :ok\n",
            "     left:  :error\n",
            "     right: :ok\n",
            "Finished in 0.4 seconds\n",
            "120 tests, 1 failure\n\n",
            "==> web\n",
        ));
        for _ in 0..8 {
            umbrella_ok.push_str("........................................\n");
        }
        umbrella_ok.push_str("Finished in 0.2 seconds\n80 tests, 0 failures\n");

        let rep = format(Runner::Mix, &umbrella_ok, "", Some(2), DEFAULT_BUDGET)
            .expect("umbrella run with app B clean should not be rejected as contradictory");
        assert_eq!(rep.items.len(), 1, "{:#?}", rep.items);
        assert!(rep.text.contains("test charges card (Billing.ChargeTest)"));
        assert_valid_pointers(&rep, &umbrella_ok, "");

        // 2. Umbrella run: app A reports 2 failures (only 1 parsed) + app B reports 1 failure (1 parsed).
        //    Summing gives reported_failures = 3 > 2 parsed -> must fail closed (`None`) instead of
        //    silently dropping app A's unparsed failure!
        let mut umbrella_unparsed = String::from("==> billing\n");
        for _ in 0..8 {
            umbrella_unparsed.push_str("........................................\n");
        }
        umbrella_unparsed.push_str(concat!(
            "\n  1) test charges card (Billing.ChargeTest)\n",
            "     test/billing/charge_test.exs:14\n",
            "     Assertion with == failed\n",
            "Finished in 0.4 seconds\n",
            "120 tests, 2 failures\n\n",
            "==> web\n",
            "\n  1) test renders home (Web.PageTest)\n",
            "     test/web/page_test.exs:9\n",
            "     Assertion with == failed\n",
            "Finished in 0.2 seconds\n",
            "80 tests, 1 failure\n",
        ));
        assert!(
            format(Runner::Mix, &umbrella_unparsed, "", Some(2), DEFAULT_BUDGET).is_none(),
            "umbrella run with unparsed failure in app A must fail closed when summing child app failures"
        );
    }

    #[test]
    fn ctest_scan_does_not_close_output_on_failure_block_on_diagnostic_starting_with_test_space() {
        let mut ctest_out = String::from("Test project /repo/build\n");
        for i in 1..=16 {
            let tag = format!("#{i}");
            ctest_out.push_str(&format!(
                "test {i}\n\
                       Start {i:>2}: test_ok_{i:02}\n\
                 {i:>2}/17 Test {tag:>3}: test_ok_{i:02} ........................   Passed    0.01 sec\n"
            ));
        }
        ctest_out.push_str(concat!(
            "test 17\n",
            "      Start 17: helper_suite\n",
            "17/17 Test #17: helper_suite ......................***Failed    0.05 sec\n",
            "test helper failed: bad token in fixture\n",
            "/repo/tests/helper_test.cpp:73: Failure\n",
            "Expected: 200\n",
            "Actual: 500\n\n",
            "94% tests passed, 1 tests failed out of 17\n\n",
            "Total Test time (real) =   0.25 sec\n\n",
            "The following tests FAILED:\n",
            "\t 17 - helper_suite (Failed)\n",
        ));
        let rep = format(
            Runner::Ctest,
            &ctest_out,
            "Errors while running CTest\n",
            Some(8),
            DEFAULT_BUDGET,
        )
        .expect("ctest report should compact");
        assert_eq!(rep.items.len(), 1, "{:#?}", rep.items);
        assert_valid_pointers(&rep, &ctest_out, "Errors while running CTest\n");
        for expected in [
            "helper_suite",
            "/repo/tests/helper_test.cpp:73: Failure",
            "Expected: 200",
            "Actual: 500",
        ] {
            assert!(
                rep.text.contains(expected),
                "ctest diagnostic after `test helper failed:` must be preserved (`{expected}`):\n{}",
                rep.text
            );
        }
        assert!(is_ctest_test_header("test 17"));
        assert!(!is_ctest_test_header("test helper failed: bad token"));
        assert!(!is_ctest_test_header("test 17 failed"));
    }
}
