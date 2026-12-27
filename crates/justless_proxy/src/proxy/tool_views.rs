//! Structured proxy live-zone compactors for cloud/Kubernetes/IaC views,
//! security audits, search, directory listing, dependency tree/graph,
//! compiler/linter diagnostic, and test-runner outputs.
//!
//! All compactors are **strictly fail-closed**: prose paragraphs, logs,
//! timestamps, URLs, YAML/JSON configs, source code without a `file_hint`,
//! stack traces, and already-compacted `[justless ...]` payloads return `None`
//! so higher-priority compactors or the failure-preserving head/tail fallback
//! handle them safely.
//!
//! Whenever a `justless_reports` or `justless_views` compactor emits
//! `[stdout:A-B]` / `[stdout:A]` (or `[×N, first stdout:A, last stdout:B]`)
//! line references, we rewrite them to proxy-native `[LA-LB]` / `[LA]` spans
//! matching `justless recall <id> --from A --to B` (since proxy observations
//! archive a single text value rather than separate `--stream stdout` logs).

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

use justless_core::text::Stream;
use justless_core::view_util::{KUBECTL_VALUE_FLAGS, skip_global_flags, strip_ansi_cow};
use justless_reports::cargo_tests;
use justless_reports::js_tests;
use justless_reports::lint::{Lint, Tool};
use justless_reports::listing::{Listing, noise_prefix};
use justless_reports::polyglot_tests::{self, Runner as PolyglotRunner};
use justless_reports::search::{Search, clip, plural};
use justless_reports::summary::{Parser as SummaryParser, short};

/// Upper bound on text inspected by tool-view compactors (matches `compact::MAX_STRUCTURED_BYTES`).
const MAX_TOOL_VIEW_BYTES: usize = 2 * 1024 * 1024;
/// Minimum non-empty matching lines for flat search output.
const MIN_SEARCH_LINES: usize = 12;
/// Minimum non-empty lines for plain path listing output.
const MIN_PATH_LISTING_LINES: usize = 20;
/// Minimum `ls -l` permission rows required to classify as an `ls -l` listing.
const MIN_LS_LONG_LINES: usize = 12;
/// Minimum branch lines required to classify as `tree` output.
const MIN_TREE_LINES: usize = 15;
/// Maximum line length for a single fallback search snippet.
const SEARCH_SNIPPET_BYTES: usize = 160;

// ---------------------------------------------------------------------------
// Regexes for strict fail-closed pre-classification

static CARGO_RUNNING_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^running \d+ tests?$").unwrap());
static PYTEST_SUMMARY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^=*\s*(?:\d+\s+(?:failed|passed|skipped|xfailed|xpassed|errors?|warnings?|deselected)(?:,\s*)?)+\s+in\s+\d+(?:\.\d+)?s\b.*=*$",
    )
    .unwrap()
});
static BUN_PASS_LINE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*\d+\s+pass$").unwrap());
static BUN_RAN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^Ran \d+ tests? across \d+ files?\b").unwrap());
static PLAYWRIGHT_RUNNING_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^Running \d+ tests? using \d+ workers?\b").unwrap());
static PLAYWRIGHT_TOTAL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*\d+\s+(?:passed|failed)\s+\(").unwrap());
static UNITTEST_RAN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^Ran \d+ tests? in \d+(?:\.\d+)?s$").unwrap());
static MIX_FINISHED_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^Finished in \d+(?:\.\d+)? seconds\b").unwrap());
static MIX_TESTS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\d+ tests?,\s+\d+ failures?\b").unwrap());
static DART_TEST_LINE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\d{2}:\d{2}\s+\+\d+").unwrap());
static BAZEL_EXECUTED_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^Executed \d+ out of \d+ tests?:").unwrap());
static BAZEL_TARGET_STATUS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:@{1,2}[A-Za-z0-9_.+-]+)?//[^\s]+\s+(?:\(cached\)\s+)?(?:PASSED|FAILED TO BUILD|FAILED|TIMEOUT|FLAKY|INCOMPLETE|SKIPPED|NO STATUS)\b",
    )
    .unwrap()
});
static MINITEST_RUNS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^\d+\s+runs?,\s+\d+\s+assertions?,\s+\d+\s+failures?,\s+\d+\s+errors?,\s+\d+\s+skips?\b",
    )
    .unwrap()
});
static MINITEST_FINISHED_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^Finished in \d+(?:\.\d+)?s,\s+\d+(?:\.\d+)? runs/s,\s+\d+(?:\.\d+)? assertions/s\.",
    )
    .unwrap()
});
static ZIG_TEST_LINE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\d+/\d+\s+\S+\.\.\.(?:OK|SKIP|FAIL\b)").unwrap());
static ZIG_SUMMARY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:\d+\s+passed;\s+\d+\s+skipped;\s+\d+\s+failed|All \d+ tests? passed\.)")
        .unwrap()
});
static ZIG_BUILD_SUMMARY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^Build Summary:\s+\d+/\d+\s+steps?\s+succeeded;.*\d+/\d+\s+tests?\s+passed")
        .unwrap()
});
static MOCHA_PASSING_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*\d+\s+passing\s+\(\d+(?:\.\d+)?(?:ms|s|m|h)\)\s*$").unwrap());
static MOCHA_FAILING_PENDING_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*\d+\s+(?:failing|pending)\s*$").unwrap());
static NONZERO_FAILED_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b([1-9]\d*)\s+failed\b").unwrap());

// Compiler / linter pre-classification regexes (strictly unambiguous diagnostic forms).
static LINT_RUST_HEADER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(error|warning)(?:\[([A-Za-z0-9_/-]+)\])?: .+$").unwrap());
static LINT_ARROW_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^\s*(?:(?:-->|╭▸|┌─)\s*.+?:\d+|(?:╭─|,-)\[.+?:\d+(?::\d+)?\]|at\s+(?:file://)?[^()\r\n]+?\.[A-Za-z0-9]+:\d+)",
    )
    .unwrap()
});
static LINT_CODE_HEADER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Z]{1,4}\d{2,5}\s+(?:\[\*\]\s+)?.+$").unwrap());
static LINT_DENO_CHECK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^TS\d+\s+\[(ERROR|WARNING)\]:\s+.+$").unwrap());
static LINT_OXLINT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^\s*([×✖!⚠x])\x{fe0f}?\s+(?:[A-Za-z0-9_@/-]+\([A-Za-z0-9_./-]+\)|(?:@[a-z0-9_-]+/)?[a-z][a-z0-9_]*(?:-[a-z0-9_]+|/[a-z0-9_-]+)+):\s+.+$",
    )
    .unwrap()
});
static LINT_TRIVY_LOG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\d{4}-\d{2}-\d{2}T\S+\s+(?:INFO|WARN)\s+").unwrap());
static LINT_TRIVY_TARGET_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^\S.*?\s+\((npm|cargo|pip|pipenv|poetry|uv|gomod|gobinary|yarn|pnpm|bun|bundler|composer|jar|pom|gradle|nuget|pub|mix|swift|dockerfile|terraform|cloudformation|kubernetes|helm|azure-arm|ansible|secrets|alpine|debian|ubuntu|redhat|centos|amazon|oracle|suse|photon|wolfi|chainguard|distroless|os-pkgs|python-pkg|node-pkg|rust-binary|conan|conda|cocoapods|hex|hackage)\)\s*$",
    )
    .unwrap()
});
static LINT_TRIVY_UNDERLINE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^={3,}\s*$").unwrap());
static LINT_TRIVY_TOTAL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:Total|Failures):\s+\d+\s+\(UNKNOWN:\s*\d+,\s*LOW:\s*\d+").unwrap()
});
static LINT_TRIVY_TESTS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^Tests:\s+\d+\s+\(SUCCESSES:\s*\d+,\s*FAILURES:\s*\d+\)").unwrap()
});
static LINT_TRIVY_MISCONFIG_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[A-Z][A-Z0-9_-]*\d[A-Z0-9_-]*\s+\((CRITICAL|HIGH|MEDIUM|LOW|UNKNOWN)\):\s+.+$")
        .unwrap()
});
static LINT_TRIVY_SEV_HEAD_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(CRITICAL|HIGH|MEDIUM|LOW|UNKNOWN):\s+.+?\s+\([A-Za-z0-9_.-]+\)\s*$").unwrap()
});
static LINT_TRIVY_BLOCK_LOC_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s+[^\s:][^:\r\n]*:\d+(?:-\d+)?\s*$").unwrap());
static LINT_TRIVY_BLOCK_SNIPPET_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*(?:\d+|\.\.\.)\s+[┌│└\[\s]").unwrap());
static LINT_CHECKOV_CHECK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"^Check:\s+[A-Z][A-Z0-9_]+:\s+"?.+?"?\s*$"#).unwrap());
static LINT_CHECKOV_RESULTS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^Passed checks:\s*\d+,\s*Failed checks:\s*\d+,\s*Skipped checks:\s*\d+").unwrap()
});
static LINT_CHECKOV_FRAMEWORK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z][a-z0-9_-]* scan results:\s*$").unwrap());
static LINT_CHECKOV_RESOURCE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s+(FAILED|PASSED|SKIPPED) for resource:\s+.+?\s*$").unwrap());
static LINT_CHECKOV_FILE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s+File:\s+.+?:\d+(?:-\d+)?\s*$").unwrap());
static LINT_CHECKOV_SEV_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s+Severity:\s+(CRITICAL|HIGH|MEDIUM|LOW|INFO)\s*$").unwrap());
static LINT_DETEKT_RULESET_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([a-z][a-z0-9_-]*)\s+-\s+\d+(?:min|h|d|s)\s+debt\s*$").unwrap());
static LINT_DETEKT_FINDING_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^\s+[A-Z][A-Za-z0-9_]+\s+-\s+.+?\s+at\s+[^\s:](?:[^:]|:[^\s\d])*?\.(?:kt|kts|java):\d+(?::\d+)?(?:\s+-\s+.+)?\s*$",
    )
    .unwrap()
});
static LINT_DETEKT_OVERALL_DEBT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^Overall debt:\s+\S+\s*$").unwrap());
static LINT_DETEKT_RULESET_COUNT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z][a-z0-9_-]*\s+-\s+\d+\s+findings?\s*$").unwrap());
static LINT_DETEKT_FAILED_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:Build|Analysis) failed with \d+ (?:weighted )?issues?\.?\s*$").unwrap()
});
static LINT_DETEKT_CLEAN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^detekt finished in \d+\s*ms\.?\s*$").unwrap());
static LINT_GITLEAKS_FIELD_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(Finding|Secret|RuleID|Entropy|File|Line|StartLine|EndLine|Commit|Author|Email|Date|Message|Link|Fingerprint):\s*(.*)$",
    )
    .unwrap()
});
static LINT_GITLEAKS_BANNER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*(?:○|│╲|│ ○|○ ░|░\s+gitleaks)\s*$").unwrap());
static LINT_GITLEAKS_LOG_INFO_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:\d{1,2}:\d{2}(?:AM|PM)\s+)?INF\s+(?:\d+\s+commits?\s+scanned\.?|scanned\s+~.*|scan completed in\s+\S+|no leaks found)\s*$",
    )
    .unwrap()
});
static LINT_GITLEAKS_LOG_LEAKS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:\d{1,2}:\d{2}(?:AM|PM)\s+)?WRN\s+leaks found:\s*\d+\s*$").unwrap()
});
static LINT_BIOME_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\S.*?:\d+:\d+\s+(?:lint|format|organizeImports|assist|parse)[/\w-]+\s+━+")
        .unwrap()
});
static LINT_TSC_MSBUILD_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*\S.*?\(\d+,\d+\):\s+(error|warning)\s+[A-Z]{1,6}\d+:\s+.+$").unwrap()
});
static LINT_MAVEN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\[(ERROR|WARNING)\]\s+.+?:\[\d+(?:,\d+)?\]\s+.+$").unwrap());
static LINT_KOTLIN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[ew]:\s+(?:file://)?.+?:\d+:\d+:?\s+.+$").unwrap());
static LINT_CPPCHECK_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:\[.+?:\d+(?::\d+)?\]\s*->\s*)?\[[^\[\]]+?:\d+(?::\d+)?\]:\s+\((error|warning|style|performance|portability|information)\)\s+.+$",
    )
    .unwrap()
});
static LINT_MARKDOWNLINT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\S.*?:\d+(?::\d+)?:?\s+(?:(?:error|warning)\s+)?MD\d{3}(?:/[a-z0-9-]+)*\s+.+$")
        .unwrap()
});
static LINT_STYLELINT_COMPACT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\S.*?:\s+line\s+\d+,\s+col\s+\d+,\s+(error|warning)\s+-\s+.+$").unwrap()
});
static LINT_PYRIGHT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s+\S.*?:\d+:\d+\s+-\s+(error|warning|information):\s+.*$").unwrap()
});
static LINT_HADOLINT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\S.*?:\d+(?::\d+)?\s+(?:DL|SC)\d{4}\s+(error|warning|info|style):\s+.+$").unwrap()
});
static LINT_DART_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*(?i)(error|warning|info|hint)\s+(?:•|-)\s+.+\.[A-Za-z0-9]+:\d+").unwrap()
});
static LINT_ESLINT_ROW_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s+\d+:\d+\s+(?:(error|warning)|(✖|×|⚠|‼|!))\s+.+").unwrap());
static LINT_ESLINT_FILE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:(?:/|[A-Za-z]:[\\/])[^:]*?|(?:\.{0,2}/)?[^\s:]+)\.[A-Za-z0-9]+$").unwrap()
});
static LINT_SHELLCHECK_FILE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^In .+ line \d+:$").unwrap());
static LINT_SHELLCHECK_ROW_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*\^--\s+SC\d{4}\s+\((error|warning|info|style)\):").unwrap());
static LINT_SQLFLUFF_ROW_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^L:\s*\d+\s*\|\s*P:\s*\d+\s*\|\s*[A-Z][A-Z0-9]{1,5}\s*\|").unwrap()
});
static LINT_CREDO_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:[┃|]\s*)?\[[WDRFC]\]\s+[↑↗→↘↓]\s+").unwrap());
static LINT_TFLINT_HEADER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(Error|Warning|Notice):\s+.+$").unwrap());
static LINT_TFLINT_LOC_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s+on\s+.+?\s+line\s+\d+(?:,\s+.*)?:\s*$").unwrap());
static LINT_DASH_SEV_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?i)(error|warning|notice)\s+-\s+.+$").unwrap());
static LINT_BANDIT_ISSUE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^>> Issue:\s+\[[A-Z]\d{3}(?::[A-Za-z0-9_]+)?\]\s+.+$").unwrap());
static LINT_BANDIT_LOC_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s+Location:\s+.+?:\d+(?::\d+)?\s*$").unwrap());
static LINT_BANDIT_SEV_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s+Severity:\s+(High|Medium|Low|Undefined)\s+Confidence:\s+").unwrap()
});
static LINT_BANDIT_SNIPPET_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\d+[\t ]").unwrap());
static LINT_SEMGREP_ARROW_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*(❯{1,3}❱|❱)\s+[A-Za-z0-9_./:-]+\s*$").unwrap());
static LINT_SEMGREP_SNIPPET_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*\d+┆").unwrap());
static LINT_HELM_HEADER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^==> Linting\s+\S").unwrap());
static LINT_HELM_FINDING_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\[(ERROR|WARNING|INFO)\]\s+[^:\s][^:]*?:\s+.+$").unwrap());
static LINT_HELM_SUMMARY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:Error:\s+)?\d+ chart\(s\) linted,\s+\d+ chart\(s\) failed\s*$").unwrap()
});
static LINT_CARGO_DENY_OUTCOME_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:(?:advisories|bans|licenses|sources) (?:ok|FAILED|warnings)(?:,\s*)?)+$")
        .unwrap()
});
static LINT_LOCATED_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^([^\s:](?:[^:]|:[^\s\d])*?\.[A-Za-z0-9]+):(\d+)(?::(\d+))?:\s+(.+)$").unwrap()
});
static LINT_SEVERITY_MSG_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?i)(fatal error|error|warning|note|info|information|style|performance|portability|hint|refactor|convention)(?:\[[A-Za-z0-9_]+\])?:\s*.+$",
    )
    .unwrap()
});
static LINT_BRACKET_SEV_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?i)\[(error|warning)\]\s+.+$").unwrap());
static LINT_CODE_MSG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Z]{1,4}\d{2,5}:?\s+(?:\[\*\]\s+)?.+$").unwrap());
static LINT_RUBOCOP_MSG_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[CWEFR]:\s+(?:\[Correctable\]\s+)?[A-Z][A-Za-z]+/[A-Za-z0-9]+:\s+.+$").unwrap()
});
static LINT_TRAILING_RULE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\s+(?:\([a-z][a-z0-9_-]*(?::[a-z][a-z0-9_-]+)?\)|\[-?[A-Za-z][\w.:/,=-]*\])$")
        .unwrap()
});
static LINT_GO_PKG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^# [A-Za-z0-9_./-]+(?: \[[A-Za-z0-9_./-]+\])?$").unwrap());
static LINT_SNIPPET_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*(?:\d*\s*[|│·]|\d+\s*[+~-]\s)").unwrap());
static LINT_TOTAL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:Found \d+ (?:errors?|warnings?(?:\s+and\s+\d+\s+errors?)?)|✖ \d+ problems?|\d+ problems? \(|warning: `[^`]+` .* generated \d+ warning|warning: \d+ warnings? emitted|error: could not compile|error: aborting due to|Finished |Compiling |Checking |Blocking |Running |For more information about|Some errors have detailed explanations|Checked \d+ files|Summary: \d+ error|\d+ issues? found|\d+ issue\(s\) found|Ran \d+ rules? on \d+ files?:|• Findings:|Findings: \d+|Code scanned:|Run metrics:|Test results:|Run started:\d{4}-\d{2}-\d{2}|Files skipped \(\d+\):)",
    )
    .unwrap()
});

// `ls -l` row prefix (mirrors `justless_reports::listing::LONG`).
static LS_LONG_ROW_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^[-dlcbpsDnw?][-rwxsStTl]{9}[@+.]?\s+\d+\s+\S+\s+\S+\s+(?:\d+,\s+)?\S+\s+(?:\d{4}-\d{2}-\d{2}|\d{2}-\d{2}\s+\d{2}:\d{2}|\S+\s+\S+\s+(?:\d{1,2}:\d{2}|\d{4}))",
    )
    .unwrap()
});

// Cloud & security audit content-classification regexes (strictly fail-closed).
static CLOUD_TF_ON_LINE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^on\s+.+?\s+line\s+\d+(?:,\s+.*)?:\s*$").unwrap());
static CLOUD_ROLLOUT_ROW_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\d+\s+\S").unwrap());
static CLOUD_EC2_ID_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bi-[0-9a-f]{8,17}\b").unwrap());
static CLOUD_EC2_TYPE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\b[a-z][a-z0-9]{1,5}\.(?:nano|micro|small|medium|large|\d*xlarge|metal(?:-\d+xl)?)\b",
    )
    .unwrap()
});
static CLOUD_S3_OBJ_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^\d{4}-\d{2}-\d{2}\s+\d{2}:\d{2}:\d{2}\s+(?:\d+|\d+(?:\.\d+)?\s+(?:Bytes|KiB|MiB|GiB|TiB|PiB))\s+(\S+)\s*$",
    )
    .unwrap()
});
static CLOUD_S3_PRE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*PRE\s+\S+/\s*$").unwrap());
static CLOUD_TABLE_COL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\S(?:[^\t ]| [^\t ])*").unwrap());
static AUDIT_ADVISORY_ID_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\b(?:CVE-\d{4}-\d{4,7}|GHSA-[0-9a-zA-Z]{4}-[0-9a-zA-Z]{4}-[0-9a-zA-Z]{4}|PYSEC-\d{4}-\d{1,6}|RUSTSEC-\d{4}-\d{4,6}|OSV-\d{4}-\d{1,6})\b",
    )
    .unwrap()
});

// ---------------------------------------------------------------------------
// Public entry points wired into `compact_payload_depth`

/// Attempts to compact recognized cloud / Kubernetes / IaC display outputs
/// (`terraform validate` / `tofu validate`, `kubectl rollout history` /
/// `oc rollout history`, `helm history`, `helm status`,
/// `aws ec2 describe-instances --output text|table`,
/// `gcloud sql instances list`, `gcloud run services list`,
/// `gcloud container clusters list`, and other allowlisted `gcloud ... list`,
/// `az aks nodepool list`, `az webapp list`, `az containerapp list`, and other
/// allowlisted `az ... list -o table`, `aws cloudformation describe-stack-events`,
/// `aws s3 ls`, and `kubectl diff` / `helm template` when paired via `cmd_hint`)
/// by delegating directly to `justless_views::cloud_views` and rewriting
/// `[stdout:A-B]` pointers to proxy-native `[LA-LB]` spans.
///
/// Strictly fail-closed: rejects JSON/XML/YAML machine payloads, explicit
/// machine-mode flags (`-json`, `-o json|yaml`, `-ojson`, `-oyaml`, `--output`,
/// `--format json|yaml`, `--uri`, `--raw-links`, `--debug`, `--revision`,
/// `--query`), secret-bearing cloud subcommands (`aws sts`, `gcloud secrets`,
/// `az keyvault`), ordinary prose, source code, and generic SQL/CLI tables.
pub(super) fn compact_cloud_view(
    text: &str,
    budget: usize,
    cmd_hint: Option<&str>,
) -> Option<String> {
    if !eligible_input(text, budget) || looks_like_machine_lint_payload(text) {
        return None;
    }

    if let Some(cmd) = cmd_hint {
        match classify_cloud_cmd_hint(cmd) {
            CloudCmdHint::Supported(words) => {
                let refs: Vec<&str> = words.iter().map(String::as_str).collect();
                let report = justless_views::cloud_views::format(&refs, text, budget)?;
                let normalized = normalize_proxy_refs(&report);
                return (!normalized.is_empty()
                    && normalized.len() <= budget
                    && normalized.len() < text.len())
                .then_some(normalized);
            }
            CloudCmdHint::ExplicitMachineMode => return None,
            CloudCmdHint::Unknown => {}
        }
    }

    let first_trimmed = text.lines().map(str::trim).find(|l| !l.is_empty())?;
    if first_trimmed == "---" || first_trimmed.starts_with("--- ") {
        return None;
    }

    for words in detect_cloud_view_candidates(text) {
        if let Some(report) = justless_views::cloud_views::format(words, text, budget) {
            let normalized = normalize_proxy_refs(&report);
            if !normalized.is_empty() && normalized.len() <= budget && normalized.len() < text.len()
            {
                return Some(normalized);
            }
        }
    }

    None
}

/// Attempts to compact `docker compose ps`, `podman compose ps`,
/// `docker-compose ps`, and `podman-compose ps` outputs by delegating directly
/// to `justless_views::cli_views` (`ViewKind::ComposePs`) and rewriting
/// `[stdout:A-B]` pointers to proxy-native `[LA-LB]` spans.
///
/// Strictly fail-closed: rejects JSON/YAML machine payloads, `--format`,
/// `-q`/`--quiet`, `-aq`, `--services`, `--json`, out-of-workspace `-f` paths,
/// Kubernetes tables, prose, and source code.
pub(super) fn compact_compose_ps(
    text: &str,
    budget: usize,
    cmd_hint: Option<&str>,
) -> Option<String> {
    if !eligible_input(text, budget) || looks_like_machine_lint_payload(text) {
        return None;
    }
    let first_trimmed = text.lines().map(str::trim).find(|l| !l.is_empty())?;
    if first_trimmed == "---" || first_trimmed.starts_with("--- ") {
        return None;
    }

    if let Some(cmd) = cmd_hint {
        match classify_compose_ps_cmd_hint(cmd) {
            ComposePsCmdHint::Supported(words) => {
                let refs: Vec<&str> = words.iter().map(String::as_str).collect();
                let report = justless_views::cli_views::format(&refs, text, budget)?;
                let normalized = normalize_proxy_refs(&report);
                return (!normalized.is_empty()
                    && normalized.len() <= budget
                    && normalized.len() < text.len())
                .then_some(normalized);
            }
            ComposePsCmdHint::ExplicitMachineMode => return None,
            ComposePsCmdHint::Unknown => {}
        }
    }

    if let Some(words) = detect_compose_ps_candidate(text)
        && let Some(report) = justless_views::cli_views::format(words, text, budget)
    {
        let normalized = normalize_proxy_refs(&report);
        if !normalized.is_empty() && normalized.len() <= budget && normalized.len() < text.len() {
            return Some(normalized);
        }
    }

    None
}

/// Attempts to compact `kubectl events` and `oc events` outputs by delegating
/// directly to `justless_views::cli_views` (`ViewKind::KubeEvents`) and
/// rewriting `[stdout:A-B]` / `[stdout:N]` pointers to proxy-native `[LA-LB]`
/// / `[LN]` spans.
///
/// Every non-`Normal` row (warnings, unknown types, unparsed rows) is pinned
/// verbatim with `[LN]`, while `Normal` rows fold by reason with `[LA-LB]`.
/// Strictly fail-closed: rejects JSON/YAML machine payloads, `-o`/`--output`,
/// `-w`/`--watch`/`--watch-only`, `--raw`, `--json`, `--yaml`, `--no-headers`,
/// `-h`/`--help`, prose, and non-events tables.
pub(super) fn compact_kube_events(
    text: &str,
    budget: usize,
    cmd_hint: Option<&str>,
) -> Option<String> {
    if !eligible_input(text, budget) || looks_like_machine_lint_payload(text) {
        return None;
    }
    let first_trimmed = text.lines().map(str::trim).find(|l| !l.is_empty())?;
    if first_trimmed == "---" || first_trimmed.starts_with("--- ") {
        return None;
    }

    if let Some(cmd) = cmd_hint {
        match classify_kube_events_cmd_hint(cmd) {
            KubeEventsCmdHint::Supported(words) => {
                let refs: Vec<&str> = words.iter().map(String::as_str).collect();
                let report = justless_views::cli_views::format(&refs, text, budget)?;
                let normalized = normalize_proxy_refs(&report);
                return (!normalized.is_empty()
                    && normalized.len() <= budget
                    && normalized.len() < text.len())
                .then_some(normalized);
            }
            KubeEventsCmdHint::ExplicitMachineMode => return None,
            KubeEventsCmdHint::Unknown => {}
        }
    }

    if let Some(words) = detect_kube_events_candidate(text)
        && let Some(report) = justless_views::cli_views::format(words, text, budget)
    {
        let normalized = normalize_proxy_refs(&report);
        if !normalized.is_empty() && normalized.len() <= budget && normalized.len() < text.len() {
            return Some(normalized);
        }
    }

    None
}

/// Attempts to compact `gh pr list`, `gh issue list`, and `gh run list` (plus
/// `ls` aliases and `glab` list views when paired via `cmd_hint`) by delegating
/// directly to `justless_views::cli_views` (`ViewKind::ForgeList`) and
/// rewriting `[stdout:A-B]` / `[stdout:N]` pointers to proxy-native `[LA-LB]`
/// / `[LN]` spans.
///
/// Strictly fail-closed: rejects JSON/YAML machine payloads and explicit
/// machine/template/browser flags (`--json`, `-q`/`--jq`, `-t`/`--template`,
/// `-w`/`--web`, `-h`/`--help`) via the shared `known::is_gh_list_display_args`
/// gate.
pub(super) fn compact_gh_list(text: &str, budget: usize, cmd_hint: Option<&str>) -> Option<String> {
    if !eligible_input(text, budget) || looks_like_machine_lint_payload(text) {
        return None;
    }
    let first_trimmed = text.lines().map(str::trim).find(|l| !l.is_empty())?;
    if first_trimmed == "---" || first_trimmed.starts_with("--- ") {
        return None;
    }

    if let Some(cmd) = cmd_hint {
        match classify_gh_list_cmd_hint(cmd) {
            GhListCmdHint::Supported(words) => {
                let refs: Vec<&str> = words.iter().map(String::as_str).collect();
                let report = justless_views::cli_views::format(&refs, text, budget)?;
                let normalized = normalize_proxy_refs(&report);
                return (!normalized.is_empty()
                    && normalized.len() <= budget
                    && normalized.len() < text.len())
                .then_some(normalized);
            }
            GhListCmdHint::ExplicitMachineMode => return None,
            GhListCmdHint::Unknown => {}
        }
    }

    if let Some(words) = detect_gh_list_candidate(text)
        && let Some(report) = justless_views::cli_views::format(words, text, budget)
    {
        let normalized = normalize_proxy_refs(&report);
        if !normalized.is_empty() && normalized.len() <= budget && normalized.len() < text.len() {
            return Some(normalized);
        }
    }

    None
}

/// Returns `true` when `cmd_hint` explicitly invokes a cloud, compose-ps,
/// `kubectl events`, `gh` list, `cargo deny` / `cargo-deny`, or security-audit
/// command in a machine-formatted, mutating, debug, quiet, watch, headerless,
/// or secret-bearing mode (such as `pip-audit -fjson`, `pip-audit --fix`,
/// `bundle-audit check -Fjson`, `bundle-audit check -lu`, `bundle-audit update`,
/// `cargo audit --json`, `cargo audit fix`, `cargo audit fetch`,
/// `cargo audit -f Cargo.lock`, `cargo deny check --format json`,
/// `cargo-deny check -f json`, `kubectl events -o json`, `kubectl events -w`,
/// `kubectl events --no-headers`, `gh pr list --json number`,
/// `gh run list -q .[].id`, `gh issue list --template {{.}}`, `gh run list -w`,
/// `helm history web -ojson`, `helm status web --debug`,
/// `docker compose ps --format json`, `docker compose ps -q`,
/// `gcloud run services list --format json`, `az webapp list -ojson`,
/// `aws sts ...`, `gcloud secrets ...`, `az keyvault ...`,
/// `kubectl get secret ...`) so proxy live compaction fails closed and passes
/// the output through completely untouched.
/// Whether `path` names a credential, dotenv, kubeconfig, Justless state,
/// `*secret*.json`, or Terraform variable/state file (`.env`, `.env.*`,
/// `.env-*`, `.env_*`, `*.env`, `.tfvars`, `*.tfvars`, `*.tfvars.*`,
/// `terraform.tfstate*`, `*.tfstate`, `*.tfstate.*`, `*secret*.json`,
/// `kubeconfig*`, `.justless/`, `.ssh/`, `.aws/`, `.kube/`, `.docker/`,
/// `.gnupg/`, `.git/`, `*.pem`, `*.key`, `.npmrc`, `.netrc`, etc.) that must
/// NEVER be outlined, compacted, or value-cached in `StickyCache` (parity with
/// `integrations/opencode.js`).
pub(super) fn is_secret_path(path: &str) -> bool {
    let trimmed = path.trim();
    let cleaned = if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("file://") {
        &trimmed[7..]
    } else {
        trimmed
    };
    if justless_core::text::secret_path(Path::new(cleaned)) {
        return true;
    }
    let parts: Vec<String> = cleaned
        .split(['/', '\\'])
        .filter(|seg| !seg.is_empty() && *seg != ".")
        .map(str::to_ascii_lowercase)
        .collect();
    let Some(name) = parts.last() else {
        return false;
    };
    parts
        .iter()
        .any(|part| part == "terraform.tfstate.d" || part == ".justless")
        || name == ".tfvars"
        || name.ends_with(".tfvars")
        || name.contains(".tfvars.")
        || name == "terraform.tfstate"
        || name.starts_with("terraform.tfstate.")
        || name.ends_with(".tfstate")
        || name.contains(".tfstate.")
        || (name.ends_with(".json") && name.contains("secret"))
        || name == "kubeconfig"
        || name.starts_with("kubeconfig.")
        || name.starts_with("kubeconfig-")
        || name.starts_with("kubeconfig_")
        || name.ends_with(".kubeconfig")
        || name.ends_with("-kubeconfig")
        || name.ends_with("_kubeconfig")
}

fn word_references_secret_path(word: &str) -> bool {
    let clean = word.trim_matches(|c: char| {
        matches!(
            c,
            '\'' | '"' | '`' | ',' | ';' | '(' | ')' | '{' | '}' | '[' | ']'
        )
    });
    if !clean.is_empty() && is_secret_path(clean) {
        return true;
    }
    if let Some((_, rhs)) = clean.split_once('=') {
        let rhs = rhs.trim_matches(|c: char| matches!(c, '\'' | '"' | '`' | ',' | ';'));
        if !rhs.is_empty() && is_secret_path(rhs) {
            return true;
        }
    }
    false
}

fn cmd_hint_references_secret_path_depth(cmd: &str, depth: usize) -> bool {
    if depth > 2 || cmd.trim().is_empty() {
        return false;
    }
    for part in cmd.split(|c: char| {
        c.is_whitespace() || matches!(c, '|' | '&' | ';' | '<' | '>' | '(' | ')' | '`')
    }) {
        if word_references_secret_path(part) {
            return true;
        }
    }
    if let Some(tokens) = shlex::split(cmd) {
        for tok in &tokens {
            if word_references_secret_path(tok) {
                return true;
            }
            if depth < 2
                && tok.contains(|c: char| {
                    c.is_whitespace() || matches!(c, '|' | '&' | ';' | '<' | '>' | '(' | ')' | '`')
                })
                && cmd_hint_references_secret_path_depth(tok, depth + 1)
            {
                return true;
            }
        }
    }
    false
}

pub(super) fn cmd_hint_rejects_live_compaction(cmd: &str) -> bool {
    cmd_hint_references_secret_path_depth(cmd, 0)
        || matches!(
            classify_security_audit_cmd_hint(cmd),
            AuditCmdHint::ExplicitMachineMode
        )
        || matches!(
            classify_compose_ps_cmd_hint(cmd),
            ComposePsCmdHint::ExplicitMachineMode
        )
        || matches!(
            classify_kube_events_cmd_hint(cmd),
            KubeEventsCmdHint::ExplicitMachineMode
        )
        || matches!(
            classify_gh_list_cmd_hint(cmd),
            GhListCmdHint::ExplicitMachineMode
        )
        || is_rejected_cargo_deny_cmd_hint(cmd)
        || is_strictly_rejected_cloud_cmd_hint(cmd)
}

/// Attempts to compact recognized security audit outputs (`pip-audit`,
/// `bundle-audit` / `bundle audit`, `npm audit`, `pnpm audit`, `yarn audit`,
/// `cargo audit`) by delegating directly to `justless_views::cli_views` and
/// rewriting `[stdout:A-B]` pointers to proxy-native `[LA-LB]` spans.
///
/// Strictly fail-closed: rejects JSON/XML/YAML machine payloads, explicit
/// machine/mutating flags (`--json`, `-f json`, `-F json`, `--fix`, `fix`,
/// `--parseable`, `-o`, `update`, `stats`), ordinary prose, source code,
/// `kubectl describe`, and generic tables.
pub(super) fn compact_security_audit(
    text: &str,
    budget: usize,
    cmd_hint: Option<&str>,
) -> Option<String> {
    if !eligible_input(text, budget) || looks_like_machine_lint_payload(text) {
        return None;
    }
    let first_trimmed = text.lines().map(str::trim).find(|l| !l.is_empty())?;
    if first_trimmed == "---" || first_trimmed.starts_with("--- ") {
        return None;
    }

    if let Some(cmd) = cmd_hint {
        match classify_security_audit_cmd_hint(cmd) {
            AuditCmdHint::Supported(words) => {
                let refs: Vec<&str> = words.iter().map(String::as_str).collect();
                let report = justless_views::cli_views::format(&refs, text, budget)?;
                let normalized = normalize_proxy_refs(&report);
                return (!normalized.is_empty()
                    && normalized.len() <= budget
                    && normalized.len() < text.len())
                .then_some(normalized);
            }
            AuditCmdHint::ExplicitMachineMode => return None,
            AuditCmdHint::Unknown => {}
        }
    }

    for words in detect_security_audit_candidates(text) {
        if let Some(report) = justless_views::cli_views::format(words, text, budget) {
            let normalized = normalize_proxy_refs(&report);
            if !normalized.is_empty() && normalized.len() <= budget && normalized.len() < text.len()
            {
                return Some(normalized);
            }
        }
    }

    None
}

/// Attempts to compact recognized test-runner outputs (`cargo test`, `cargo nextest`,
/// `pytest`, `unittest`, `go test`, `jest`, `vitest`, `bun test`, `node --test`,
/// `playwright`, `dotnet test`, `mvn test`, `gradle test`, `swift test`, `ctest`,
/// `mix test`, `deno test`, `dart test`) with failures first and exact `[LA-LB]`
/// recall line pointers.
///
/// Strictly fail-closed: returns `None` on non-test text, contradictions between
/// declared failure counts and parsed failures, or if output cannot fit `budget`.
pub(super) fn compact_tests(text: &str, budget: usize) -> Option<String> {
    if !eligible_input(text, budget) {
        return None;
    }

    let sig = scan_test_signals(text);
    if sig.non_empty < 6 {
        return None;
    }

    // 1. Cargo nextest
    if sig.nextest_summary
        && sig.nextest_status_lines >= 4
        && let Some(out) = run_cargo_nextest(text, &sig, budget)
    {
        return Some(out);
    }

    // 2. Cargo test (`running N tests` + `test result: ok.|FAILED.`)
    if sig.cargo_running_tests >= 1
        && sig.cargo_test_results >= 1
        && (sig.cargo_test_lines >= 6 || sig.cargo_declared_total >= 8)
        && let Some(out) = run_cargo_test(text, &sig, budget)
    {
        return Some(out);
    }

    // 3. JS / TS / Playwright runners (`jest`, `vitest`, `bun`, `node --test`, `playwright`)
    if sig.js_candidate()
        && let Some(out) = run_js_tests(text, budget)
    {
        return Some(out);
    }

    // 4. Polyglot test runners (`pytest`, `go test`, `unittest`, `dotnet`, `maven`,
    //    `gradle`, `swift`, `ctest`, `mix`, `deno`, `dart`)
    if let Some(runner) = sig.polyglot_runner()
        && let Some(out) = run_polyglot_tests(runner, text, budget)
    {
        return Some(out);
    }

    None
}

/// Attempts to compact compiler and linter diagnostics (`rustc`/`cargo clippy`,
/// `tsc`, `eslint`, `ruff`, `mypy`, `flake8`, `pylint`, `golangci-lint`, `pyright`,
/// `biome`, `oxlint`, `stylelint`, `yamllint`, `shellcheck`, `hadolint`, `phpstan`,
/// `sqlfluff`, `rubocop`, `clang-tidy`, `cppcheck`, `maven`, `kotlin`, `msbuild`,
/// `dart analyze`, `credo`, `markdownlint`, `tflint`, `bandit`, `semgrep`,
/// `helm lint`, `cargo deny`, `trivy`, `checkov`, `detekt`, `gitleaks`) grouped
/// by rule with errors first.
///
/// Strictly fail-closed: rejects plain grep output (`path:line: arbitrary code`),
/// JSON/SARIF/XML machine reports, prose/logs quoting isolated warnings, or
/// outputs where explicit errors failed to parse cleanly.
/// Command-hint-aware wrapper around [`compact_lint`] that fails closed on
/// explicit machine/mutating `cargo deny` / `cargo-deny` invocations
/// (`--format json`, `-f json`, `--json`, `-g`, `fetch`, `init`, etc.).
pub(super) fn compact_lint_with_hint(
    text: &str,
    budget: usize,
    workspace_root: &Path,
    cmd_hint: Option<&str>,
) -> Option<String> {
    if cmd_hint.is_some_and(is_rejected_cargo_deny_cmd_hint) {
        return None;
    }
    compact_lint(text, budget, workspace_root)
}

pub(super) fn compact_lint(text: &str, budget: usize, workspace_root: &Path) -> Option<String> {
    if !eligible_input(text, budget) || looks_like_machine_lint_payload(text) {
        return None;
    }

    let sig = scan_lint_signals(text);
    if !sig.is_confident_lint() {
        return None;
    }

    let mut lint = match sig.detected_tool() {
        Some(tool) => Lint::for_tool(workspace_root, tool),
        None => Lint::new(workspace_root),
    };
    for (idx, line) in text.lines().enumerate() {
        lint.observe(line, idx + 1, Stream::Stdout);
    }
    let (report, summary) = lint.finish("lint", budget, None)?;
    if summary.items.is_empty() {
        return None;
    }

    // Secret-safety guard: never emit an unrecognized `other line(s)` tail on
    // Gitleaks or Trivy secret scans where stray lines could carry secret text.
    if (sig.is_gitleaks || sig.has_trivy_secrets) && report.contains(" other line(s) [") {
        return None;
    }

    let summary_error_groups = summary
        .outcomes
        .iter()
        .filter(|o| o.starts_with("error "))
        .count();
    let report_error_groups = report
        .lines()
        .filter(|l| l.starts_with("error ") && l.contains(" ×"))
        .count();

    // Never silently drop or hide explicit compiler/lint errors.
    if sig.saw_explicit_error && (summary_error_groups == 0 || report_error_groups == 0) {
        return None;
    }
    if sig.saw_explicit_error && report.contains(", 0 error(s),") {
        return None;
    }

    let normalized = normalize_proxy_refs(&report);
    (!normalized.is_empty() && normalized.len() <= budget && normalized.len() < text.len())
        .then_some(normalized)
}

fn looks_like_machine_lint_payload(text: &str) -> bool {
    let trimmed = text.trim_start();
    if trimmed.starts_with('{') || trimmed.starts_with("<?xml") {
        return true;
    }
    if let Some(after_bracket) = trimmed.strip_prefix('[') {
        let next = after_bracket.trim_start();
        if next.starts_with('{')
            || next.starts_with('"')
            || next.starts_with('[')
            || next.starts_with(']')
        {
            return true;
        }
    }
    false
}

/// Attempts to compact grep / ripgrep / `git grep` / `Grep` tool search outputs
/// (`path:line[:col]:content`, `path:content`, or heading-grouped `rg --heading`)
/// grouped by file with exact `[LA-LB]` recall line pointers.
///
/// Strictly fail-closed: requires `>= 12` matching lines and `>= 75%` density of
/// valid file paths (rejecting timestamps, URLs, JSON/YAML keys, prose, and logs).
pub(super) fn compact_search(text: &str, budget: usize, workspace_root: &Path) -> Option<String> {
    if !eligible_input(text, budget) {
        return None;
    }

    if let Some(layout) = detect_search_layout(text) {
        match layout {
            SearchLayout::Flat {
                numbered,
                has_col,
                sample_paths,
            } => {
                // Fast path: when paths resolve to real files under `workspace_root`,
                // delegate directly to `justless_reports::search::Search`.
                if probe_paths_exist(workspace_root, &sample_paths) {
                    let words: &[&str] = match (numbered, has_col) {
                        (true, true) => &["rg", "-n", "--column"],
                        (true, false) => &["rg", "-n"],
                        (false, _) => &["rg", "-N"],
                    };
                    let mut search = Search::new(workspace_root, words);
                    for (idx, line) in text.lines().enumerate() {
                        search.observe(line, idx + 1);
                    }
                    if let Some((report, _)) = search.finish("search", budget, None, true) {
                        let normalized = normalize_proxy_refs(&report);
                        if !normalized.is_empty()
                            && normalized.len() <= budget
                            && normalized.len() < text.len()
                        {
                            return Some(normalized);
                        }
                    }
                }
                // Subdir `cd`, container/remote repo, or synthetic paths: use the
                // matching zero-FS file-grouped search renderer.
                return compact_flat_search_groups(text, numbered, has_col, budget);
            }
            SearchLayout::Heading => {
                return compact_heading_search_groups(text, budget);
            }
        }
    }

    None
}

/// Attempts to compact dependency tree and dependency graph outputs (`cargo tree`,
/// `npm ls`, `pnpm list`, `yarn list`, `pipdeptree`, `uv tree`, `poetry show --tree`,
/// `composer show --tree`, `mix deps.tree`, `swift package show-dependencies`,
/// `dotnet list package`, `go mod graph`, `mvn dependency:tree`,
/// `gradle dependencies`, `dart pub deps`, `flutter pub deps`) via
/// `justless_views::deptree`, rewriting `[stdout:A-B]` pointers to proxy-native
/// `[LA-LB]` spans.
///
/// Uses `cmd_hint` (when paired from the invoking tool call) first so flags like
/// `cargo tree -i` / `cargo tree -d` / `pipdeptree -r` / `uv tree --invert`
/// render in their exact mode and explicit machine-mode flags (`--json`,
/// `--parseable`, `--long`, `--prefix none`, etc.) fail closed. When no direct
/// command hint is present, falls back to strict fail-closed content
/// classification so ordinary prose, source code, and filesystem `tree` listings
/// always return `None`.
pub(super) fn compact_deptree(text: &str, budget: usize, cmd_hint: Option<&str>) -> Option<String> {
    if !eligible_input(text, budget) {
        return None;
    }

    if let Some(cmd) = cmd_hint {
        match classify_deptree_cmd_hint(cmd) {
            DeptreeCmdHint::Supported(words) => {
                let refs: Vec<&str> = words.iter().map(String::as_str).collect();
                let report = justless_views::deptree::format_words(&refs, text, budget)?;
                let normalized = normalize_proxy_refs(&report);
                return (!normalized.is_empty()
                    && normalized.len() <= budget
                    && normalized.len() < text.len())
                .then_some(normalized);
            }
            DeptreeCmdHint::ExplicitMachineMode => return None,
            DeptreeCmdHint::Unknown => {}
        }
    }

    let candidates = detect_deptree_candidates(text);
    for (tool, args) in candidates {
        let owned_args: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        if let Some(report) = justless_views::deptree::format(tool, &owned_args, text, budget) {
            let normalized = normalize_proxy_refs(&report);
            if !normalized.is_empty() && normalized.len() <= budget && normalized.len() < text.len()
            {
                return Some(normalized);
            }
        }
    }

    None
}

/// Attempts to compact file/directory listings (`find`, `fd`, `Glob`, `git ls-files`,
/// `rg --files`, `ls -l`/`ls -la`/`ls -laR`, and `tree`) grouped by directory via
/// `justless_reports::listing::Listing`.
///
/// Strictly fail-closed: requires `>= 12` `ls -l` rows (`>= 85%`), `>= 15` `tree`
/// lines (`>= 90%`), or `>= 20` clean unique file paths (`>= 85%`) with zero prose,
/// timestamps, URLs, or key-value syntax.
pub(super) fn compact_listing(text: &str, budget: usize) -> Option<String> {
    if !eligible_input(text, budget) {
        return None;
    }

    let kind = detect_listing_kind(text)?;
    let words: &[&str] = match kind {
        ListingKind::LsSingle => &["ls", "-la"],
        ListingKind::LsRecursive => &["ls", "-laR"],
        ListingKind::Tree => &["tree"],
        ListingKind::Paths => &["find"],
    };

    let mut listing = Listing::new(words);
    for (idx, line) in text.lines().enumerate() {
        listing.observe(line, idx + 1);
    }
    let (report, _) = listing.finish("listing", budget, None, true)?;
    let normalized = normalize_proxy_refs(&report);
    (!normalized.is_empty() && normalized.len() <= budget && normalized.len() < text.len())
        .then_some(normalized)
}

// ---------------------------------------------------------------------------
// Shared eligibility & proxy line-reference normalization

fn eligible_input(text: &str, budget: usize) -> bool {
    if text.is_empty() || text.len() > MAX_TOOL_VIEW_BYTES || budget < 128 || text.contains('\0') {
        return false;
    }
    let trimmed = text.trim_start();
    if trimmed.starts_with("[justless ") {
        return false;
    }
    !text
        .trim_end()
        .rsplit('\n')
        .next()
        .is_some_and(|last| last.starts_with("[justless recall ") && last.ends_with(']'))
}

/// Rewrites `[stdout:A-B]` / `[stdout:A]` (and `[stderr:...]`), as well as
/// `logview`'s `[×N, first stdout:A, last stdout:B]` repeat tags, into
/// proxy-native `[LA-LB]` / `[LA]` spans matching `justless recall <id> --from A --to B`,
/// and removes redundant leading `stdout: ` / `stderr: ` stream labels on summary notes.
pub(super) fn normalize_proxy_refs(report: &str) -> String {
    let mut out = String::with_capacity(report.len());
    for raw_line in report.split_inclusive('\n') {
        let line = raw_line
            .strip_prefix("stdout: ")
            .or_else(|| raw_line.strip_prefix("stderr: "))
            .unwrap_or(raw_line);
        rewrite_stream_tags(line, &mut out);
    }
    out
}

fn rewrite_stream_tags(line: &str, out: &mut String) {
    let bytes = line.as_bytes();
    let mut cursor = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'[' {
            if let Some(tag_prefix) = line[i..]
                .strip_prefix("[stdout:")
                .or_else(|| line[i..].strip_prefix("[stderr:"))
            {
                let rest_start = i + 8; // len("[stdout:") == len("[stderr:") == 8
                if let Some(close_rel) = tag_prefix.find(']') {
                    let inner = &tag_prefix[..close_rel];
                    let mut rewritten = String::new();
                    if rewrite_stream_tag_inner(inner, &mut rewritten) {
                        out.push_str(&line[cursor..i]);
                        out.push('[');
                        out.push_str(&rewritten);
                        out.push(']');
                        i = rest_start + close_rel + 1;
                        cursor = i;
                        continue;
                    }
                }
            } else if line[i..].starts_with("[×") {
                let mut rewritten = String::new();
                if let Some(consumed) = try_rewrite_repeat_tag(&line[i..], &mut rewritten) {
                    out.push_str(&line[cursor..i]);
                    out.push_str(&rewritten);
                    i += consumed;
                    cursor = i;
                    continue;
                }
            }
        }
        i += 1;
    }
    out.push_str(&line[cursor..]);
}

fn write_l_ref(out: &mut String, a: usize, b: usize) {
    if a == b {
        let _ = write!(out, "L{a}");
    } else {
        let _ = write!(out, "L{a}-L{b}");
    }
}

/// Parses comma-separated line numbers/ranges and `"…"` / `"..."` markers
/// inside `[stdout:...]` / `[stderr:...]` (e.g. `12`, `12-34`, `12, 34`,
/// `12, 34, …, 99`) and writes the proxy-native `L`-prefixed list into `out`.
fn rewrite_stream_tag_inner(inner: &str, out: &mut String) -> bool {
    let mut saw_line = false;
    for (idx, raw_part) in inner.split(',').enumerate() {
        let part = raw_part.trim();
        if part.is_empty() {
            return false;
        }
        if idx > 0 {
            out.push_str(", ");
        }
        if part == "…" || part == "..." {
            out.push_str(part);
        } else if let Some((a, b)) = parse_line_range(part) {
            write_l_ref(out, a, b);
            saw_line = true;
        } else {
            return false;
        }
    }
    saw_line
}

fn parse_bare_stream_ref(s: &str) -> Option<(usize, usize, usize)> {
    let after_stream = s
        .strip_prefix("stdout:")
        .or_else(|| s.strip_prefix("stderr:"))?;
    let range_len = after_stream
        .bytes()
        .take_while(|b| b.is_ascii_digit() || *b == b'-')
        .count();
    if range_len == 0 {
        return None;
    }
    let (a, b) = parse_line_range(&after_stream[..range_len])?;
    Some((a, b, 7 + range_len)) // len("stdout:") == len("stderr:") == 7
}

fn try_rewrite_repeat_tag(s: &str, out: &mut String) -> Option<usize> {
    let rest = s.strip_prefix("[×")?;
    let digits_len = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits_len == 0 || digits_len > 8 {
        return None;
    }
    let count = &rest[..digits_len];
    let after_first_label = rest[digits_len..].strip_prefix(", first ")?;
    let (a1, b1, first_len) = parse_bare_stream_ref(after_first_label)?;
    let after_last_label = after_first_label[first_len..].strip_prefix(", last ")?;
    let (a2, b2, last_len) = parse_bare_stream_ref(after_last_label)?;
    let tail = &after_last_label[last_len..];
    if !tail.starts_with(']') {
        return None;
    }
    let consumed = s.len() - tail.len() + 1;
    let _ = write!(out, "[×{count}, first ");
    write_l_ref(out, a1, b1);
    out.push_str(", last ");
    write_l_ref(out, a2, b2);
    out.push(']');
    Some(consumed)
}

fn parse_line_range(inner: &str) -> Option<(usize, usize)> {
    if let Some((a, b)) = inner.split_once('-') {
        let start = parse_positive_line_num(a)?;
        let end = parse_positive_line_num(b)?;
        Some((start, end))
    } else {
        let n = parse_positive_line_num(inner)?;
        Some((n, n))
    }
}

fn parse_positive_line_num(s: &str) -> Option<usize> {
    if s.is_empty() || s.len() > 8 || s.starts_with('0') || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n: usize = s.parse().ok()?;
    (1..=10_000_000).contains(&n).then_some(n)
}

// ---------------------------------------------------------------------------
// 1. Test-runner classification & execution

#[derive(Default)]
struct TestSignals {
    non_empty: usize,
    // Cargo test
    cargo_running_tests: usize,
    cargo_test_results: usize,
    cargo_failed_results: usize,
    cargo_declared_failed: usize,
    cargo_declared_total: usize,
    cargo_test_lines: usize,
    cargo_failed_names: Vec<String>,
    cargo_has_binary_header: bool,
    cargo_recognized_lines: usize,
    // Cargo nextest
    nextest_summary: bool,
    nextest_summary_failed: bool,
    nextest_status_lines: usize,
    // JS / TS / Playwright
    jest_suites: bool,
    jest_tests: bool,
    vitest_files: bool,
    bun_pass: bool,
    bun_ran: bool,
    node_tests: bool,
    playwright_running: bool,
    playwright_total: bool,
    // Pytest
    pytest_session: bool,
    pytest_collected: bool,
    pytest_summary: bool,
    pytest_result_lines: usize,
    // Go test
    go_run_pass_fail: usize,
    go_pkg_summary: usize,
    go_bare_pass_fail: usize,
    // Other polyglot runners
    unittest_ran: bool,
    unittest_outcome: bool,
    dotnet_marker: bool,
    maven_tests: bool,
    maven_build: bool,
    gradle_task: bool,
    gradle_build: bool,
    swift_suite: bool,
    swift_executed: bool,
    ctest_summary: bool,
    mix_finished: bool,
    mix_tests: bool,
    deno_summary: bool,
    dart_lines: usize,
    dart_done: bool,
    bazel_executed: bool,
    bazel_target_lines: usize,
    bazel_info: bool,
    minitest_runs: bool,
    minitest_context: bool,
    zig_test_lines: usize,
    zig_summary: bool,
    zig_build_summary: bool,
    mocha_passing: bool,
    mocha_checks: usize,
    mocha_fail_or_pending: bool,
}

impl TestSignals {
    fn js_candidate(&self) -> bool {
        (self.jest_suites && self.jest_tests)
            || self.vitest_files
            || (self.bun_pass && self.bun_ran)
            || self.node_tests
            || (self.playwright_running && self.playwright_total)
    }

    fn polyglot_runner(&self) -> Option<PolyglotRunner> {
        if self.pytest_summary
            && (self.pytest_session || self.pytest_collected || self.pytest_result_lines >= 4)
        {
            return Some(PolyglotRunner::Pytest);
        }
        if (self.go_run_pass_fail >= 4 && (self.go_pkg_summary >= 1 || self.go_bare_pass_fail >= 1))
            || self.go_pkg_summary >= 8
        {
            return Some(PolyglotRunner::GoTest);
        }
        if self.unittest_ran && self.unittest_outcome {
            return Some(PolyglotRunner::Unittest);
        }
        if self.dotnet_marker {
            return Some(PolyglotRunner::Dotnet);
        }
        if self.maven_tests && self.maven_build {
            return Some(PolyglotRunner::Maven);
        }
        if self.gradle_task && self.gradle_build {
            return Some(PolyglotRunner::Gradle);
        }
        if self.swift_suite && self.swift_executed {
            return Some(PolyglotRunner::Swift);
        }
        if self.ctest_summary {
            return Some(PolyglotRunner::Ctest);
        }
        if self.mix_finished && self.mix_tests {
            return Some(PolyglotRunner::Mix);
        }
        if self.deno_summary {
            return Some(PolyglotRunner::Deno);
        }
        if self.dart_lines >= 4 && self.dart_done {
            return Some(PolyglotRunner::DartTest);
        }
        if self.bazel_executed && (self.bazel_target_lines >= 2 || self.bazel_info) {
            return Some(PolyglotRunner::Bazel);
        }
        if self.minitest_runs && self.minitest_context {
            return Some(PolyglotRunner::Minitest);
        }
        if (self.zig_test_lines >= 3 && self.zig_summary) || self.zig_build_summary {
            return Some(PolyglotRunner::Zig);
        }
        if self.mocha_passing && (self.mocha_checks >= 3 || self.mocha_fail_or_pending) {
            return Some(PolyglotRunner::Mocha);
        }
        None
    }
}

fn scan_test_signals(text: &str) -> TestSignals {
    let mut sig = TestSignals::default();
    let mut in_cargo_failure_section = false;

    for raw in text.lines() {
        let clean = strip_ansi_cow(raw.trim_end_matches('\r'));
        let line = clean.as_ref();
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        sig.non_empty += 1;

        // Cargo test & nextest
        if CARGO_RUNNING_RE.is_match(line) {
            sig.cargo_running_tests += 1;
            sig.cargo_recognized_lines += 1;
            in_cargo_failure_section = false;
        } else if let Some(rest) = line.strip_prefix("test result:")
            && rest.contains("passed;")
            && rest.contains("failed;")
        {
            sig.cargo_test_results += 1;
            sig.cargo_recognized_lines += 1;
            in_cargo_failure_section = false;
            if rest.trim_start().starts_with("FAILED.") {
                sig.cargo_failed_results += 1;
            }
            let passed = count_before_word(rest, "passed").unwrap_or(0);
            let failed = count_before_word(rest, "failed").unwrap_or(0);
            let ignored = count_before_word(rest, "ignored").unwrap_or(0);
            sig.cargo_declared_failed += failed;
            sig.cargo_declared_total += passed + failed + ignored;
        } else if line.starts_with("test ") && line.contains(" ... ") {
            sig.cargo_test_lines += 1;
            sig.cargo_recognized_lines += 1;
            if let Some(name) = line
                .strip_prefix("test ")
                .and_then(|s| s.strip_suffix(" ... FAILED"))
                && sig.cargo_failed_names.len() < 128
            {
                sig.cargo_failed_names.push(name.to_owned());
            }
        } else if line == "failures:" || line == "successes:" {
            in_cargo_failure_section = true;
            sig.cargo_recognized_lines += 1;
        } else if in_cargo_failure_section {
            sig.cargo_recognized_lines += 1;
        } else if line.trim_start().starts_with("Running ")
            || line.trim_start().starts_with("Doc-tests ")
        {
            sig.cargo_has_binary_header = true;
            sig.cargo_recognized_lines += 1;
        } else if justless_reports::lint::CARGO_STATUS.is_match(line)
            || line.starts_with("error: test failed")
        {
            sig.cargo_recognized_lines += 1;
        }

        if trimmed.starts_with("Summary [")
            && (trimmed.contains(" tests run:") || trimmed.contains(" test run:"))
        {
            sig.nextest_summary = true;
            if NONZERO_FAILED_RE.is_match(trimmed)
                || trimmed.contains("timed out")
                || trimmed.contains("leaked")
            {
                sig.nextest_summary_failed = true;
            }
        } else if cargo_tests::nextest_status(trimmed).is_some() {
            sig.nextest_status_lines += 1;
        }

        // JS / TS / Playwright
        if trimmed.starts_with("Test Suites:") {
            sig.jest_suites = true;
        } else if trimmed.starts_with("Tests:") && trimmed.contains("total") {
            sig.jest_tests = true;
        } else if trimmed.starts_with("Test Files ")
            && (trimmed.contains("passed") || trimmed.contains("failed"))
        {
            sig.vitest_files = true;
        } else if BUN_PASS_LINE_RE.is_match(trimmed) {
            sig.bun_pass = true;
        } else if BUN_RAN_RE.is_match(trimmed) {
            sig.bun_ran = true;
        } else if trimmed.starts_with("ℹ tests ") || trimmed.starts_with("# tests ") {
            sig.node_tests = true;
        } else if PLAYWRIGHT_RUNNING_RE.is_match(trimmed) {
            sig.playwright_running = true;
        } else if PLAYWRIGHT_TOTAL_RE.is_match(trimmed) {
            sig.playwright_total = true;
        }

        // Pytest
        if trimmed.starts_with("===") && trimmed.contains("test session starts") {
            sig.pytest_session = true;
        } else if trimmed.starts_with("collected ") && trimmed.contains(" item") {
            sig.pytest_collected = true;
        } else if PYTEST_SUMMARY_RE.is_match(trimmed) {
            sig.pytest_summary = true;
        } else if trimmed.contains("::test_")
            && (trimmed.contains(" PASSED")
                || trimmed.contains(" FAILED")
                || trimmed.contains(" ERROR")
                || trimmed.contains(" SKIPPED"))
            || trimmed.starts_with("FAILED ")
        {
            sig.pytest_result_lines += 1;
        }

        // Go test
        if trimmed.starts_with("=== RUN ")
            || trimmed.starts_with("--- PASS: ")
            || trimmed.starts_with("--- FAIL: ")
            || trimmed.starts_with("--- SKIP: ")
        {
            sig.go_run_pass_fail += 1;
        } else if line.starts_with("ok  \t")
            || line.starts_with("ok\t")
            || line.starts_with("FAIL\t")
            || line.starts_with("?   \t")
        {
            sig.go_pkg_summary += 1;
        } else if trimmed == "PASS" || trimmed == "FAIL" {
            sig.go_bare_pass_fail += 1;
        }

        // Other polyglot runners
        if UNITTEST_RAN_RE.is_match(trimmed) {
            sig.unittest_ran = true;
        } else if trimmed == "OK" || trimmed.starts_with("OK (") || trimmed.starts_with("FAILED (")
        {
            sig.unittest_outcome = true;
        }
        if trimmed.starts_with("Passed!  - Failed:")
            || trimmed.starts_with("Failed!  - Failed:")
            || trimmed == "Test Run Successful."
            || trimmed == "Test Run Failed."
        {
            sig.dotnet_marker = true;
        }
        if trimmed.starts_with("[INFO] Tests run:") || trimmed.starts_with("[ERROR] Tests run:") {
            sig.maven_tests = true;
        } else if trimmed == "[INFO] BUILD SUCCESS" || trimmed == "[INFO] BUILD FAILURE" {
            sig.maven_build = true;
        }
        if trimmed.starts_with("> Task :") {
            sig.gradle_task = true;
        } else if trimmed.starts_with("BUILD SUCCESSFUL") || trimmed.starts_with("BUILD FAILED") {
            sig.gradle_build = true;
        }
        if trimmed.starts_with("Test Suite '") {
            sig.swift_suite = true;
        } else if trimmed.starts_with("Executed ") && trimmed.contains(" tests, with ") {
            sig.swift_executed = true;
        }
        if trimmed.contains("tests passed,") && trimmed.contains("tests failed out of") {
            sig.ctest_summary = true;
        }
        if MIX_FINISHED_RE.is_match(trimmed) {
            sig.mix_finished = true;
        } else if MIX_TESTS_RE.is_match(trimmed) {
            sig.mix_tests = true;
        }
        if (trimmed.starts_with("ok | ") || trimmed.starts_with("FAILED | "))
            && trimmed.contains(" passed | ")
            && trimmed.contains(" failed (")
        {
            sig.deno_summary = true;
        }
        if DART_TEST_LINE_RE.is_match(trimmed) {
            sig.dart_lines += 1;
            if trimmed.contains("All tests passed!") || trimmed.contains("Some tests failed.") {
                sig.dart_done = true;
            }
        }
        if BAZEL_EXECUTED_RE.is_match(trimmed) {
            sig.bazel_executed = true;
        } else if BAZEL_TARGET_STATUS_RE.is_match(trimmed) {
            sig.bazel_target_lines += 1;
        } else if trimmed.starts_with("INFO: Analyzed ")
            || trimmed.starts_with("INFO: Found ") && trimmed.contains("test target")
        {
            sig.bazel_info = true;
        }
        if MINITEST_RUNS_RE.is_match(trimmed) {
            sig.minitest_runs = true;
        } else if MINITEST_FINISHED_RE.is_match(trimmed)
            || trimmed == "# Running:"
            || trimmed.starts_with("Run options: --seed ")
        {
            sig.minitest_context = true;
        }
        if ZIG_TEST_LINE_RE.is_match(trimmed) {
            sig.zig_test_lines += 1;
        } else if ZIG_SUMMARY_RE.is_match(trimmed) {
            sig.zig_summary = true;
        } else if ZIG_BUILD_SUMMARY_RE.is_match(trimmed) {
            sig.zig_build_summary = true;
        }
        if MOCHA_PASSING_RE.is_match(line) {
            sig.mocha_passing = true;
        } else if MOCHA_FAILING_PENDING_RE.is_match(line) {
            sig.mocha_fail_or_pending = true;
        } else if trimmed.starts_with("✓ ")
            || trimmed.starts_with("✔ ")
            || trimmed.starts_with("√ ")
        {
            sig.mocha_checks += 1;
        }
    }

    sig
}

fn count_before_word(line: &str, word: &str) -> Option<usize> {
    let mut prev: Option<&str> = None;
    for tok in line.split_whitespace() {
        if tok.trim_end_matches([',', ';']) == word {
            return prev.and_then(|p| p.parse().ok());
        }
        prev = Some(tok);
    }
    None
}

fn run_cargo_nextest(text: &str, sig: &TestSignals, budget: usize) -> Option<String> {
    let mut parser = SummaryParser::new("cargo nextest", None);
    for (idx, line) in text.lines().enumerate() {
        parser.observe(line, idx + 1);
    }
    let summary = parser.finish();
    let totals = summary.cargo.as_ref()?;
    let status = i32::from(sig.nextest_summary_failed || !totals.nextest_failures.is_empty());
    if status != 0 && totals.nextest_failures.is_empty() && summary.items.is_empty() {
        return None;
    }
    let rendered = summary.render(None, status)?;
    let normalized = normalize_proxy_refs(&rendered);
    (!normalized.is_empty() && normalized.len() <= budget && normalized.len() < text.len())
        .then_some(normalized)
}

fn run_cargo_test(text: &str, sig: &TestSignals, budget: usize) -> Option<String> {
    let mut parser = SummaryParser::new("cargo test", None);
    for (idx, line) in text.lines().enumerate() {
        parser.observe(line, idx + 1);
    }
    let summary = parser.finish();

    // Without Cargo's per-binary `Running ...` headers (`summary.cargo.is_none()`),
    // require strong coverage of recognized cargo-test lines so prose quoting a
    // short test snippet never triggers.
    if summary.cargo.is_none()
        && sig.cargo_recognized_lines.saturating_mul(100) < sig.non_empty * 60
    {
        return None;
    }

    let has_failures = sig.cargo_failed_results > 0
        || sig.cargo_declared_failed > 0
        || !sig.cargo_failed_names.is_empty();
    let status = i32::from(has_failures);

    if has_failures && summary.items.is_empty() {
        return None;
    }

    let rendered = summary.render(None, status)?;

    // Verify every observed failing test name is preserved in the compacted report.
    if has_failures {
        for failed_name in &sig.cargo_failed_names {
            let needle = short(failed_name, 240);
            if !rendered.contains(needle.as_str()) {
                return None;
            }
        }
    }

    let normalized = normalize_proxy_refs(&rendered);
    (!normalized.is_empty() && normalized.len() <= budget && normalized.len() < text.len())
        .then_some(normalized)
}

fn run_js_tests(text: &str, budget: usize) -> Option<String> {
    let mut scan = js_tests::Scan::default();
    for (idx, line) in text.lines().enumerate() {
        scan.observe(line, idx + 1, Stream::Stdout);
    }
    let report = scan.finish()?;
    if report.passed.is_empty() && report.failures.is_empty() {
        return None;
    }
    let totals_failed = report.totals.iter().any(|t| NONZERO_FAILED_RE.is_match(t));
    if totals_failed && report.failures.is_empty() {
        return None;
    }
    let rendered = report.render();
    let normalized = normalize_proxy_refs(&rendered);
    (!normalized.is_empty() && normalized.len() <= budget && normalized.len() < text.len())
        .then_some(normalized)
}

fn run_polyglot_tests(runner: PolyglotRunner, text: &str, budget: usize) -> Option<String> {
    let report = polyglot_tests::format(runner, text, "", None, budget)?;
    let normalized = normalize_proxy_refs(&report.text);
    (!normalized.is_empty() && normalized.len() <= budget && normalized.len() < text.len())
        .then_some(normalized)
}

// ---------------------------------------------------------------------------
// 2. Compiler / linter strict pre-classification

#[derive(Default)]
struct LintSignals {
    non_empty: usize,
    strong_blocks: usize,
    strong_onelines: usize,
    supporting_lines: usize,
    unmarked_path_colon_lines: usize,
    saw_explicit_error: bool,
    is_oxlint: bool,
    is_trivy: bool,
    has_trivy_secrets: bool,
    is_checkov: bool,
    is_detekt: bool,
    is_gitleaks: bool,
}

impl LintSignals {
    fn detected_tool(&self) -> Option<Tool> {
        if self.is_trivy {
            Some(Tool::Trivy)
        } else if self.is_checkov {
            Some(Tool::Checkov)
        } else if self.is_detekt {
            Some(Tool::Detekt)
        } else if self.is_gitleaks {
            Some(Tool::Gitleaks)
        } else if self.is_oxlint {
            Some(Tool::Oxlint)
        } else {
            None
        }
    }

    fn is_confident_lint(&self) -> bool {
        let strong_total = self.strong_blocks + self.strong_onelines;
        if strong_total < 3 && self.strong_blocks < 2 {
            return false;
        }
        if self.non_empty == 0 {
            return false;
        }
        // Reject grep output that happened to contain a few lines matching `error:`/`warning:`.
        if self.strong_blocks == 0 && self.unmarked_path_colon_lines > self.strong_onelines {
            return false;
        }
        let covered = strong_total + self.supporting_lines;
        covered.saturating_mul(100) >= self.non_empty.saturating_mul(60)
    }
}

struct TrivyTableSig {
    cols: Option<(usize, usize)>,
}

struct TrivyBlockSig {
    saw_loc: bool,
    desc_lines: usize,
}

#[derive(Default)]
struct CheckovBlockSig {
    failed: bool,
    passed_or_skipped: bool,
    has_file: bool,
    warning_sev: bool,
}

#[derive(Default)]
struct GitleaksBlockSig {
    has_rule: bool,
    has_file: bool,
}

fn flush_checkov_sig(block: &mut Option<CheckovBlockSig>, sig: &mut LintSignals) {
    if let Some(cb) = block.take() {
        if !cb.passed_or_skipped && (cb.failed || cb.has_file) {
            sig.strong_blocks += 1;
            sig.is_checkov = true;
            if !cb.warning_sev {
                sig.saw_explicit_error = true;
            }
        } else {
            sig.supporting_lines += 1;
        }
    }
}

fn flush_gitleaks_sig(block: &mut Option<GitleaksBlockSig>, sig: &mut LintSignals) {
    if let Some(gl) = block.take() {
        if gl.has_rule && gl.has_file {
            sig.strong_blocks += 1;
            sig.saw_explicit_error = true;
            sig.is_gitleaks = true;
        } else {
            sig.supporting_lines += 1;
        }
    }
}

fn is_trivy_table_top_border(trimmed: &str) -> bool {
    (trimmed.starts_with('┌') && trimmed.ends_with('┐') && trimmed.contains('┬'))
        || (trimmed.starts_with('+')
            && trimmed.ends_with('+')
            && trimmed.len() >= 10
            && trimmed.bytes().all(|b| b == b'+' || b == b'-')
            && trimmed.bytes().filter(|&b| b == b'+').count() >= 4)
}

fn is_trivy_table_mid_border(trimmed: &str) -> bool {
    (trimmed.starts_with('├') && trimmed.ends_with('┤') && trimmed.contains('┼'))
        || (trimmed.starts_with('+')
            && trimmed.ends_with('+')
            && trimmed.len() >= 10
            && trimmed.bytes().all(|b| matches!(b, b'+' | b'-' | b'='))
            && trimmed.bytes().filter(|&b| b == b'+').count() >= 4)
}

fn is_trivy_table_bottom_border(trimmed: &str) -> bool {
    trimmed.starts_with('└') && trimmed.ends_with('┘') && trimmed.contains('┴')
}

fn is_trivy_block_rule(trimmed: &str) -> bool {
    trimmed.len() >= 6 && trimmed.chars().all(|c| matches!(c, '═' | '─' | '=' | '-'))
}

fn split_trivy_table_row(trimmed: &str) -> Option<Vec<&str>> {
    if let Some(inner) = trimmed.strip_prefix('│').and_then(|s| s.strip_suffix('│')) {
        let cells: Vec<&str> = inner.split('│').collect();
        return (cells.len() >= 3).then_some(cells);
    }
    if let Some(inner) = trimmed.strip_prefix('|').and_then(|s| s.strip_suffix('|')) {
        let cells: Vec<&str> = inner.split('|').collect();
        return (cells.len() >= 3).then_some(cells);
    }
    None
}

fn is_checkov_banner_line(trimmed: &str) -> bool {
    trimmed.starts_with("By Prisma Cloud | version:")
        || trimmed.starts_with("___| |__")
        || trimmed.starts_with("/ __| '_ \\")
        || trimmed.starts_with("| (__| | | |")
        || trimmed.starts_with("\\___|_| |_|")
        || trimmed == "_               _"
}

fn scan_lint_signals(text: &str) -> LintSignals {
    let mut sig = LintSignals::default();
    let lines: Vec<Cow<'_, str>> = text
        .lines()
        .map(|l| strip_ansi_cow(l.trim_end_matches('\r')))
        .collect();

    let mut in_block_body = false;
    let mut saw_go_pkg = false;
    let mut in_eslint_file = false;
    let mut in_shellcheck = false;
    let mut in_helm = false;
    let mut in_bandit = false;
    let mut in_semgrep = false;
    let mut trivy_seen = false;
    let mut trivy_log_lines = 0usize;
    let mut trivy_table: Option<TrivyTableSig> = None;
    let mut trivy_block: Option<TrivyBlockSig> = None;
    let mut checkov_seen = false;
    let mut checkov_banner_lines = 0usize;
    let mut checkov_block: Option<CheckovBlockSig> = None;
    let mut in_detekt = false;
    let mut detekt_ruleset: Option<String> = None;
    let mut in_gitleaks = false;
    let mut gitleaks_banner_lines = 0usize;
    let mut gitleaks_block: Option<GitleaksBlockSig> = None;

    for (idx, raw) in lines.iter().enumerate() {
        let line = raw.as_ref();
        let trimmed = line.trim();
        if trimmed.is_empty() {
            in_eslint_file = false;
            in_shellcheck = false;
            trivy_table = None;
            detekt_ruleset = None;
            flush_gitleaks_sig(&mut gitleaks_block, &mut sig);
            continue;
        }
        sig.non_empty += 1;

        // Active Trivy vulnerability ASCII/Unicode table.
        if let Some(tbl) = trivy_table.as_mut() {
            if is_trivy_table_bottom_border(trimmed) {
                trivy_table = None;
                sig.supporting_lines += 1;
                continue;
            }
            if is_trivy_table_mid_border(trimmed) {
                sig.supporting_lines += 1;
                continue;
            }
            if let Some(cells) = split_trivy_table_row(trimmed) {
                if let Some((vuln_idx, sev_idx)) = tbl.cols {
                    let vuln = cells.get(vuln_idx).copied().unwrap_or("").trim();
                    let sev = cells.get(sev_idx).copied().unwrap_or("").trim();
                    if !vuln.is_empty() {
                        sig.strong_blocks += 1;
                        sig.is_trivy = true;
                        if sev.eq_ignore_ascii_case("CRITICAL") || sev.eq_ignore_ascii_case("HIGH")
                        {
                            sig.saw_explicit_error = true;
                        }
                    } else {
                        sig.supporting_lines += 1;
                    }
                    continue;
                }
                let mut has_lib = false;
                let mut vuln_idx = None;
                let mut sev_idx = None;
                for (c_idx, cell) in cells.iter().enumerate() {
                    let lower = cell.trim().to_ascii_lowercase();
                    if lower == "library" || lower == "package" {
                        has_lib = true;
                    } else if lower.starts_with("vulnerability") || lower == "id" {
                        vuln_idx = Some(c_idx);
                    } else if lower == "severity" {
                        sev_idx = Some(c_idx);
                    }
                }
                if has_lib && let (Some(v), Some(s)) = (vuln_idx, sev_idx) {
                    tbl.cols = Some((v, s));
                    sig.supporting_lines += 1;
                    continue;
                }
            }
            trivy_table = None;
        }

        // Active Trivy misconfiguration / secret block (`DS002 (HIGH): ...`).
        if let Some(tb) = trivy_block.as_mut() {
            let ends = LINT_TRIVY_MISCONFIG_RE.is_match(line)
                || LINT_TRIVY_SEV_HEAD_RE.is_match(line)
                || LINT_TRIVY_TOTAL_RE.is_match(trimmed)
                || LINT_TRIVY_TESTS_RE.is_match(trimmed)
                || LINT_TRIVY_LOG_RE.is_match(line)
                || (!line.starts_with(char::is_whitespace)
                    && LINT_TRIVY_TARGET_RE.is_match(line)
                    && lines
                        .get(idx + 1)
                        .is_some_and(|n| LINT_TRIVY_UNDERLINE_RE.is_match(n.as_ref())));
            if !ends {
                if is_trivy_block_rule(trimmed)
                    || LINT_TRIVY_BLOCK_SNIPPET_RE.is_match(line)
                    || trimmed.starts_with("See https://")
                    || trimmed.starts_with("See http://")
                {
                    sig.supporting_lines += 1;
                    continue;
                }
                if LINT_TRIVY_BLOCK_LOC_RE.is_match(line) {
                    tb.saw_loc = true;
                    sig.supporting_lines += 1;
                    continue;
                }
                if !tb.saw_loc && tb.desc_lines < 8 {
                    tb.desc_lines += 1;
                    sig.supporting_lines += 1;
                    continue;
                }
            }
            trivy_block = None;
        }

        // Active Checkov check block (`Check: CKV_AWS_18: "..."`).
        if let Some(cb) = checkov_block.as_mut() {
            let ends = LINT_CHECKOV_CHECK_RE.is_match(line)
                || LINT_CHECKOV_RESULTS_RE.is_match(trimmed)
                || LINT_CHECKOV_FRAMEWORK_RE.is_match(trimmed)
                || !line.starts_with([' ', '\t']);
            if !ends {
                if let Some(caps) = LINT_CHECKOV_RESOURCE_RE.captures(line) {
                    if &caps[1] == "FAILED" {
                        cb.failed = true;
                    } else {
                        cb.passed_or_skipped = true;
                    }
                } else if LINT_CHECKOV_FILE_RE.is_match(line) {
                    cb.has_file = true;
                } else if let Some(caps) = LINT_CHECKOV_SEV_RE.captures(line) {
                    cb.warning_sev = matches!(&caps[1], "MEDIUM" | "LOW" | "INFO");
                }
                sig.supporting_lines += 1;
                continue;
            }
            flush_checkov_sig(&mut checkov_block, &mut sig);
        }

        // Active Gitleaks finding block (`Finding:` / `RuleID:` / `File:` ...).
        if let Some(gl) = gitleaks_block.as_mut() {
            if let Some(caps) = LINT_GITLEAKS_FIELD_RE.captures(line) {
                let key = &caps[1];
                let val = caps[2].trim();
                if key == "Finding" && (gl.has_rule || gl.has_file) {
                    flush_gitleaks_sig(&mut gitleaks_block, &mut sig);
                    gitleaks_block = Some(GitleaksBlockSig::default());
                    continue;
                }
                if key == "RuleID" && !val.is_empty() {
                    gl.has_rule = true;
                } else if key == "File" && !val.is_empty() {
                    gl.has_file = true;
                }
                sig.supporting_lines += 1;
                continue;
            }
            flush_gitleaks_sig(&mut gitleaks_block, &mut sig);
        }

        // Gitleaks banner, zerolog summary, and finding block starts.
        if LINT_GITLEAKS_BANNER_RE.is_match(line) {
            if line.contains("gitleaks") {
                in_gitleaks = true;
            }
            gitleaks_banner_lines += 1;
            continue;
        }
        if LINT_GITLEAKS_LOG_INFO_RE.is_match(trimmed)
            || LINT_GITLEAKS_LOG_LEAKS_RE.is_match(trimmed)
        {
            in_gitleaks = true;
            sig.supporting_lines += 1;
            continue;
        }
        if let Some(caps) = LINT_GITLEAKS_FIELD_RE.captures(line) {
            let key = &caps[1];
            let padded_gitleaks = line.starts_with("Finding:  ")
                || line.starts_with("Secret:  ")
                || line.starts_with("RuleID:  ");
            if padded_gitleaks || (in_gitleaks && matches!(key, "Finding" | "Secret" | "RuleID")) {
                in_gitleaks = true;
                in_block_body = false;
                let mut block = GitleaksBlockSig::default();
                if key == "RuleID" && !caps[2].trim().is_empty() {
                    block.has_rule = true;
                }
                gitleaks_block = Some(block);
                continue;
            }
        }

        // Checkov banner, framework headers, check summary, and `Check:` blocks.
        if is_checkov_banner_line(trimmed) {
            checkov_banner_lines += 1;
            continue;
        }
        if LINT_CHECKOV_FRAMEWORK_RE.is_match(trimmed) || LINT_CHECKOV_RESULTS_RE.is_match(trimmed)
        {
            checkov_seen = true;
            in_block_body = false;
            sig.supporting_lines += 1;
            continue;
        }
        if line.starts_with("Check:") && LINT_CHECKOV_CHECK_RE.is_match(line) {
            checkov_seen = true;
            in_block_body = false;
            checkov_block = Some(CheckovBlockSig::default());
            continue;
        }

        // Trivy logs, `<target> (<type>)` + `====`, totals/tests, tables, and misconfig/secret blocks.
        if LINT_TRIVY_LOG_RE.is_match(line) {
            trivy_log_lines += 1;
            continue;
        }
        if !line.starts_with(char::is_whitespace)
            && line.ends_with(')')
            && let Some(caps) = LINT_TRIVY_TARGET_RE.captures(line)
            && lines
                .get(idx + 1)
                .is_some_and(|next| LINT_TRIVY_UNDERLINE_RE.is_match(next.as_ref()))
        {
            trivy_seen = true;
            if &caps[1] == "secrets" {
                sig.has_trivy_secrets = true;
            }
            in_block_body = false;
            sig.supporting_lines += 1;
            continue;
        }
        if trivy_seen && LINT_TRIVY_UNDERLINE_RE.is_match(line) {
            sig.supporting_lines += 1;
            continue;
        }
        if LINT_TRIVY_TOTAL_RE.is_match(trimmed) || LINT_TRIVY_TESTS_RE.is_match(trimmed) {
            trivy_seen = true;
            in_block_body = false;
            sig.supporting_lines += 1;
            continue;
        }
        if trivy_seen && is_trivy_table_top_border(trimmed) {
            trivy_table = Some(TrivyTableSig { cols: None });
            in_block_body = false;
            sig.supporting_lines += 1;
            continue;
        }
        if trivy_seen
            && let Some(caps) = LINT_TRIVY_MISCONFIG_RE
                .captures(line)
                .or_else(|| LINT_TRIVY_SEV_HEAD_RE.captures(line))
        {
            sig.strong_blocks += 1;
            sig.is_trivy = true;
            if caps[1].eq_ignore_ascii_case("CRITICAL") || caps[1].eq_ignore_ascii_case("HIGH") {
                sig.saw_explicit_error = true;
            }
            trivy_block = Some(TrivyBlockSig {
                saw_loc: false,
                desc_lines: 0,
            });
            in_block_body = false;
            continue;
        }

        // Detekt rulesets, console findings, and debt/failure summaries.
        if !line.starts_with(char::is_whitespace)
            && line.ends_with(" debt")
            && let Some(caps) = LINT_DETEKT_RULESET_RE.captures(line)
        {
            in_detekt = true;
            detekt_ruleset = Some(caps[1].to_owned());
            in_block_body = false;
            sig.supporting_lines += 1;
            continue;
        }
        if line.starts_with(char::is_whitespace)
            && line.contains(" at ")
            && LINT_DETEKT_FINDING_RE.is_match(line)
        {
            in_detekt = true;
            sig.is_detekt = true;
            sig.strong_onelines += 1;
            if matches!(
                detekt_ruleset.as_deref(),
                Some("potential-bugs" | "exceptions" | "coroutines")
            ) {
                sig.saw_explicit_error = true;
            }
            in_block_body = false;
            continue;
        }
        if LINT_DETEKT_OVERALL_DEBT_RE.is_match(trimmed)
            || LINT_DETEKT_FAILED_RE.is_match(trimmed)
            || LINT_DETEKT_CLEAN_RE.is_match(trimmed)
            || (in_detekt && LINT_DETEKT_RULESET_COUNT_RE.is_match(trimmed))
        {
            in_detekt = true;
            in_block_body = false;
            sig.supporting_lines += 1;
            continue;
        }

        // Helm lint (`==> Linting <chart>` + `[ERROR]`/`[WARNING]`/`[INFO] target: msg`)
        if LINT_HELM_HEADER_RE.is_match(line) {
            in_helm = true;
            in_block_body = false;
            sig.supporting_lines += 1;
            continue;
        }
        if in_helm && let Some(caps) = LINT_HELM_FINDING_RE.captures(line) {
            sig.strong_onelines += 1;
            if &caps[1] == "ERROR" {
                sig.saw_explicit_error = true;
            }
            continue;
        }
        if LINT_HELM_SUMMARY_RE.is_match(trimmed) {
            in_helm = false;
            sig.supporting_lines += 1;
            continue;
        }

        // Bandit (`>> Issue: [BXXX:name] ...` + `Location:` + `Severity:`)
        if LINT_BANDIT_ISSUE_RE.is_match(line)
            && lookahead_matches(&lines, idx, 8, &LINT_BANDIT_LOC_RE)
        {
            sig.strong_blocks += 1;
            in_block_body = true;
            in_bandit = true;
            continue;
        }
        if in_bandit {
            if let Some(caps) = LINT_BANDIT_SEV_RE.captures(line) {
                if &caps[1] == "High" {
                    sig.saw_explicit_error = true;
                }
                sig.supporting_lines += 1;
                continue;
            }
            if LINT_BANDIT_LOC_RE.is_match(line)
                || LINT_BANDIT_SNIPPET_RE.is_match(line)
                || trimmed.starts_with("CWE:")
                || trimmed.starts_with("More Info:")
                || trimmed.starts_with("----------")
                || trimmed.starts_with("Total ")
                || trimmed.starts_with("Undefined:")
                || trimmed.starts_with("Low:")
                || trimmed.starts_with("Medium:")
                || trimmed.starts_with("High:")
            {
                sig.supporting_lines += 1;
                continue;
            }
        }

        // Semgrep (`❯❯❱`/`❯❱`/`❱ rule.id` or `N┆ code`)
        if let Some(caps) = LINT_SEMGREP_ARROW_RE.captures(line) {
            sig.strong_blocks += 1;
            in_block_body = true;
            in_semgrep = true;
            if caps[1].starts_with("❯❯") {
                sig.saw_explicit_error = true;
            }
            continue;
        }
        if LINT_SEMGREP_SNIPPET_RE.is_match(line) {
            if !in_semgrep {
                sig.strong_blocks += 1;
            } else {
                sig.supporting_lines += 1;
            }
            in_block_body = true;
            in_semgrep = true;
            continue;
        }
        if in_semgrep
            && (trimmed.starts_with("⋮┆")
                || trimmed.starts_with("▶▶┆")
                || trimmed.starts_with("Details:")
                || trimmed.starts_with(['┌', '│', '└', '✅', '•', '◦']))
        {
            sig.supporting_lines += 1;
            continue;
        }

        // TFLint default blocks (`Warning:`/`Error:`/`Notice:` + `  on path line N:`)
        if let Some(caps) = LINT_TFLINT_HEADER_RE.captures(line)
            && lookahead_matches(&lines, idx, 3, &LINT_TFLINT_LOC_RE)
        {
            sig.strong_blocks += 1;
            in_block_body = true;
            if &caps[1] == "Error" {
                sig.saw_explicit_error = true;
            }
            continue;
        }

        // Multi-line block headers (rustc, clippy, cargo deny, ruff full, deno check, oxlint, biome)
        if let Some(caps) = LINT_RUST_HEADER_RE.captures(line) {
            if lookahead_has_arrow(&lines, idx, 5) {
                sig.strong_blocks += 1;
                in_block_body = true;
                if &caps[1] == "error" {
                    sig.saw_explicit_error = true;
                }
                continue;
            }
            if LINT_TOTAL_RE.is_match(line) {
                sig.supporting_lines += 1;
                in_block_body = false;
                continue;
            }
        }
        if let Some(caps) = LINT_DENO_CHECK_RE.captures(line)
            && lookahead_has_arrow(&lines, idx, 4)
        {
            sig.strong_blocks += 1;
            in_block_body = true;
            if &caps[1] == "ERROR" {
                sig.saw_explicit_error = true;
            }
            continue;
        }
        if LINT_CODE_HEADER_RE.is_match(line) && lookahead_has_arrow(&lines, idx, 3) {
            sig.strong_blocks += 1;
            in_block_body = true;
            continue;
        }
        if let Some(caps) = LINT_OXLINT_RE.captures(line) {
            let marker = &caps[1];
            if marker != "x" || lookahead_has_arrow(&lines, idx, 3) {
                sig.strong_blocks += 1;
                sig.is_oxlint = true;
                in_block_body = true;
                if matches!(marker, "×" | "✖" | "x") {
                    sig.saw_explicit_error = true;
                }
                continue;
            }
        }
        if LINT_BIOME_RE.is_match(line) {
            sig.strong_blocks += 1;
            in_block_body = true;
            sig.saw_explicit_error = true;
            continue;
        }

        // ShellCheck `In path line N:` + `^-- SCxxxx`
        if LINT_SHELLCHECK_FILE_RE.is_match(line) {
            in_shellcheck = true;
            sig.supporting_lines += 1;
            continue;
        }
        if in_shellcheck && let Some(caps) = LINT_SHELLCHECK_ROW_RE.captures(line) {
            sig.strong_onelines += 1;
            if &caps[1] == "error" {
                sig.saw_explicit_error = true;
            }
            continue;
        }

        // Unambiguous structured one-line diagnostics
        if let Some(caps) = LINT_TSC_MSBUILD_RE.captures(line) {
            sig.strong_onelines += 1;
            in_block_body = false;
            if &caps[1] == "error" {
                sig.saw_explicit_error = true;
            }
            continue;
        }
        if let Some(caps) = LINT_MAVEN_RE.captures(line) {
            sig.strong_onelines += 1;
            in_block_body = false;
            if &caps[1] == "ERROR" {
                sig.saw_explicit_error = true;
            }
            continue;
        }
        if let Some(caps) = LINT_KOTLIN_RE.captures(line) {
            sig.strong_onelines += 1;
            in_block_body = false;
            if &caps[1] == "e" {
                sig.saw_explicit_error = true;
            }
            continue;
        }
        if let Some(caps) = LINT_CPPCHECK_RE.captures(line) {
            sig.strong_onelines += 1;
            in_block_body = false;
            if &caps[1] == "error" {
                sig.saw_explicit_error = true;
            }
            continue;
        }
        if LINT_MARKDOWNLINT_RE.is_match(line) {
            sig.strong_onelines += 1;
            in_block_body = false;
            continue;
        }
        if let Some(caps) = LINT_STYLELINT_COMPACT_RE.captures(line) {
            sig.strong_onelines += 1;
            in_block_body = false;
            if &caps[1] == "error" {
                sig.saw_explicit_error = true;
            }
            continue;
        }
        if let Some(caps) = LINT_PYRIGHT_RE.captures(line) {
            sig.strong_onelines += 1;
            in_block_body = false;
            if &caps[1] == "error" {
                sig.saw_explicit_error = true;
            }
            continue;
        }
        if let Some(caps) = LINT_HADOLINT_RE.captures(line) {
            sig.strong_onelines += 1;
            in_block_body = false;
            if &caps[1] == "error" {
                sig.saw_explicit_error = true;
            }
            continue;
        }
        if let Some(caps) = LINT_DART_RE.captures(line) {
            sig.strong_onelines += 1;
            in_block_body = false;
            if caps[1].eq_ignore_ascii_case("error") {
                sig.saw_explicit_error = true;
            }
            continue;
        }
        if LINT_SQLFLUFF_ROW_RE.is_match(line) || LINT_CREDO_RE.is_match(line) {
            sig.strong_onelines += 1;
            in_block_body = false;
            continue;
        }

        // ESLint / Stylelint / Yamllint file-header + indented row table
        if in_eslint_file && let Some(caps) = LINT_ESLINT_ROW_RE.captures(line) {
            sig.strong_onelines += 1;
            if caps.get(1).is_some_and(|m| m.as_str() == "error")
                || caps.get(2).is_some_and(|m| matches!(m.as_str(), "✖" | "×"))
            {
                sig.saw_explicit_error = true;
            }
            continue;
        }
        if !line.starts_with(char::is_whitespace)
            && LINT_ESLINT_FILE_RE.is_match(line)
            && lines
                .get(idx + 1)
                .is_some_and(|next| LINT_ESLINT_ROW_RE.is_match(next.as_ref()))
        {
            in_eslint_file = true;
            sig.supporting_lines += 1;
            continue;
        }

        // Go package header (`# pkg/path`)
        if LINT_GO_PKG_RE.is_match(line) {
            saw_go_pkg = true;
            sig.supporting_lines += 1;
            continue;
        }

        // Strict one-line `path.ext:line[:col]: <diagnostic>` (ruff, flake8, pylint,
        // mypy, golangci-lint, gcc, clang, clang-tidy, rustc short, rubocop, go build).
        if !line.starts_with(char::is_whitespace)
            && let Some(caps) = LINT_LOCATED_RE.captures(line)
        {
            let file = &caps[1];
            let has_col = caps.get(3).is_some();
            let msg = caps[4].trim();
            let explicit_sev = LINT_SEVERITY_MSG_RE.captures(msg);
            let bracket_sev = LINT_BRACKET_SEV_RE.captures(msg);
            let dash_sev = LINT_DASH_SEV_RE.captures(msg);
            let explicit_code = LINT_CODE_MSG_RE.is_match(msg);
            let rubocop = LINT_RUBOCOP_MSG_RE.is_match(msg);
            let trailing_rule = has_col && LINT_TRAILING_RULE_RE.is_match(msg);
            let go_build = saw_go_pkg && file.ends_with(".go");

            if explicit_sev.is_some()
                || bracket_sev.is_some()
                || dash_sev.is_some()
                || explicit_code
                || rubocop
                || trailing_rule
                || go_build
            {
                sig.strong_onelines += 1;
                in_block_body = false;
                if let Some(s) = explicit_sev
                    && (s[1].eq_ignore_ascii_case("error")
                        || s[1].eq_ignore_ascii_case("fatal error"))
                {
                    sig.saw_explicit_error = true;
                } else if let Some(s) = bracket_sev
                    && s[1].eq_ignore_ascii_case("error")
                {
                    sig.saw_explicit_error = true;
                } else if let Some(s) = dash_sev
                    && s[1].eq_ignore_ascii_case("error")
                {
                    sig.saw_explicit_error = true;
                } else if go_build {
                    sig.saw_explicit_error = true;
                }
            } else {
                sig.unmarked_path_colon_lines += 1;
            }
            continue;
        }

        // Supporting lines inside compiler/linter blocks or tool totals/status
        if LINT_ARROW_RE.is_match(line)
            || LINT_TFLINT_LOC_RE.is_match(line)
            || LINT_CARGO_DENY_OUTCOME_RE.is_match(trimmed)
            || LINT_SNIPPET_RE.is_match(line)
            || LINT_TOTAL_RE.is_match(trimmed)
            || trimmed.starts_with("= note:")
            || trimmed.starts_with("= help:")
            || trimmed.starts_with("note:")
            || trimmed.starts_with("help:")
            || trimmed.starts_with("Reference: http")
            || trimmed.starts_with(['┌', '│', '└', '✅'])
            || trimmed.starts_with("Scanning ")
            || (in_block_body
                && (line.starts_with(char::is_whitespace)
                    || trimmed.starts_with('^')
                    || trimmed.starts_with('~')
                    || trimmed.starts_with('╰')
                    || trimmed.starts_with('│')
                    || trimmed.starts_with('├')
                    || trimmed.starts_with('└')
                    || trimmed.starts_with('·')
                    || trimmed.starts_with("`--")
                    || trimmed.starts_with('=')
                    || trimmed.starts_with('─')))
            || (in_shellcheck && line.starts_with(char::is_whitespace))
            || (in_semgrep && line.starts_with(char::is_whitespace))
        {
            sig.supporting_lines += 1;
        } else {
            in_block_body = false;
        }
    }

    flush_checkov_sig(&mut checkov_block, &mut sig);
    flush_gitleaks_sig(&mut gitleaks_block, &mut sig);
    if trivy_seen {
        sig.supporting_lines += trivy_log_lines;
    }
    if checkov_seen {
        sig.supporting_lines += checkov_banner_lines;
    }
    if in_gitleaks {
        sig.supporting_lines += gitleaks_banner_lines;
    }

    sig
}

fn lookahead_matches(lines: &[Cow<'_, str>], start: usize, window: usize, re: &Regex) -> bool {
    let end = (start + 1 + window).min(lines.len());
    for line in &lines[start + 1..end] {
        let s = line.as_ref();
        if re.is_match(s) {
            return true;
        }
    }
    false
}

fn lookahead_has_arrow(lines: &[Cow<'_, str>], start: usize, window: usize) -> bool {
    let end = (start + 1 + window).min(lines.len());
    for line in &lines[start + 1..end] {
        let s = line.as_ref();
        if LINT_ARROW_RE.is_match(s) {
            return true;
        }
        if LINT_RUST_HEADER_RE.is_match(s) || LINT_CODE_HEADER_RE.is_match(s) {
            break;
        }
    }
    false
}

// ---------------------------------------------------------------------------
// 3. Search / grep / ripgrep classification & file-grouped rendering

enum SearchLayout {
    Flat {
        numbered: bool,
        has_col: bool,
        sample_paths: Vec<String>,
    },
    Heading,
}

fn detect_search_layout(text: &str) -> Option<SearchLayout> {
    if let Some(flat) = detect_flat_search(text) {
        return Some(flat);
    }
    if looks_like_heading_search(text) {
        return Some(SearchLayout::Heading);
    }
    None
}

fn detect_flat_search(text: &str) -> Option<SearchLayout> {
    let mut non_empty = 0usize;
    let mut matched_lines = 0usize;
    let mut match_records = 0usize;
    let mut numbered_matches = 0usize;
    let mut col_matches = 0usize;
    let mut slash_paths = 0usize;
    let mut files: HashSet<String> = HashSet::new();
    let mut sample_paths: Vec<String> = Vec::new();

    for raw in text.lines() {
        let clean = strip_ansi_cow(raw.trim_end_matches('\r'));
        let line = clean.as_ref();
        if line.trim().is_empty() || line == "--" {
            continue;
        }
        non_empty += 1;

        if let Some(path) = line
            .strip_prefix("Binary file ")
            .and_then(|rest| rest.strip_suffix(" matches"))
            && is_valid_search_path(path)
        {
            matched_lines += 1;
            match_records += 1;
            if path.contains('/') || path.contains('\\') {
                slash_paths += 1;
            }
            if files.insert(path.to_owned()) && sample_paths.len() < 5 {
                sample_paths.push(path.to_owned());
            }
            continue;
        }

        if let Some(parsed) = parse_flat_search_line(line) {
            matched_lines += 1;
            if parsed.is_match {
                match_records += 1;
                if parsed.line_no.is_some() {
                    numbered_matches += 1;
                }
                if parsed.has_col {
                    col_matches += 1;
                }
            }
            if parsed.path.contains('/') || parsed.path.contains('\\') {
                slash_paths += 1;
            }
            if files.insert(parsed.path.to_owned()) && sample_paths.len() < 5 {
                sample_paths.push(parsed.path.to_owned());
            }
        }
    }

    if non_empty < MIN_SEARCH_LINES || match_records < MIN_SEARCH_LINES {
        return None;
    }
    if matched_lines.saturating_mul(100) < non_empty.saturating_mul(75) {
        return None;
    }

    let numbered = numbered_matches.saturating_mul(2) >= match_records;
    let has_col = numbered && col_matches.saturating_mul(2) >= numbered_matches;

    if !numbered {
        // Unnumbered `path:content` needs stricter validation so YAML/key-value
        // text can never slip through.
        if matched_lines.saturating_mul(100) < non_empty.saturating_mul(85) {
            return None;
        }
        if files.len() < 2 {
            return None;
        }
        if slash_paths.saturating_mul(100) < matched_lines.saturating_mul(75) {
            return None;
        }
    } else if files.len() == 1 && numbered_matches < MIN_SEARCH_LINES {
        return None;
    }

    Some(SearchLayout::Flat {
        numbered,
        has_col,
        sample_paths,
    })
}

struct FlatSearchLine<'a> {
    path: &'a str,
    line_no: Option<usize>,
    has_col: bool,
    is_match: bool,
    content: &'a str,
}

fn parse_flat_search_line(line: &str) -> Option<FlatSearchLine<'_>> {
    if line.is_empty() || line.starts_with(char::is_whitespace) {
        return None;
    }
    // Reject obvious URLs right away.
    if line.starts_with("http://")
        || line.starts_with("https://")
        || line.starts_with("ftp://")
        || line.starts_with("ws://")
        || line.starts_with("wss://")
        || line.starts_with("file://")
    {
        return None;
    }

    // Try `path:line[:col]:content` first (skip Windows drive colon at byte index 1).
    let search_from = if is_windows_drive_prefix(line) { 2 } else { 0 };
    for (rel_idx, _) in line[search_from..].match_indices(':').take(4) {
        let colon = search_from + rel_idx;
        let path = &line[..colon];
        if !is_valid_search_path(path) {
            continue;
        }
        let rest = &line[colon + 1..];
        if rest.starts_with("//") {
            continue;
        }
        if let Some((line_no, has_col, content)) = split_numbered_search_rest(rest, ':') {
            return Some(FlatSearchLine {
                path,
                line_no: Some(line_no),
                has_col,
                is_match: true,
                content,
            });
        }
    }

    // Try context line `path-line-content` (e.g. `rg -C 2`).
    for (rel_idx, _) in line[search_from..].match_indices('-').take(6) {
        let dash = search_from + rel_idx;
        let path = &line[..dash];
        if !is_valid_search_path(path) {
            continue;
        }
        let rest = &line[dash + 1..];
        if let Some((line_no, _, content)) = split_numbered_search_rest(rest, '-') {
            return Some(FlatSearchLine {
                path,
                line_no: Some(line_no),
                has_col: false,
                is_match: false,
                content,
            });
        }
    }

    // Fallback: unnumbered `path:content` where `path` is a strict valid file path.
    if let Some(rel_idx) = line[search_from..].find(':') {
        let colon = search_from + rel_idx;
        let path = &line[..colon];
        let rest = &line[colon + 1..];
        if !rest.starts_with("//") && is_valid_search_path(path) {
            return Some(FlatSearchLine {
                path,
                line_no: None,
                has_col: false,
                is_match: true,
                content: rest,
            });
        }
    }

    None
}

fn split_numbered_search_rest(rest: &str, sep: char) -> Option<(usize, bool, &str)> {
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 || digits > 8 {
        return None;
    }
    let after = &rest[digits..];
    if !after.starts_with(sep) {
        return None;
    }
    let line_no = parse_positive_line_num(&rest[..digits])?;
    let tail = &after[sep.len_utf8()..];
    if sep == ':' {
        let col_digits = tail.bytes().take_while(u8::is_ascii_digit).count();
        if col_digits > 0
            && col_digits <= 6
            && tail[col_digits..].starts_with(':')
            && parse_positive_line_num(&tail[..col_digits]).is_some()
        {
            return Some((line_no, true, &tail[col_digits + 1..]));
        }
    }
    Some((line_no, false, tail))
}

fn looks_like_heading_search(text: &str) -> bool {
    let mut non_empty = 0usize;
    let mut lines_in_valid_blocks = 0usize;
    let mut valid_blocks = 0usize;
    let mut total_matches = 0usize;

    let mut current_block_lines = 0usize;
    let mut current_block_matches = 0usize;
    let mut current_block_valid = false;
    let mut expect_header = true;

    let flush = |valid_blocks: &mut usize,
                 lines_in_valid: &mut usize,
                 total_matches: &mut usize,
                 block_valid: &mut bool,
                 block_lines: &mut usize,
                 block_matches: &mut usize| {
        if *block_valid && *block_matches > 0 {
            *valid_blocks += 1;
            *lines_in_valid += *block_lines;
            *total_matches += *block_matches;
        }
        *block_valid = false;
        *block_lines = 0;
        *block_matches = 0;
    };

    for raw in text.lines() {
        let clean = strip_ansi_cow(raw.trim_end_matches('\r'));
        let line = clean.as_ref();
        if line.trim().is_empty() {
            flush(
                &mut valid_blocks,
                &mut lines_in_valid_blocks,
                &mut total_matches,
                &mut current_block_valid,
                &mut current_block_lines,
                &mut current_block_matches,
            );
            expect_header = true;
            continue;
        }
        non_empty += 1;
        if line == "--" && current_block_valid {
            current_block_lines += 1;
            continue;
        }
        if expect_header {
            expect_header = false;
            if is_valid_search_path(line) && split_numbered_search_rest(line, ':').is_none() {
                current_block_valid = true;
                current_block_lines = 1;
                current_block_matches = 0;
            } else {
                current_block_valid = false;
            }
            continue;
        }
        if !current_block_valid {
            continue;
        }
        if split_numbered_search_rest(line, ':').is_some() {
            current_block_lines += 1;
            current_block_matches += 1;
        } else if split_numbered_search_rest(line, '-').is_some() {
            current_block_lines += 1;
        } else {
            current_block_valid = false;
        }
    }
    flush(
        &mut valid_blocks,
        &mut lines_in_valid_blocks,
        &mut total_matches,
        &mut current_block_valid,
        &mut current_block_lines,
        &mut current_block_matches,
    );

    valid_blocks >= 2
        && total_matches >= MIN_SEARCH_LINES
        && lines_in_valid_blocks.saturating_mul(100) >= non_empty.saturating_mul(85)
}

fn probe_paths_exist(workspace_root: &Path, sample_paths: &[String]) -> bool {
    if sample_paths.is_empty() {
        return false;
    }
    let found = sample_paths
        .iter()
        .filter(|p| workspace_root.join(p).is_file())
        .count();
    found.saturating_mul(100) >= sample_paths.len().saturating_mul(80)
}

fn is_windows_drive_prefix(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'/' | b'\\')
}

/// Validates that `candidate` looks like a real workspace file path (never a
/// timestamp, URL, YAML/JSON key, log level, or prose phrase).
fn is_valid_search_path(candidate: &str) -> bool {
    if candidate.is_empty() || candidate.len() > 300 {
        return false;
    }
    if candidate.starts_with(char::is_whitespace) || candidate.ends_with(char::is_whitespace) {
        return false;
    }
    if candidate.ends_with(['/', '\\']) {
        return false;
    }
    if candidate.contains("://")
        || candidate.contains("//")
        || candidate.contains("::")
        || candidate.contains("..")
            && !candidate.starts_with("../")
            && !candidate.starts_with("..\\")
            && !candidate.contains("/../")
    {
        return false;
    }
    let check_part = if is_windows_drive_prefix(candidate) {
        &candidate[2..]
    } else {
        candidate
    };
    if check_part.bytes().any(|b| {
        b < 0x20
            || b == 0x7f
            || matches!(
                b,
                b' ' | b'\t'
                    | b':'
                    | b'"'
                    | b'\''
                    | b'`'
                    | b'<'
                    | b'>'
                    | b'*'
                    | b'?'
                    | b'|'
                    | b'{'
                    | b'}'
                    | b'('
                    | b')'
                    | b';'
                    | b'='
                    | b','
                    | b'#'
            )
    }) {
        return false;
    }

    if check_part.contains(['/', '\\']) {
        let mut last_seg = "";
        for seg in check_part.split(['/', '\\']) {
            if seg.is_empty() {
                continue;
            }
            last_seg = seg;
        }
        if last_seg.is_empty() || last_seg == "." || last_seg == ".." {
            return false;
        }
        // Reject leading URL schemes or date prefixes (`2026-12-27/...`).
        let first_seg = check_part
            .trim_start_matches(['/', '\\'])
            .split(['/', '\\'])
            .next()
            .unwrap_or("");
        if matches!(
            first_seg.to_ascii_lowercase().as_str(),
            "http" | "https" | "ftp" | "ws" | "wss" | "file" | "mailto"
        ) {
            return false;
        }
        has_plausible_filename(last_seg, false)
    } else {
        has_plausible_filename(check_part, true)
    }
}

fn has_plausible_filename(name: &str, require_known_ext: bool) -> bool {
    if name.is_empty() || name == "." || name == ".." {
        return false;
    }
    if is_known_extensionless_filename(name) {
        return true;
    }
    if let Some((stem, ext)) = name.rsplit_once('.') {
        if ext.is_empty() || ext.len() > 12 || !ext.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return false;
        }
        // Dotfiles like `.gitignore`, `.env`, `.editorconfig`
        if stem.is_empty() {
            return matches!(
                name.to_ascii_lowercase().as_str(),
                ".gitignore"
                    | ".gitattributes"
                    | ".gitmodules"
                    | ".env"
                    | ".editorconfig"
                    | ".dockerignore"
                    | ".eslintrc"
                    | ".prettierrc"
                    | ".npmrc"
                    | ".nvmrc"
                    | ".justfile"
            );
        }
        // Reject pure numeric tokens like `12.34` or `1.0`
        if stem.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
            return false;
        }
        if require_known_ext {
            is_known_file_extension(ext)
        } else {
            // Extension must contain at least one ASCII letter (rejects `v1.2`, `app.0`).
            ext.bytes().any(|b| b.is_ascii_alphabetic())
        }
    } else {
        false
    }
}

fn is_known_extensionless_filename(name: &str) -> bool {
    matches!(
        name,
        "Makefile"
            | "GNUmakefile"
            | "makefile"
            | "Dockerfile"
            | "Containerfile"
            | "Justfile"
            | "justfile"
            | "Gemfile"
            | "Rakefile"
            | "Procfile"
            | "Vagrantfile"
            | "Jenkinsfile"
            | "Caddyfile"
            | "BUILD"
            | "WORKSPACE"
            | "LICENSE"
            | "NOTICE"
            | "README"
            | "CHANGELOG"
            | "AUTHORS"
            | "CODEOWNERS"
            | "CMakeLists.txt"
    )
}

fn is_known_file_extension(ext: &str) -> bool {
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "rs" | "ts"
            | "tsx"
            | "js"
            | "jsx"
            | "mjs"
            | "cjs"
            | "py"
            | "pyi"
            | "go"
            | "java"
            | "kt"
            | "kts"
            | "scala"
            | "c"
            | "cc"
            | "cpp"
            | "cxx"
            | "h"
            | "hh"
            | "hpp"
            | "cs"
            | "fs"
            | "rb"
            | "php"
            | "swift"
            | "m"
            | "mm"
            | "ex"
            | "exs"
            | "erl"
            | "zig"
            | "dart"
            | "lua"
            | "jl"
            | "r"
            | "pl"
            | "pm"
            | "sh"
            | "bash"
            | "zsh"
            | "fish"
            | "ps1"
            | "bat"
            | "cmd"
            | "sql"
            | "toml"
            | "yaml"
            | "yml"
            | "json"
            | "jsonc"
            | "jsonl"
            | "md"
            | "markdown"
            | "mdx"
            | "rst"
            | "txt"
            | "html"
            | "htm"
            | "css"
            | "scss"
            | "sass"
            | "less"
            | "vue"
            | "svelte"
            | "xml"
            | "svg"
            | "proto"
            | "graphql"
            | "gql"
            | "prisma"
            | "tf"
            | "tfvars"
            | "hcl"
            | "nix"
            | "gradle"
            | "groovy"
            | "cmake"
            | "mk"
            | "ini"
            | "cfg"
            | "conf"
            | "env"
            | "lock"
            | "csv"
            | "tsv"
            | "log"
            | "diff"
            | "patch"
            | "csproj"
            | "fsproj"
            | "vbproj"
            | "sln"
            | "props"
            | "targets"
            | "dockerfile"
            | "ipynb"
    )
}

struct SearchGroup {
    path: String,
    matches: usize,
    first_line: usize,
    last_line: usize,
    samples: Vec<SearchSample>,
    folded: HashMap<String, usize>,
}

struct SearchSample {
    line_no: Option<usize>,
    extra_line_nos: Vec<usize>,
    count: usize,
    text: String,
}

impl SearchGroup {
    fn new(path: String, archive_line: usize) -> Self {
        Self {
            path,
            matches: 0,
            first_line: archive_line,
            last_line: archive_line,
            samples: Vec::new(),
            folded: HashMap::new(),
        }
    }

    fn record_match(&mut self, file_line: Option<usize>, content: &str, archive_line: usize) {
        self.matches += 1;
        self.first_line = self.first_line.min(archive_line);
        self.last_line = self.last_line.max(archive_line);
        let trimmed = content.trim();
        let snippet = short(trimmed, SEARCH_SNIPPET_BYTES);
        if let Some(&idx) = self.folded.get(&snippet) {
            let sample = &mut self.samples[idx];
            sample.count += 1;
            if let Some(ln) = file_line
                && sample.extra_line_nos.len() < 5
            {
                sample.extra_line_nos.push(ln);
            }
        } else if self.samples.len() < 8 {
            let idx = self.samples.len();
            self.folded.insert(snippet.clone(), idx);
            self.samples.push(SearchSample {
                line_no: file_line,
                extra_line_nos: Vec::new(),
                count: 1,
                text: snippet,
            });
        }
    }

    fn record_context(&mut self, archive_line: usize) {
        self.first_line = self.first_line.min(archive_line);
        self.last_line = self.last_line.max(archive_line);
    }
}

fn compact_flat_search_groups(
    text: &str,
    _numbered: bool,
    _has_col: bool,
    budget: usize,
) -> Option<String> {
    let mut groups: Vec<SearchGroup> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    let mut total_matches = 0usize;
    let mut unparsed = 0usize;
    let mut first_unparsed: Option<(usize, String)> = None;

    for (i, raw) in text.lines().enumerate() {
        let archive_line = i + 1;
        let clean = strip_ansi_cow(raw.trim_end_matches('\r'));
        let line = clean.as_ref();
        if line.trim().is_empty() || line == "--" {
            continue;
        }
        if let Some(path) = line
            .strip_prefix("Binary file ")
            .and_then(|rest| rest.strip_suffix(" matches"))
            && is_valid_search_path(path)
        {
            let idx = get_or_insert_group(&mut groups, &mut index, path, archive_line);
            groups[idx].record_match(None, "(binary file matches)", archive_line);
            total_matches += 1;
            continue;
        }
        if let Some(parsed) = parse_flat_search_line(line) {
            let idx = get_or_insert_group(&mut groups, &mut index, parsed.path, archive_line);
            if parsed.is_match {
                groups[idx].record_match(parsed.line_no, parsed.content, archive_line);
                total_matches += 1;
            } else {
                groups[idx].record_context(archive_line);
            }
        } else {
            unparsed += 1;
            first_unparsed.get_or_insert_with(|| (archive_line, clip(line)));
        }
    }

    render_search_groups(
        groups,
        total_matches,
        unparsed,
        first_unparsed,
        text.len(),
        budget,
    )
}

fn compact_heading_search_groups(text: &str, budget: usize) -> Option<String> {
    let mut groups: Vec<SearchGroup> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    let mut total_matches = 0usize;
    let mut current: Option<usize> = None;
    let mut expect_header = true;

    for (i, raw) in text.lines().enumerate() {
        let archive_line = i + 1;
        let clean = strip_ansi_cow(raw.trim_end_matches('\r'));
        let line = clean.as_ref();
        if line.trim().is_empty() {
            current = None;
            expect_header = true;
            continue;
        }
        if line == "--" {
            continue;
        }
        if expect_header {
            expect_header = false;
            if is_valid_search_path(line) {
                current = Some(get_or_insert_group(
                    &mut groups,
                    &mut index,
                    line,
                    archive_line,
                ));
            }
            continue;
        }
        if let Some(idx) = current {
            if let Some((ln, _, content)) = split_numbered_search_rest(line, ':') {
                groups[idx].record_match(Some(ln), content, archive_line);
                total_matches += 1;
            } else if split_numbered_search_rest(line, '-').is_some() {
                groups[idx].record_context(archive_line);
            }
        }
    }

    render_search_groups(groups, total_matches, 0, None, text.len(), budget)
}

fn get_or_insert_group(
    groups: &mut Vec<SearchGroup>,
    index: &mut HashMap<String, usize>,
    path: &str,
    archive_line: usize,
) -> usize {
    if let Some(&idx) = index.get(path) {
        return idx;
    }
    let idx = groups.len();
    index.insert(path.to_owned(), idx);
    groups.push(SearchGroup::new(path.to_owned(), archive_line));
    idx
}

fn render_search_groups(
    mut groups: Vec<SearchGroup>,
    total_matches: usize,
    unparsed: usize,
    first_unparsed: Option<(usize, String)>,
    raw_len: usize,
    budget: usize,
) -> Option<String> {
    groups.retain(|g| g.matches > 0);
    if groups.is_empty() || total_matches == 0 {
        return None;
    }
    groups.sort_by(|a, b| b.matches.cmp(&a.matches).then(a.path.cmp(&b.path)));
    let total_files = groups.len();

    // Collapse noise directories (`node_modules`, `target`, `.git`, etc.).
    let mut collapsed: BTreeMap<String, (usize, usize, usize, usize)> = BTreeMap::new();
    let mut active: Vec<SearchGroup> = Vec::with_capacity(groups.len());
    for g in groups {
        if let Some(prefix) = noise_prefix(&g.path, &[]) {
            let entry =
                collapsed
                    .entry(prefix.to_owned())
                    .or_insert((0, 0, g.first_line, g.last_line));
            entry.0 += 1;
            entry.1 += g.matches;
            entry.2 = entry.2.min(g.first_line);
            entry.3 = entry.3.max(g.last_line);
        } else {
            active.push(g);
        }
    }

    // Hoist deep shared directory prefix when all active files share >= 2 segments.
    let hoisted_prefix = if collapsed.is_empty() && active.len() >= 2 {
        let common = shared_dir_prefix(active.iter().map(|g| g.path.as_str()));
        let depth = common
            .split('/')
            .filter(|seg| !seg.is_empty() && *seg != ".")
            .count();
        (depth >= 2 && common.len() >= 10).then_some(common.to_owned())
    } else {
        None
    };

    let mut header = format!(
        "search: {} in {}",
        plural(total_matches, "match", "matches"),
        plural(total_files, "file", "files")
    );
    if let Some(prefix) = &hoisted_prefix {
        let _ = write!(header, ", under {prefix}");
    }
    header.push('\n');

    let mut tail = String::new();
    for (prefix, (files, matches, first, last)) in &collapsed {
        let span = format_l_span(*first, *last);
        let _ = writeln!(
            tail,
            "{prefix}/ {} in {} collapsed {span}",
            plural(*matches, "match", "matches"),
            plural(*files, "file", "files"),
        );
    }
    if let Some((line_no, snippet)) = first_unparsed {
        let _ = writeln!(
            tail,
            "{unparsed} other line(s), first: {snippet} [L{line_no}]"
        );
    }

    let room = budget.saturating_sub(header.len() + tail.len());
    if room < 32 {
        return None;
    }

    // Progressive tiers: 4 samples -> 2 samples -> 1 sample -> file counts only.
    for max_samples in [4usize, 2, 1, 0] {
        let mut body = String::with_capacity(room.min(raw_len));
        let mut fits_all = true;
        for g in &active {
            let entry = format_search_group_entry(g, hoisted_prefix.as_deref(), max_samples);
            if body.len() + entry.len() > room {
                fits_all = false;
                break;
            }
            body.push_str(&entry);
        }
        if fits_all {
            let mut out = String::with_capacity(header.len() + body.len() + tail.len());
            out.push_str(&header);
            out.push_str(&body);
            out.push_str(&tail);
            if out.len() <= budget && out.len() < raw_len {
                return Some(out);
            }
        }
    }

    // Overflow tier: show top files by match count + exact remainder summary.
    let overflow_reserve = 64usize;
    let body_room = room.saturating_sub(overflow_reserve);
    let mut body = String::with_capacity(body_room);
    let mut shown = 0usize;
    for g in &active {
        let entry = format_search_group_entry(g, hoisted_prefix.as_deref(), 0);
        if body.len() + entry.len() > body_room {
            break;
        }
        body.push_str(&entry);
        shown += 1;
    }
    if shown == 0 {
        return None;
    }
    let rest = &active[shown..];
    if !rest.is_empty() {
        let rem_matches: usize = rest.iter().map(|g| g.matches).sum();
        let _ = writeln!(
            body,
            "+{} ({})",
            plural(rest.len(), "more file", "more files"),
            plural(rem_matches, "match", "matches")
        );
    }
    let mut out = String::with_capacity(header.len() + body.len() + tail.len());
    out.push_str(&header);
    out.push_str(&body);
    out.push_str(&tail);
    (out.len() <= budget && out.len() < raw_len).then_some(out)
}

fn format_search_group_entry(
    g: &SearchGroup,
    hoisted_prefix: Option<&str>,
    max_samples: usize,
) -> String {
    let shown_path = hoisted_prefix
        .and_then(|p| g.path.strip_prefix(p))
        .unwrap_or(&g.path);
    let span = format_l_span(g.first_line, g.last_line);
    let mut out = format!("{shown_path} ({}) {span}\n", g.matches);
    if max_samples == 0 {
        return out;
    }
    let mut shown_matches = 0usize;
    for sample in g.samples.iter().take(max_samples) {
        shown_matches += sample.count;
        if sample.count >= 3 {
            if let Some(first_ln) = sample.line_no {
                let mut locs = format!("L{first_ln}");
                for ln in sample.extra_line_nos.iter().take(3) {
                    let _ = write!(locs, ",{ln}");
                }
                if sample.count > 1 + sample.extra_line_nos.len().min(3) {
                    let _ = write!(locs, ",…");
                }
                let _ = writeln!(out, "  {locs} (×{}): {}", sample.count, sample.text);
            } else {
                let _ = writeln!(out, "  (×{}): {}", sample.count, sample.text);
            }
        } else if let Some(ln) = sample.line_no {
            let _ = writeln!(out, "  {ln}: {}", sample.text);
        } else {
            let _ = writeln!(out, "  {}", sample.text);
        }
    }
    if g.matches > shown_matches {
        let _ = writeln!(out, "  +{} more", g.matches - shown_matches);
    }
    out
}

fn shared_dir_prefix<'a>(mut paths: impl Iterator<Item = &'a str>) -> &'a str {
    fn dir_of(p: &str) -> &str {
        p.rfind('/').map_or("", |i| &p[..=i])
    }
    let Some(first) = paths.next() else {
        return "";
    };
    let mut common = dir_of(first);
    for path in paths {
        let dir = dir_of(path);
        let shared = common
            .bytes()
            .zip(dir.bytes())
            .take_while(|(a, b)| a == b)
            .count();
        let cut = common[..common.floor_char_boundary(shared)]
            .rfind('/')
            .map_or(0, |i| i + 1);
        common = &common[..cut];
        if common.is_empty() {
            break;
        }
    }
    common
}

fn format_l_span(first: usize, last: usize) -> String {
    if first == last {
        format!("[L{first}]")
    } else {
        format!("[L{first}-L{last}]")
    }
}

// ---------------------------------------------------------------------------
// 4. Listing classification (`ls -l`, `tree`, `find`/`fd`/`Glob`)

#[derive(Clone, Copy, PartialEq, Eq)]
enum ListingKind {
    LsSingle,
    LsRecursive,
    Tree,
    Paths,
}

fn detect_listing_kind(text: &str) -> Option<ListingKind> {
    let mut non_empty = 0usize;
    let mut ls_long = 0usize;
    let mut ls_total = 0usize;
    let mut ls_sections = 0usize;
    let mut tree_entries = 0usize;
    let mut tree_count_line = 0usize;
    let mut first_line_clean_root = false;

    let mut valid_paths = 0usize;
    let mut structured_paths = 0usize;
    let mut flat_ext_or_dir = 0usize;
    let mut unique_paths: HashSet<String> = HashSet::new();

    let mut prev_blank = true;

    for raw in text.lines() {
        let clean = strip_ansi_cow(raw.trim_end_matches('\r'));
        let line = clean.as_ref();
        if line.trim().is_empty() {
            prev_blank = true;
            continue;
        }
        non_empty += 1;
        if non_empty == 1 && is_clean_tree_root(line) {
            first_line_clean_root = true;
        }

        // `ls -l` signals
        if LS_LONG_ROW_RE.is_match(line) {
            ls_long += 1;
            prev_blank = false;
            continue;
        }
        if line
            .strip_prefix("total ")
            .is_some_and(|rest| !rest.is_empty() && !rest.contains(' '))
        {
            ls_total += 1;
            prev_blank = false;
            continue;
        }
        if prev_blank
            && let Some(dir) = line.strip_suffix(':')
            && !dir.is_empty()
            && is_clean_tree_root(dir)
        {
            ls_sections += 1;
            prev_blank = false;
            continue;
        }
        prev_blank = false;

        // `tree` signals
        if is_tree_branch_line(line) {
            tree_entries += 1;
            continue;
        }
        if is_tree_summary_line(line) {
            tree_count_line += 1;
            continue;
        }

        // Plain path listing signals (`find`, `fd`, `Glob`, `git ls-files`, `rg --files`)
        if let Some(has_slash) = classify_listing_path(line) {
            valid_paths += 1;
            if has_slash {
                structured_paths += 1;
            } else {
                flat_ext_or_dir += 1;
            }
            unique_paths.insert(line.to_owned());
        }
    }

    if ls_long >= MIN_LS_LONG_LINES
        && (ls_long + ls_total + ls_sections).saturating_mul(100) >= non_empty.saturating_mul(85)
    {
        return Some(if ls_sections >= 2 {
            ListingKind::LsRecursive
        } else {
            ListingKind::LsSingle
        });
    }

    if first_line_clean_root
        && tree_entries >= MIN_TREE_LINES
        && (tree_entries + 1 + tree_count_line).saturating_mul(100) >= non_empty.saturating_mul(90)
    {
        return Some(ListingKind::Tree);
    }

    if non_empty >= MIN_PATH_LISTING_LINES
        && valid_paths.saturating_mul(100) >= non_empty.saturating_mul(85)
        && unique_paths.len().saturating_mul(100) >= valid_paths.saturating_mul(80)
        && (structured_paths.saturating_mul(100) >= valid_paths.saturating_mul(60)
            || flat_ext_or_dir.saturating_mul(100) >= valid_paths.saturating_mul(85))
    {
        return Some(ListingKind::Paths);
    }

    None
}

fn is_clean_tree_root(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.len() > 300 || trimmed.contains(['\t', '\0']) {
        return false;
    }
    if trimmed == "." || trimmed == "./" || trimmed == "/" {
        return true;
    }
    !trimmed.contains("://")
        && !trimmed.contains(": ")
        && !trimmed.ends_with(['.', ',', ';', '!', '?'])
        && trimmed.split_whitespace().count() == 1
}

fn is_tree_branch_line(line: &str) -> bool {
    line.contains("├── ")
        || line.contains("└── ")
        || line.contains("|-- ")
        || line.contains("`-- ")
        || line.contains("+-- ")
        || line.contains("\\-- ")
}

fn is_tree_summary_line(line: &str) -> bool {
    let digits = line.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return false;
    }
    let rest = &line[digits..];
    rest.starts_with(" directories") || rest.starts_with(" directory")
}

/// Returns `Some(true)` for a clean multi-segment path containing `/` (or `\`),
/// `Some(false)` for a clean single-segment filename with a known extension or
/// trailing `/`, and `None` for anything resembling prose, code, logs, URLs, or
/// YAML/JSON key-value lines.
fn classify_listing_path(line: &str) -> Option<bool> {
    if line.is_empty() || line.len() > 512 {
        return None;
    }
    if line.starts_with(char::is_whitespace) || line.ends_with(char::is_whitespace) {
        return None;
    }
    if line.starts_with(['-', '#', '*', '>', '+', '"', '\'', '{', '[']) {
        return None;
    }
    if line.ends_with(['.', ',', ';', ':', '!', '?']) && line != "." && line != ".." {
        return None;
    }
    if line.contains("://")
        || line.contains("//")
        || line.contains(": ")
        || line.contains(", ")
        || line.contains("->")
        || line.contains("=>")
        || line.contains("::")
        || line.contains("/*")
        || line.contains("*/")
    {
        return None;
    }

    let check = if is_windows_drive_prefix(line) {
        &line[2..]
    } else {
        line
    };
    if check.bytes().any(|b| {
        b < 0x20
            || b == 0x7f
            || matches!(
                b,
                b'\t'
                    | b':'
                    | b';'
                    | b'='
                    | b'<'
                    | b'>'
                    | b'"'
                    | b'\''
                    | b'`'
                    | b'|'
                    | b'&'
                    | b'$'
                    | b'!'
                    | b'?'
                    | b'*'
                    | b'#'
                    | b'{'
                    | b'}'
            )
    }) {
        return None;
    }

    // Reject multi-word prose sentences; allow at most one internal space only
    // inside an explicit `/` path with a valid extension.
    let spaces = check.bytes().filter(|&b| b == b' ').count();
    let trimmed_slash = check.trim_end_matches(['/', '\\']);
    let has_slash = trimmed_slash.contains(['/', '\\']);
    if spaces > 0 {
        if !has_slash || spaces > 1 {
            return None;
        }
        let last = trimmed_slash.rsplit(['/', '\\']).next().unwrap_or("");
        if !has_plausible_filename(last, false) {
            return None;
        }
        return Some(true);
    }

    if has_slash {
        let last = trimmed_slash.rsplit(['/', '\\']).next().unwrap_or("");
        if last.is_empty() {
            return None;
        }
        return Some(true);
    }

    // Single-segment entry: must end with `/` (directory) or have a known file extension.
    if check.ends_with(['/', '\\']) || has_plausible_filename(check, true) {
        return Some(false);
    }

    None
}

// ---------------------------------------------------------------------------
// 5. Dependency tree / graph command-hint & strict content classification

enum DeptreeCmdHint {
    Supported(Vec<String>),
    ExplicitMachineMode,
    Unknown,
}

fn classify_deptree_cmd_hint(cmd: &str) -> DeptreeCmdHint {
    let Some(words) = extract_final_simple_command(cmd, 0) else {
        return DeptreeCmdHint::Unknown;
    };
    let refs: Vec<&str> = words.iter().map(String::as_str).collect();
    if justless_views::deptree::is_supported(&refs) {
        return DeptreeCmdHint::Supported(words);
    }
    if is_rejected_deptree_command(&refs) {
        return DeptreeCmdHint::ExplicitMachineMode;
    }
    DeptreeCmdHint::Unknown
}

fn extract_final_simple_command(cmd: &str, depth: usize) -> Option<Vec<String>> {
    if depth > 1 || cmd.trim().is_empty() {
        return None;
    }
    // Reject commands with unquoted pipes or non-stderr redirections so we never
    // apply a raw deptree profile to piped/filtered output.
    let mut segments: Vec<&str> = Vec::new();
    let mut start = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let bytes = cmd.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if escaped {
            escaped = false;
            i += 1;
            continue;
        }
        if in_single {
            if b == b'\'' {
                in_single = false;
            }
            i += 1;
            continue;
        }
        if in_double {
            if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_double = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'\\' => escaped = true,
            b'\'' => in_single = true,
            b'"' => in_double = true,
            b'|' => return None,
            b'>' => {
                let rest = &cmd[i + 1..];
                let harmless = rest.starts_with("&1")
                    || rest.starts_with("&2")
                    || rest.trim_start().starts_with("/dev/null");
                if !harmless {
                    return None;
                }
            }
            b';' | b'\n' => {
                let seg = cmd[start..i].trim();
                if !seg.is_empty() {
                    segments.push(seg);
                }
                start = i + 1;
            }
            b'&' if bytes.get(i + 1) == Some(&b'&') => {
                let seg = cmd[start..i].trim();
                if !seg.is_empty() {
                    segments.push(seg);
                }
                i += 1;
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    let tail = cmd[start..].trim();
    if !tail.is_empty() {
        segments.push(tail);
    }
    let last = *segments.last()?;
    let mut tokens = shlex::split(last)?;
    if tokens.is_empty() {
        return None;
    }

    // Unwrap one level of `bash -lc "..."` / `sh -c "..."`.
    let base = Path::new(&tokens[0])
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(&tokens[0])
        .to_ascii_lowercase();
    if matches!(base.as_str(), "sh" | "bash" | "zsh" | "dash") && tokens.len() >= 3 {
        for idx in 1..tokens.len() - 1 {
            let flag = tokens[idx].as_str();
            if matches!(flag, "-c" | "-lc" | "-cl") {
                return extract_final_simple_command(&tokens[idx + 1], depth + 1);
            }
        }
    }

    // Strip harmless trailing stderr redirection tokens like `2>&1`.
    while let Some(tok) = tokens.last() {
        if matches!(tok.as_str(), "2>&1" | "1>&2" | "2>/dev/null" | ">/dev/null") {
            tokens.pop();
        } else {
            break;
        }
    }
    (!tokens.is_empty()).then_some(tokens)
}

fn is_rejected_deptree_command(words: &[&str]) -> bool {
    let tail = skip_leading_cmd_wrappers(words);
    let Some((&prog_raw, rest)) = tail.split_first() else {
        return false;
    };
    let prog = normalized_prog_name(prog_raw);

    match prog.as_str() {
        "cargo" => matches!(cargo_subcommand_args(rest), ["tree", ..]),
        "npm" | "pnpm" | "yarn" => rest.iter().any(|&a| matches!(a, "ls" | "list")),
        "pipdeptree" => true,
        "python" | "python3" => matches!(rest, ["-m", "pipdeptree", ..]),
        "uv" => rest.contains(&"tree"),
        "poetry" => rest.contains(&"show") && rest.iter().any(|&a| a == "--tree" || a == "-t"),
        "composer" | "composer.phar" => {
            rest.contains(&"show") && rest.iter().any(|&a| a == "--tree" || a.starts_with("-t"))
        }
        "mix" => rest.contains(&"deps.tree"),
        "swift" => rest.contains(&"package") && rest.contains(&"show-dependencies"),
        "dotnet" => rest.contains(&"list") && rest.contains(&"package"),
        "dart" | "flutter" => rest.contains(&"pub") && rest.contains(&"deps"),
        "go" => rest.windows(2).any(|w| w == ["mod", "graph"]),
        "mvn" | "mvnw" | "mvnd" => rest.iter().any(|&a| a.contains("dependency:tree")),
        "gradle" | "gradlew" => rest
            .iter()
            .any(|&a| a == "dependencies" || a.ends_with(":dependencies")),
        _ => false,
    }
}

/// Mirrors `justless_views::deptree::split_tree_prefix` for fail-closed
/// content-based detection in proxy live-zone compaction.
fn split_deptree_branch(line: &str) -> Option<(usize, &str, bool)> {
    let mut char_col = 0usize;
    let mut byte_pos = 0usize;
    for (idx, ch) in line.char_indices() {
        if matches!(ch, ' ' | '│' | '|') {
            if ch == '|' && ascii_deptree_branch_len(&line[idx..]).is_some() {
                byte_pos = idx;
                break;
            }
            char_col += 1;
            byte_pos = idx + ch.len_utf8();
        } else {
            byte_pos = idx;
            break;
        }
    }
    let tail = &line[byte_pos..];
    if tail.is_empty() {
        return None;
    }
    if let Some((len, single_dash)) = utf8_deptree_branch_len(tail) {
        return Some((char_col, &tail[len..], single_dash));
    }
    if let Some(len) = ascii_deptree_branch_len(tail) {
        return Some((char_col, &tail[len..], false));
    }
    None
}

fn utf8_deptree_branch_len(s: &str) -> Option<(usize, bool)> {
    let mut chars = s.char_indices();
    let (_, first) = chars.next()?;
    if !matches!(first, '├' | '└') {
        return None;
    }
    let mut dashes = 0usize;
    let mut saw_tee = false;
    for (idx, ch) in chars {
        match ch {
            '─' if !saw_tee && dashes < 4 => dashes += 1,
            '┬' if dashes >= 1 && !saw_tee => saw_tee = true,
            ' ' if dashes >= 1 => return Some((idx + 1, dashes == 1 && !saw_tee)),
            _ => return None,
        }
    }
    None
}

fn ascii_deptree_branch_len(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let first = *bytes.first()?;
    if !matches!(first, b'+' | b'|' | b'`' | b'\\' | b'\'') {
        return None;
    }
    let mut dashes = 0usize;
    let mut i = 1;
    while i < bytes.len() && bytes[i] == b'-' && dashes < 4 {
        dashes += 1;
        i += 1;
    }
    let min_dashes = if first == b'\'' { 2 } else { 1 };
    if dashes >= min_dashes && bytes.get(i) == Some(&b' ') {
        Some(i + 1)
    } else {
        None
    }
}

fn is_pkg_ident(s: &str) -> bool {
    !s.is_empty()
        && s.as_bytes()[0].is_ascii_alphanumeric()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn is_v_prefixed_ver(s: &str) -> bool {
    let Some(rest) = s.strip_prefix('v') else {
        return false;
    };
    rest.as_bytes().first().is_some_and(u8::is_ascii_digit)
        && rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+' | b'_' | b'!'))
}

fn is_bare_semver_tok(s: &str) -> bool {
    let first = s.as_bytes().first().copied().unwrap_or(0);
    first.is_ascii_digit()
        && s.contains('.')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+' | b'_'))
}

fn looks_like_js_at_pkg(s: &str) -> bool {
    let tok = s.split_whitespace().next().unwrap_or("");
    if tok.is_empty() || tok.contains('<') || tok.contains('>') {
        return false;
    }
    let search_start = if let Some(rest) = tok.strip_prefix('@') {
        let Some(slash) = rest.find('/') else {
            return false;
        };
        slash + 2
    } else {
        0
    };
    let Some(rel) = tok[search_start..].find('@') else {
        return false;
    };
    let name = &tok[..search_start + rel];
    let ver = &tok[search_start + rel + 1..];
    if name.is_empty() || ver.is_empty() {
        return false;
    }
    let valid_ver = ver.as_bytes()[0].is_ascii_digit()
        || ver.starts_with("npm:")
        || ver.starts_with("workspace:")
        || ver.starts_with("file:")
        || ver.starts_with("git+")
        || ver.starts_with('^')
        || ver.starts_with('~');
    if !valid_ver {
        return false;
    }
    if let Some(scoped) = name.strip_prefix('@') {
        scoped
            .split_once('/')
            .is_some_and(|(sc, pkg)| is_pkg_ident(sc) && is_pkg_ident(pkg))
    } else {
        is_pkg_ident(name)
    }
}

fn looks_like_maven_coord(raw: &str) -> bool {
    let s = raw.trim().trim_start_matches('(');
    let first = s.split_whitespace().next().unwrap_or("");
    let first = first.trim_end_matches(')');
    if first.is_empty() || first.contains('/') || first.contains("://") {
        return false;
    }
    let parts: Vec<&str> = first.split(':').collect();
    (4..=6).contains(&parts.len()) && parts.iter().all(|p| !p.is_empty())
}

fn looks_like_gradle_node(raw: &str) -> bool {
    let s = raw.trim();
    if s.starts_with("project :") {
        return true;
    }
    let lhs = s.split(" -> ").next().unwrap_or(s).trim();
    let first = lhs.split_whitespace().next().unwrap_or("");
    if first.contains('/') || first.contains("://") {
        return false;
    }
    let parts: Vec<&str> = first.split(':').collect();
    (2..=3).contains(&parts.len()) && parts.iter().all(|p| !p.is_empty())
}

fn looks_like_composer_vendor_pkg(tok: &str) -> bool {
    let Some((vendor, pkg)) = tok.split_once('/') else {
        return false;
    };
    !vendor.starts_with('@') && !pkg.contains('/') && is_pkg_ident(vendor) && is_pkg_ident(pkg)
}

fn looks_like_constraint_tok(tok: &str) -> bool {
    tok == "*"
        || tok.starts_with(">=")
        || tok.starts_with("<=")
        || tok.starts_with("!=")
        || tok.starts_with("==")
        || tok.starts_with('^')
        || tok.starts_with('~')
        || tok.starts_with('>')
        || tok.starts_with('<')
        || tok.starts_with("git+")
}

fn looks_like_cargo_or_uv_v_node(raw: &str) -> (bool, bool) {
    let mut parts = raw.split_whitespace();
    let Some(name) = parts.next() else {
        return (false, false);
    };
    let Some(second) = parts.next() else {
        return (false, false);
    };
    if second == "feature" && parts.next().is_some_and(|f| f.starts_with('"')) {
        return (is_pkg_ident(name), false);
    }
    if !is_v_prefixed_ver(second) {
        return (false, false);
    }
    if let Some((base, rest)) = name.split_once('[') {
        let uv_extra = rest.ends_with(']') && is_pkg_ident(base);
        return (uv_extra, uv_extra);
    }
    (is_pkg_ident(name), false)
}

fn looks_like_go_mod_edge(trimmed: &str) -> Option<bool> {
    let mut parts = trimmed.split_whitespace();
    let p = parts.next()?;
    let c = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let valid_tok = |tok: &str| -> Option<bool> {
        if tok.is_empty()
            || tok.bytes().any(|b| {
                matches!(
                    b,
                    b'{' | b'}' | b'[' | b']' | b'"' | b'\'' | b',' | b';' | b'=' | b':'
                )
            })
        {
            return None;
        }
        let (path, ver) = match tok.split_once('@') {
            Some((pa, ve)) if !pa.is_empty() && !ve.is_empty() => (pa, Some(ve)),
            Some(_) => return None,
            None => (tok, None),
        };
        if !path.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'-' | b'_' | b'~' | b'+')
        }) {
            return None;
        }
        let is_go_mod_path = (path.contains('/') && path.contains('.'))
            || matches!(path, "go" | "toolchain")
            || path.contains('/');
        if !is_go_mod_path {
            return None;
        }
        let has_go_ver = ver.is_some_and(|v| {
            (v.starts_with('v') && v.as_bytes().get(1).is_some_and(u8::is_ascii_digit))
                || (matches!(path, "go" | "toolchain")
                    && (v.as_bytes()[0].is_ascii_digit() || v.starts_with("go")))
        });
        Some(has_go_ver)
    };
    let pv = valid_tok(p)?;
    let cv = valid_tok(c)?;
    Some(pv || cv)
}

fn detect_deptree_candidates(text: &str) -> Vec<(&'static str, &'static [&'static str])> {
    let mut non_empty = 0usize;
    let mut tree_branches = 0usize;

    let mut dotnet_project_hdr = 0usize;
    let mut dotnet_tfm_hdr = 0usize;
    let mut dotnet_table_hdr = 0usize;
    let mut dotnet_rows = 0usize;

    let mut mvn_branches = 0usize;
    let mut gradle_branches = 0usize;
    let mut swift_angle_branches = 0usize;
    let mut mix_branches = 0usize;

    let mut pub_sdk_dart = false;
    let mut pub_sdk_flutter = false;
    let mut pub_sections = 0usize;
    let mut pub_semver_branches = 0usize;

    let mut pip_eq_roots = 0usize;
    let mut pip_forward_children = 0usize;
    let mut pip_reverse_children = 0usize;
    let mut pip_dash_eq_children = 0usize;

    let mut composer_vendor_roots = 0usize;
    let mut composer_vendor_branches = 0usize;

    let mut cargo_v_roots = 0usize;
    let mut cargo_v_root_versions: HashMap<String, HashSet<String>> = HashMap::new();
    let mut cargo_v_branches = 0usize;
    let mut cargo_depth_lines = 0usize;
    let mut cargo_specific = false;
    let mut uv_specific = false;
    let mut uv_invert = false;

    let mut js_at_branches = 0usize;
    let mut js_root_path = false;
    let mut pnpm_sections = 0usize;
    let mut pnpm_section_deps = 0usize;
    let mut in_pnpm_section = false;
    let mut pnpm_legend = false;
    let mut yarn_banner = false;
    let mut yarn_single_dash_at = 0usize;

    let mut poetry_roots = 0usize;
    let mut poetry_constraint_branches = 0usize;
    let mut poetry_semver_branches = 0usize;

    let mut go_mod_lines = 0usize;
    let mut go_mod_versioned = 0usize;
    let mut non_go_mod_lines = 0usize;

    for raw in text.lines() {
        let clean = strip_ansi_cow(raw.trim_end_matches('\r'));
        let line = clean.as_ref();
        let trimmed = line.trim();
        if trimmed.is_empty() {
            in_pnpm_section = false;
            continue;
        }
        non_empty += 1;
        if non_empty > 512 {
            break;
        }

        // Go mod graph check on every non-`go: ` line.
        if !trimmed.starts_with("go: ") {
            if let Some(versioned) = looks_like_go_mod_edge(trimmed) {
                go_mod_lines += 1;
                if versioned {
                    go_mod_versioned += 1;
                }
            } else {
                non_go_mod_lines += 1;
            }
        }

        // Dotnet list package signals.
        if let Some(rest) = trimmed.strip_prefix("Project ")
            && matches!(rest.as_bytes().first(), Some(b'\'' | b'`' | b'"'))
            && rest.contains(" has ")
        {
            dotnet_project_hdr += 1;
            continue;
        }
        if trimmed.starts_with('[')
            && trimmed.ends_with("]:")
            && !trimmed.contains(char::is_whitespace)
        {
            dotnet_tfm_hdr += 1;
            continue;
        }
        if (trimmed.starts_with("Top-level Package") || trimmed.starts_with("Transitive Package"))
            && trimmed.contains("Resolved")
        {
            dotnet_table_hdr += 1;
            continue;
        }
        if trimmed.starts_with("> ") {
            dotnet_rows += 1;
            continue;
        }

        // Dart / Flutter pub SDK banners and section headers.
        if let Some(ver) = trimmed.strip_prefix("Flutter SDK ")
            && ver.as_bytes().first().is_some_and(u8::is_ascii_digit)
        {
            pub_sdk_flutter = true;
            continue;
        }
        if let Some(ver) = trimmed.strip_prefix("Dart SDK ")
            && ver.as_bytes().first().is_some_and(u8::is_ascii_digit)
        {
            pub_sdk_dart = true;
            continue;
        }
        if matches!(
            trimmed,
            "dev dependencies:"
                | "dev_dependencies:"
                | "transitive dependencies:"
                | "dependency overrides:"
                | "dependency_overrides:"
        ) {
            pub_sections += 1;
            continue;
        }

        // Cargo / uv banners & section markers.
        if matches!(
            trimmed,
            "[build-dependencies]" | "[dev-dependencies]" | "[dependencies]"
        ) {
            cargo_specific = true;
            continue;
        }
        if trimmed.starts_with("(*) Package tree already displayed")
            || trimmed.starts_with("Using Python ")
            || trimmed.starts_with("Resolved ")
        {
            uv_specific = true;
            continue;
        }

        // JS banners & pnpm section headers.
        if trimmed.starts_with("yarn list v") {
            yarn_banner = true;
            continue;
        }
        if trimmed.starts_with("Legend:") {
            pnpm_legend = true;
            continue;
        }
        if matches!(
            trimmed,
            "dependencies:"
                | "devDependencies:"
                | "optionalDependencies:"
                | "peerDependencies:"
                | "unsavedDependencies:"
        ) {
            pnpm_sections += 1;
            in_pnpm_section = true;
            continue;
        }

        // Legacy `pipdeptree` indented `- ` children.
        if line.starts_with("  ")
            && let Some(rest) = trimmed.strip_prefix("- ")
        {
            if rest.contains("[required:") && rest.contains("installed:") {
                pip_forward_children += 1;
            } else if rest.contains("==") && rest.contains("[requires:") {
                pip_reverse_children += 1;
            } else if let Some((n, v)) = rest.split_once("==")
                && is_pkg_ident(n)
                && !v.is_empty()
                && !v.contains(' ')
            {
                pip_dash_eq_children += 1;
            }
            continue;
        }

        // Branch lines (optionally prefixed with Maven `[INFO] `).
        let maybe_mvn = line.strip_prefix("[INFO] ");
        let branch_line = maybe_mvn.unwrap_or(line);
        if let Some((_, rest, single_dash)) = split_deptree_branch(branch_line) {
            tree_branches += 1;
            let node = rest.trim();

            if looks_like_maven_coord(node) {
                mvn_branches += 1;
            }
            if maybe_mvn.is_none()
                && (branch_line.contains("+--- ") || branch_line.contains("\\--- "))
                && looks_like_gradle_node(node)
            {
                gradle_branches += 1;
            }
            if let Some((before, after)) = node.split_once('<')
                && after.ends_with('>')
                && !before.trim().is_empty()
                && is_pkg_ident(before.trim())
            {
                swift_angle_branches += 1;
            }
            if node.contains("(Hex package)")
                || node.contains(" ~> ")
                || node.ends_with(" * override")
                || node.ends_with(" (override)")
            {
                mix_branches += 1;
            }
            if node.contains("[required:") && node.contains("installed:") {
                pip_forward_children += 1;
            } else if node.contains("==") && node.contains("[requires:") {
                pip_reverse_children += 1;
            }
            if node.contains("(proc-macro)") || node.contains(" feature \"") {
                cargo_specific = true;
            }
            if node.contains("(group:")
                || node.contains("(extra:")
                || node.contains("(editable)")
                || node.contains("[required:")
                || node.contains("[requires:")
            {
                let (is_v, _) = looks_like_cargo_or_uv_v_node(node);
                if is_v {
                    uv_specific = true;
                    if node.contains("[requires:") {
                        uv_invert = true;
                    }
                }
            }
            let (is_v_node, is_uv_extra) = looks_like_cargo_or_uv_v_node(node);
            if is_v_node {
                cargo_v_branches += 1;
                if is_uv_extra {
                    uv_specific = true;
                }
            }
            if looks_like_js_at_pkg(node)
                || node.starts_with("UNMET DEPENDENCY ")
                || node.starts_with("UNMET PEER DEPENDENCY ")
            {
                js_at_branches += 1;
                if single_dash {
                    yarn_single_dash_at += 1;
                }
            }
            let mut node_parts = node.split_whitespace();
            if let Some(first) = node_parts.next() {
                if let Some(second) = node_parts.next() {
                    if looks_like_composer_vendor_pkg(first)
                        && (looks_like_constraint_tok(second)
                            || is_bare_semver_tok(second)
                            || is_v_prefixed_ver(second))
                    {
                        composer_vendor_branches += 1;
                    } else if is_pkg_ident(first) {
                        if looks_like_constraint_tok(second) {
                            poetry_constraint_branches += 1;
                        } else if is_bare_semver_tok(second) {
                            pub_semver_branches += 1;
                            poetry_semver_branches += 1;
                        }
                    }
                } else if let Some(stem) = first.strip_suffix("...")
                    && is_pkg_ident(stem)
                {
                    pub_semver_branches += 1;
                }
            }
            continue;
        }

        // `cargo tree --prefix depth` lines (`0my-app v0.1.0`, `1serde v1.0.215`).
        if !line.starts_with(' ') {
            let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
            if (1..=3).contains(&digits) {
                let after = &trimmed[digits..];
                if !after.starts_with(' ') && looks_like_cargo_or_uv_v_node(after).0 {
                    cargo_depth_lines += 1;
                    cargo_specific = true;
                    continue;
                }
            }
        }

        // Column-0 root lines.
        if !line.starts_with(' ') {
            if let Some((n, v)) = trimmed.split_once("==")
                && is_pkg_ident(n)
                && !v.is_empty()
                && !v.contains(' ')
            {
                pip_eq_roots += 1;
                continue;
            }
            let (is_v_root, is_uv_extra) = looks_like_cargo_or_uv_v_node(trimmed);
            if is_v_root {
                cargo_v_roots += 1;
                if is_uv_extra {
                    uv_specific = true;
                }
                let mut parts = trimmed.split_whitespace();
                if let (Some(n), Some(v)) = (parts.next(), parts.next()) {
                    cargo_v_root_versions
                        .entry(n.to_owned())
                        .or_default()
                        .insert(v.to_owned());
                }
                continue;
            }
            let mut parts = trimmed.split_whitespace();
            if let Some(first) = parts.next() {
                let second = parts.next();
                if looks_like_js_at_pkg(first)
                    && second.is_some_and(|p| {
                        p.starts_with('/')
                            || p.starts_with("./")
                            || p.starts_with("../")
                            || p == "(PRIVATE)"
                    })
                {
                    js_root_path = true;
                    continue;
                }
                if let Some(sec) = second {
                    if in_pnpm_section
                        && (is_pkg_ident(first) || first.starts_with('@') && first.contains('/'))
                        && (is_bare_semver_tok(sec) || sec.starts_with("link:"))
                    {
                        pnpm_section_deps += 1;
                        continue;
                    }
                    if looks_like_composer_vendor_pkg(first)
                        && (is_v_prefixed_ver(sec) || is_bare_semver_tok(sec))
                    {
                        composer_vendor_roots += 1;
                        continue;
                    }
                    if is_pkg_ident(first) && is_bare_semver_tok(sec) {
                        poetry_roots += 1;
                        continue;
                    }
                }
            }
        }
    }

    let mut out: Vec<(&'static str, &'static [&'static str])> = Vec::new();

    if dotnet_project_hdr >= 1 && dotnet_tfm_hdr >= 1 && dotnet_table_hdr >= 1 && dotnet_rows >= 3 {
        out.push(("dotnet", &["list", "package"]));
    }
    if mvn_branches >= 3 {
        out.push(("mvn", &["dependency:tree"]));
    }
    if gradle_branches >= 3 {
        out.push(("gradle", &["dependencies"]));
    }
    if swift_angle_branches >= 3 {
        out.push(("swift", &["package", "show-dependencies"]));
    }
    if mix_branches >= 3 {
        out.push(("mix", &["deps.tree"]));
    }
    if (pub_sdk_flutter || pub_sdk_dart || pub_sections >= 1)
        && (tree_branches >= 3 || pub_semver_branches >= 3)
    {
        if pub_sdk_flutter {
            out.push(("flutter", &["pub", "deps"]));
        } else {
            out.push(("dart", &["pub", "deps"]));
        }
    }
    if pip_eq_roots >= 1
        && (pip_forward_children >= 2
            || pip_reverse_children >= 2
            || (pip_dash_eq_children >= 3 && pip_eq_roots >= 2))
    {
        if pip_reverse_children > pip_forward_children {
            out.push(("pipdeptree", &["-r"]));
        } else {
            out.push(("pipdeptree", &[]));
        }
    }
    if composer_vendor_branches >= 3 && composer_vendor_roots >= 1 {
        out.push(("composer", &["show", "--tree"]));
    }
    if cargo_v_branches >= 3 || cargo_depth_lines >= 4 {
        let has_dup_roots = cargo_v_root_versions.values().any(|vers| vers.len() >= 2);
        if uv_specific && !cargo_specific {
            if uv_invert {
                out.push(("uv", &["tree", "--invert"]));
            } else if cargo_v_roots >= 2 {
                out.push(("uv", &["pip", "tree"]));
                out.push(("uv", &["tree"]));
            } else {
                out.push(("uv", &["tree"]));
                out.push(("uv", &["pip", "tree"]));
            }
        } else {
            if has_dup_roots {
                out.push(("cargo", &["tree", "-d"]));
            }
            out.push(("cargo", &["tree"]));
            out.push(("uv", &["tree"]));
        }
    }
    if (pnpm_sections >= 1 || pnpm_legend)
        && (tree_branches >= 2 || js_at_branches >= 2 || (js_root_path && pnpm_section_deps >= 6))
    {
        out.push(("pnpm", &["list"]));
    }
    if (yarn_banner || yarn_single_dash_at >= 3) && (js_at_branches >= 3 || tree_branches >= 3) {
        out.push(("yarn", &["list"]));
    }
    if js_at_branches >= 3 {
        out.push(("npm", &["ls"]));
        out.push(("yarn", &["list"]));
    }
    if poetry_roots >= 1
        && (poetry_constraint_branches >= 2
            || (poetry_semver_branches >= 3
                && !pub_sdk_dart
                && !pub_sdk_flutter
                && pub_sections == 0
                && pnpm_sections == 0))
    {
        out.push(("poetry", &["show", "--tree"]));
    }
    if go_mod_lines >= 12
        && non_go_mod_lines == 0
        && go_mod_versioned.saturating_mul(100) >= go_mod_lines.saturating_mul(80)
    {
        out.push(("go", &["mod", "graph"]));
    }

    out
}

// ---------------------------------------------------------------------------
// 6. Cloud / Kubernetes / IaC views (`justless_views::cloud_views`)

enum CloudCmdHint {
    Supported(Vec<String>),
    ExplicitMachineMode,
    Unknown,
}

fn wrapper_prog_name(raw: &str) -> &str {
    if !raw.as_bytes().iter().any(|&b| b == b'/' || b == b'\\') {
        return raw;
    }
    let path = Path::new(raw);
    if path.is_absolute() {
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(raw)
    } else {
        raw
    }
}

fn is_safe_runner_name(value: &str) -> bool {
    !value.is_empty()
        && !value.starts_with('-')
        && !value.contains("..")
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

fn is_local_runner_dir(arg: &str) -> bool {
    !arg.is_empty()
        && !arg.starts_with('-')
        && !arg.starts_with(['/', '\\', '~'])
        && !arg.contains(['$', '\\'])
        && arg.as_bytes().get(1) != Some(&b':')
        && !Path::new(arg).components().any(|c| {
            matches!(
                c,
                std::path::Component::ParentDir
                    | std::path::Component::RootDir
                    | std::path::Component::Prefix(_)
            )
        })
}

/// Safe `mise exec` / `mise x` unwrapping matching `justless_shell::wrappers::mise_exec_rest`:
/// allows only `-q`/`--quiet` and local `-C`/`--cd`/`--cd=`, requires `--`, and rejects
/// `tool@version` specs (e.g. `mise exec python@3.12 --`), `-E`/`--env`, non-local paths,
/// missing `--`, and unknown flags.
fn mise_exec_rest<'a>(mut args: &'a [&'a str]) -> Option<&'a [&'a str]> {
    let mut saw_sep = false;
    while let Some((&word, rest)) = args.split_first() {
        match word {
            "--" => {
                args = rest;
                saw_sep = true;
                break;
            }
            "-q" | "--quiet" => args = rest,
            "-C" | "--cd" => {
                let (&value, tail) = rest.split_first()?;
                if !is_local_runner_dir(value) {
                    return None;
                }
                args = tail;
            }
            _ if word.starts_with("--cd=") => {
                let (_, value) = word.split_once('=')?;
                if !is_local_runner_dir(value) {
                    return None;
                }
                args = rest;
            }
            _ => return None,
        }
    }
    (saw_sep && !args.is_empty() && !args[0].is_empty() && !args[0].starts_with('-'))
        .then_some(args)
}

/// Safe `volta run` unwrapping matching `justless_shell::wrappers::volta_run_rest`:
/// allows only `--bundled-npm`, `--no-yarn`, `--quiet`, `--verbose`, and safe
/// `--node`/`--npm`/`--yarn`/`--pnpm` selectors; rejects `--env`/`--env=`,
/// unsafe paths, help, and unknown flags.
fn volta_run_rest<'a>(mut args: &'a [&'a str]) -> Option<&'a [&'a str]> {
    while let Some((&word, rest)) = args.split_first() {
        match word {
            "--" => {
                args = rest;
                break;
            }
            "--bundled-npm" | "--no-yarn" | "--quiet" | "--verbose" => args = rest,
            "--node" | "--npm" | "--yarn" | "--pnpm" => {
                let (&value, tail) = rest.split_first()?;
                if !is_safe_runner_name(value) {
                    return None;
                }
                args = tail;
            }
            _ if word.starts_with("--node=")
                || word.starts_with("--npm=")
                || word.starts_with("--yarn=")
                || word.starts_with("--pnpm=") =>
            {
                let (_, value) = word.split_once('=')?;
                if !is_safe_runner_name(value) {
                    return None;
                }
                args = rest;
            }
            _ if word.starts_with('-') => return None,
            _ => break,
        }
    }
    (!args.is_empty() && !args[0].is_empty() && !args[0].starts_with('-')).then_some(args)
}

/// Safe shim-exec unwrapping (`asdf exec`, `pyenv exec`, `rbenv exec`) matching
/// `justless_shell::wrappers::shim_exec_rest`: requires a non-empty bare command
/// name with no leading `-`, `/` or `\`.
fn shim_exec_rest<'a>(args: &'a [&'a str]) -> Option<&'a [&'a str]> {
    args.first()
        .is_some_and(|cmd| !cmd.is_empty() && !cmd.starts_with('-') && !cmd.contains(['/', '\\']))
        .then_some(args)
}

fn is_timeout_duration(text: &str) -> bool {
    let num = text.strip_suffix(['s', 'm', 'h', 'd']).unwrap_or(text);
    if num.is_empty() {
        return false;
    }
    let (mut digits, mut dots) = (0usize, 0usize);
    for b in num.bytes() {
        if b.is_ascii_digit() {
            digits += 1;
        } else if b == b'.' {
            dots += 1;
        } else {
            return false;
        }
    }
    digits > 0 && dots <= 1
}

fn timeout_rest<'a>(mut args: &'a [&'a str]) -> Option<&'a [&'a str]> {
    while let Some((&word, rest)) = args.split_first() {
        match word {
            "--" => {
                args = rest;
                break;
            }
            "--preserve-status" | "--foreground" | "-v" | "--verbose" => args = rest,
            "-s" | "--signal" | "-k" | "--kill-after" => {
                let (&val, tail) = rest.split_first()?;
                if val.is_empty() || val.starts_with('-') {
                    return None;
                }
                args = tail;
            }
            _ if word.starts_with("--signal=")
                || word.starts_with("--kill-after=")
                || (word.starts_with("-s") && word.len() > 2 && !word.starts_with("--"))
                || (word.starts_with("-k") && word.len() > 2 && !word.starts_with("--")) =>
            {
                args = rest;
            }
            _ if word.starts_with('-') => return None,
            _ => break,
        }
    }
    let (&duration, tail) = args.split_first()?;
    if !is_timeout_duration(duration) || tail.is_empty() || tail[0].is_empty() {
        return None;
    }
    Some(tail)
}

fn skip_leading_cmd_wrappers<'a>(mut words: &'a [&'a str]) -> &'a [&'a str] {
    const RUNNER_VALUED_FLAGS: [&str; 26] = [
        "-C",
        "--directory",
        "--project",
        "-p",
        "--python",
        "--with",
        "--with-editable",
        "--with-requirements",
        "--from",
        "--env-file",
        "--group",
        "--extra",
        "--package",
        "--index",
        "--index-url",
        "--extra-index-url",
        "--default-index",
        "--resolution",
        "--prerelease",
        "--python-preference",
        "--python-fetch",
        "--exclude-newer",
        "--cache-dir",
        "--config-file",
        "--color",
        "-e",
    ];
    while let Some(&w) = words.first() {
        if (w.contains('=') && !w.starts_with('-') && !w.starts_with('='))
            || matches!(
                w,
                "env" | "command" | "nice" | "nohup" | "time" | "uvx" | "npx"
            )
        {
            words = &words[1..];
            continue;
        }
        let prog = wrapper_prog_name(w);
        if prog == "timeout" {
            let Some(rest) = timeout_rest(&words[1..]) else {
                break;
            };
            words = rest;
            continue;
        }
        if prog == "mise" && matches!(words.get(1).copied(), Some("exec" | "x")) {
            let Some(rest) = mise_exec_rest(&words[2..]) else {
                break;
            };
            words = rest;
            continue;
        }
        if prog == "volta" && words.get(1).copied() == Some("run") {
            let Some(rest) = volta_run_rest(&words[2..]) else {
                break;
            };
            words = rest;
            continue;
        }
        if matches!(prog, "asdf" | "pyenv" | "rbenv") && words.get(1).copied() == Some("exec") {
            let Some(rest) = shim_exec_rest(&words[2..]) else {
                break;
            };
            words = rest;
            continue;
        }
        let is_exec_runner = matches!(
            (prog, words.get(1).copied()),
            ("bundle" | "bundler" | "fnm", Some("exec"))
                | (
                    "uv" | "poetry" | "pipenv" | "pdm" | "pixi" | "dotenvx" | "doppler",
                    Some("run")
                )
        );
        if is_exec_runner {
            let mut idx = 2usize;
            while idx < words.len() {
                let flag = words[idx];
                if flag == "--" {
                    idx += 1;
                    break;
                }
                if !flag.starts_with('-') {
                    break;
                }
                idx += 1;
                if !flag.contains('=')
                    && (RUNNER_VALUED_FLAGS.contains(&flag)
                        || matches!(flag, "--environment" | "--gemfile"))
                    && idx < words.len()
                {
                    idx += 1;
                }
            }
            words = &words[idx..];
            continue;
        }
        break;
    }
    words
}

fn is_cargo_toolchain(word: &str) -> bool {
    let Some(name) = word.strip_prefix('+') else {
        return false;
    };
    !name.is_empty()
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && !name.contains("..")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn cargo_subcommand_args<'a>(args: &'a [&'a str]) -> &'a [&'a str] {
    match args {
        [toolchain, rest @ ..] if is_cargo_toolchain(toolchain) => rest,
        _ => args,
    }
}

fn normalized_prog_name(raw: &str) -> String {
    let prog = Path::new(raw)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(raw)
        .to_ascii_lowercase();
    prog.strip_suffix(".exe")
        .or_else(|| prog.strip_suffix(".cmd"))
        .or_else(|| prog.strip_suffix(".bat"))
        .unwrap_or(&prog)
        .to_owned()
}

fn classify_cloud_cmd_hint(cmd: &str) -> CloudCmdHint {
    let Some(words) = extract_final_simple_command(cmd, 0) else {
        return CloudCmdHint::Unknown;
    };
    let refs: Vec<&str> = words.iter().map(String::as_str).collect();
    if justless_views::cloud_views::kind_tag(&refs).is_some() {
        return CloudCmdHint::Supported(words);
    }
    if is_rejected_cloud_command(&refs) {
        return CloudCmdHint::ExplicitMachineMode;
    }
    CloudCmdHint::Unknown
}

fn is_kube_secret_resource(resource: &str) -> bool {
    resource.split(',').any(|item| {
        let base = item.split_once('/').map_or(item, |(k, _)| k);
        base.eq_ignore_ascii_case("secret")
            || base.eq_ignore_ascii_case("secrets")
            || base.eq_ignore_ascii_case("externalsecret")
            || base.eq_ignore_ascii_case("externalsecrets")
            || base.eq_ignore_ascii_case("sealedsecret")
            || base.eq_ignore_ascii_case("sealedsecrets")
    })
}

fn is_secret_bearing_cloud_command(words: &[&str]) -> bool {
    let tail = skip_leading_cmd_wrappers(words);
    let Some((&prog_raw, rest)) = tail.split_first() else {
        return false;
    };
    match normalized_prog_name(prog_raw).as_str() {
        "aws" => rest
            .iter()
            .any(|&a| matches!(a, "sts" | "secretsmanager" | "ssm" | "kms")),
        "gcloud" => rest.iter().any(|&a| matches!(a, "secrets" | "auth")),
        "az" => rest.iter().any(|&a| matches!(a, "keyvault" | "ad")),
        "kubectl" | "oc" => {
            let args =
                skip_global_flags(rest, KUBECTL_VALUE_FLAGS, &["--insecure-skip-tls-verify"]);
            matches!(args, ["get" | "describe", res, ..] if is_kube_secret_resource(res))
        }
        _ => false,
    }
}

fn is_allowlisted_gcloud_list(rest: &[&str]) -> bool {
    let pos: Vec<&str> = rest
        .iter()
        .copied()
        .take_while(|&a| a != "--")
        .filter(|a| !a.starts_with('-'))
        .collect();
    matches!(
        pos.as_slice(),
        ["compute", "instances", "list", ..]
            | ["compute", "disks", "list", ..]
            | ["compute", "forwarding-rules", "list", ..]
            | ["compute", "addresses", "list", ..]
            | ["compute", "backend-services", "list", ..]
            | ["run", "services", "list", ..]
            | ["run", "jobs", "list", ..]
            | ["run", "revisions", "list", ..]
            | ["container", "clusters", "list", ..]
            | ["container", "node-pools", "list", ..]
            | ["sql", "instances", "list", ..]
            | ["redis", "instances", "list", ..]
            | ["functions", "list", ..]
            | ["builds", "list", ..]
            | ["projects", "list", ..]
    )
}

fn is_allowlisted_az_list(rest: &[&str]) -> bool {
    let pos: Vec<&str> = rest
        .iter()
        .copied()
        .take_while(|&a| a != "--")
        .filter(|a| !a.starts_with('-'))
        .collect();
    matches!(
        pos.as_slice(),
        ["vm", "list", ..]
            | ["aks", "list", ..]
            | ["aks", "nodepool", "list", ..]
            | ["webapp", "list", ..]
            | ["functionapp", "list", ..]
            | ["containerapp", "list", ..]
            | ["container", "list", ..]
            | ["group", "list", ..]
            | ["resource", "list", ..]
            | ["network", "vnet", "list", ..]
            | ["network", "lb", "list", ..]
    )
}

fn is_rejected_cloud_command(words: &[&str]) -> bool {
    if is_secret_bearing_cloud_command(words) {
        return true;
    }
    let tail = skip_leading_cmd_wrappers(words);
    let Some((&prog_raw, rest)) = tail.split_first() else {
        return false;
    };
    match normalized_prog_name(prog_raw).as_str() {
        "terraform" | "tofu" | "terragrunt" => rest.contains(&"validate"),
        "kubectl" | "oc" => {
            rest.contains(&"diff") || rest.windows(2).any(|w| w == ["rollout", "history"])
        }
        "helm" => {
            rest.contains(&"template")
                || rest.contains(&"history")
                || rest.contains(&"hist")
                || rest.contains(&"status")
                || rest.windows(2).any(|w| w == ["get", "manifest"])
        }
        "aws" => rest.windows(2).any(|w| {
            matches!(
                w,
                ["ec2", "describe-instances"]
                    | ["s3", "ls"]
                    | ["cloudformation", "describe-stack-events"]
            )
        }),
        "gcloud" | "az" => rest.contains(&"list"),
        _ => false,
    }
}

/// Returns `true` when `cmd` is either a secret-bearing cloud command or an
/// allowlisted cloud display command invoked with explicit machine/debug/query
/// flags rejected by `cloud_views::kind_tag`.
fn is_strictly_rejected_cloud_cmd_hint(cmd: &str) -> bool {
    let Some(words) = extract_final_simple_command(cmd, 0) else {
        return false;
    };
    let refs: Vec<&str> = words.iter().map(String::as_str).collect();
    if justless_views::cloud_views::kind_tag(&refs).is_some() {
        return false;
    }
    if is_secret_bearing_cloud_command(&refs) {
        return true;
    }
    let tail = skip_leading_cmd_wrappers(&refs);
    let Some((&prog_raw, rest)) = tail.split_first() else {
        return false;
    };
    match normalized_prog_name(prog_raw).as_str() {
        "terraform" | "tofu" | "terragrunt" => rest.contains(&"validate"),
        "kubectl" | "oc" => {
            rest.contains(&"diff") || rest.windows(2).any(|w| w == ["rollout", "history"])
        }
        "helm" => {
            rest.contains(&"template")
                || rest.contains(&"history")
                || rest.contains(&"hist")
                || rest.contains(&"status")
                || rest.windows(2).any(|w| w == ["get", "manifest"])
        }
        "aws" => rest.windows(2).any(|w| {
            matches!(
                w,
                ["ec2", "describe-instances"]
                    | ["s3", "ls"]
                    | ["cloudformation", "describe-stack-events"]
            )
        }),
        "gcloud" => is_allowlisted_gcloud_list(rest),
        "az" => is_allowlisted_az_list(rest),
        _ => false,
    }
}

fn is_cloud_warning_line(trimmed: &str) -> bool {
    trimmed.starts_with("Warning:")
        || trimmed.starts_with("WARNING:")
        || trimmed.starts_with("warning:")
        || trimmed.starts_with("Error:")
        || trimmed.starts_with("ERROR:")
        || trimmed.starts_with("error:")
}

fn is_aws_ascii_border_line(trimmed: &str) -> bool {
    trimmed.len() >= 5
        && (trimmed.starts_with('+') || trimmed.starts_with('-'))
        && trimmed.bytes().all(|b| matches!(b, b'+' | b'-' | b'='))
}

fn is_az_underline_row(trimmed: &str) -> bool {
    trimmed.len() >= 5
        && trimmed.contains("--")
        && trimmed.bytes().all(|b| b == b'-' || b == b' ')
        && trimmed.split_whitespace().count() >= 3
}

fn split_allcaps_table_header(line: &str) -> Option<Vec<&str>> {
    let mut cols = Vec::new();
    for m in CLOUD_TABLE_COL_RE.find_iter(line) {
        let c = m.as_str();
        let valid = c.bytes().any(|b| b.is_ascii_uppercase())
            && c.bytes().all(|b| {
                b.is_ascii_uppercase()
                    || b.is_ascii_digit()
                    || matches!(b, b'_' | b'-' | b' ' | b'/' | b'(' | b')')
            });
        if !valid {
            return None;
        }
        cols.push(c);
    }
    (cols.len() >= 3).then_some(cols)
}

fn is_cfn_status(tok: &str) -> bool {
    let t = tok.trim();
    !t.is_empty()
        && t.bytes().all(|b| b.is_ascii_uppercase() || b == b'_')
        && (t.ends_with("_COMPLETE")
            || t.ends_with("_IN_PROGRESS")
            || t.ends_with("_FAILED")
            || t.ends_with("_SKIPPED"))
}

fn is_aws_upper_record_line(line: &str) -> bool {
    let Some((tag, _)) = line.split_once('\t') else {
        return false;
    };
    !tag.is_empty()
        && tag.len() <= 32
        && tag
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

fn detect_cloud_view_candidates(text: &str) -> Vec<&'static [&'static str]> {
    let clean_lines: Vec<Cow<'_, str>> = text
        .lines()
        .map(|l| strip_ansi_cow(l.trim_end_matches('\r')))
        .collect();
    let mut non_empty = 0usize;

    // 1. Terraform / OpenTofu validate box diagnostics
    let mut tf_open_boxes = 0usize;
    let mut tf_close_boxes = 0usize;
    let mut tf_box_lines = 0usize;
    let mut tf_diag_headers = 0usize;
    let mut tf_on_lines = 0usize;
    let mut tf_plan_or_apply = false;

    // 2. `kubectl rollout history`
    let mut rollout_headers = 0usize;
    let mut rollout_rows = 0usize;
    let mut rollout_pod_template = false;
    let mut rollout_workload_lines = 0usize;
    let mut in_rollout_table = false;

    // 3. `aws ec2 describe-instances --output text` & `aws cloudformation describe-stack-events`
    let mut ec2_instance_rows = 0usize;
    let mut ec2_state_rows = 0usize;
    let mut aws_upper_rows = 0usize;
    let mut cfn_event_rows = 0usize;

    // 4. Bordered AWS `--output table`
    let mut aws_borders = 0usize;
    let mut aws_pipe_rows = 0usize;
    let mut aws_banner_ec2 = false;
    let mut aws_banner_cfn = false;
    let mut aws_hdr_ec2 = false;
    let mut aws_hdr_cfn = false;
    let mut aws_ec2_cell_rows = 0usize;
    let mut saw_aws_table_header = false;

    // 5. `aws s3 ls`
    let mut s3_pre_rows = 0usize;
    let mut s3_obj_rows = 0usize;
    let mut s3_path_or_ext_rows = 0usize;

    for raw in &clean_lines {
        let line = raw.as_ref();
        let trimmed = line.trim();
        if trimmed.is_empty() {
            in_rollout_table = false;
            continue;
        }
        non_empty += 1;

        // Terraform box signals
        if trimmed == "╷" {
            tf_open_boxes += 1;
        } else if trimmed == "╵" {
            tf_close_boxes += 1;
        } else if let Some(after_bar) = trimmed.strip_prefix('│') {
            tf_box_lines += 1;
            let body = after_bar.strip_prefix(' ').unwrap_or(after_bar).trim();
            if body.starts_with("Error:") || body.starts_with("Warning:") {
                tf_diag_headers += 1;
            } else if CLOUD_TF_ON_LINE_RE.is_match(body) {
                tf_on_lines += 1;
            }
        }
        if trimmed.starts_with("Plan: ")
            || trimmed.starts_with("Apply complete!")
            || trimmed == "Terraform will perform the following actions:"
            || trimmed == "OpenTofu will perform the following actions:"
        {
            tf_plan_or_apply = true;
        }

        // Rollout history signals
        if trimmed.starts_with("Pod Template:") {
            rollout_pod_template = true;
        }
        if let Some(after_rev) = trimmed.strip_prefix("REVISION")
            && after_rev.starts_with("  ")
            && after_rev.trim() == "CHANGE-CAUSE"
        {
            rollout_headers += 1;
            in_rollout_table = true;
        } else if in_rollout_table && CLOUD_ROLLOUT_ROW_RE.is_match(trimmed) {
            rollout_rows += 1;
        } else {
            in_rollout_table = false;
            if trimmed.contains('/') && !trimmed.contains(' ') {
                rollout_workload_lines += 1;
            }
        }

        // AWS text outputs
        if is_aws_upper_record_line(line) {
            aws_upper_rows += 1;
            if let Some(rest) = line.strip_prefix("INSTANCES\t")
                && CLOUD_EC2_ID_RE.is_match(rest)
            {
                ec2_instance_rows += 1;
            } else if line.starts_with("STATE\t") {
                ec2_state_rows += 1;
            } else if let Some(rest) = line.strip_prefix("STACKEVENTS\t")
                && rest.split('\t').any(is_cfn_status)
            {
                cfn_event_rows += 1;
            }
        }

        // AWS bordered `--output table`
        if is_aws_ascii_border_line(trimmed) {
            aws_borders += 1;
        } else if trimmed.len() >= 2 && trimmed.starts_with('|') && trimmed.ends_with('|') {
            let cells: Vec<&str> = trimmed[1..trimmed.len() - 1]
                .split('|')
                .map(str::trim)
                .collect();
            if cells.len() == 1 {
                if cells[0] == "DescribeInstances" {
                    aws_banner_ec2 = true;
                } else if cells[0] == "DescribeStackEvents" {
                    aws_banner_cfn = true;
                }
            } else if cells.len() >= 2 {
                if !saw_aws_table_header {
                    saw_aws_table_header = true;
                    let has_col = |name: &str| cells.iter().any(|c| c.eq_ignore_ascii_case(name));
                    if has_col("InstanceId")
                        && (has_col("InstanceType") || has_col("State") || has_col("StateName"))
                    {
                        aws_hdr_ec2 = true;
                    }
                    if has_col("LogicalResourceId") && has_col("ResourceStatus") {
                        aws_hdr_cfn = true;
                    }
                } else {
                    aws_pipe_rows += 1;
                    if CLOUD_EC2_ID_RE.is_match(trimmed) && CLOUD_EC2_TYPE_RE.is_match(trimmed) {
                        aws_ec2_cell_rows += 1;
                    }
                }
            }
        }

        // `aws s3 ls`
        if CLOUD_S3_PRE_RE.is_match(line) {
            s3_pre_rows += 1;
        } else if let Some(caps) = CLOUD_S3_OBJ_RE.captures(line) {
            let key = &caps[1];
            let upper = key.to_ascii_uppercase();
            let is_log_level = matches!(
                upper.as_str(),
                "TRACE" | "DEBUG" | "INFO" | "WARN" | "WARNING" | "ERROR" | "FATAL"
            );
            if !is_log_level {
                s3_obj_rows += 1;
                if key.contains('/') || key.contains('.') {
                    s3_path_or_ext_rows += 1;
                }
            }
        }
    }

    if non_empty < 4 {
        return Vec::new();
    }

    let mut out: Vec<&'static [&'static str]> = Vec::new();

    if !tf_plan_or_apply
        && tf_open_boxes >= 1
        && tf_close_boxes >= 1
        && tf_box_lines >= 4
        && tf_diag_headers >= 1
        && tf_on_lines >= 1
    {
        out.push(&["terraform", "validate"]);
    }

    if rollout_headers >= 1
        && rollout_rows >= 6
        && !rollout_pod_template
        && (rollout_headers + rollout_rows + rollout_workload_lines).saturating_mul(100)
            >= non_empty.saturating_mul(80)
    {
        out.push(&["kubectl", "rollout", "history"]);
    }

    if (ec2_instance_rows >= 3
        && ec2_state_rows >= 3
        && aws_upper_rows.saturating_mul(100) >= non_empty.saturating_mul(75))
        || (aws_borders >= 2
            && aws_pipe_rows >= 3
            && (aws_banner_ec2 || aws_hdr_ec2 || aws_ec2_cell_rows >= 3))
    {
        out.push(&["aws", "ec2", "describe-instances"]);
    }

    if (cfn_event_rows >= 4 && cfn_event_rows.saturating_mul(100) >= non_empty.saturating_mul(75))
        || (aws_borders >= 2 && aws_pipe_rows >= 3 && (aws_banner_cfn || aws_hdr_cfn))
    {
        out.push(&["aws", "cloudformation", "describe-stack-events"]);
    }

    // 6. `helm history` & `helm status` (strictly fail-closed against rollout history / describe / YAML)
    if detect_helm_history(&clean_lines) {
        out.push(&["helm", "history", "release"]);
    }
    if detect_helm_status(&clean_lines) {
        out.push(&["helm", "status", "release"]);
    }

    // 7. `az ... list -o table` (header + dashed underline + Azure-specific column names)
    if let Some(az_cmd) = detect_az_table_command(&clean_lines) {
        out.push(az_cmd);
    }

    // 8. `gcloud ... list` (ALL-CAPS header + Cloud-specific column names)
    if let Some(gcloud_cmd) = detect_gcloud_table_command(&clean_lines) {
        out.push(gcloud_cmd);
    }

    let s3_total = s3_pre_rows + s3_obj_rows;
    if s3_total >= 12
        && s3_obj_rows >= 1
        && s3_total.saturating_mul(100) >= non_empty.saturating_mul(90)
        && (s3_pre_rows >= 1 || s3_path_or_ext_rows.saturating_mul(2) >= s3_obj_rows)
    {
        out.push(&["aws", "s3", "ls"]);
    }

    out
}

fn is_helm_history_status_token(tok: &str) -> bool {
    matches!(
        tok.to_ascii_lowercase().as_str(),
        "deployed"
            | "superseded"
            | "failed"
            | "uninstalled"
            | "uninstalling"
            | "pending-install"
            | "pending-upgrade"
            | "pending-rollback"
            | "unknown"
    )
}

fn detect_helm_history(clean_lines: &[Cow<'_, str>]) -> bool {
    let mut header_idx = None;
    for (idx, line) in clean_lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || is_cloud_warning_line(trimmed) {
            continue;
        }
        if trimmed.starts_with("REVISION")
            && trimmed.contains("STATUS")
            && trimmed.contains("CHART")
        {
            header_idx = Some(idx);
            break;
        }
        return false;
    }
    let Some(h_idx) = header_idx else {
        return false;
    };
    let mut matched = 0usize;
    let mut total = 0usize;
    for line in &clean_lines[h_idx + 1..] {
        let trimmed = line.trim();
        if trimmed.is_empty() || is_cloud_warning_line(trimmed) {
            continue;
        }
        total += 1;
        let first_tok = trimmed.split_whitespace().next().unwrap_or_default();
        let has_rev = !first_tok.is_empty() && first_tok.bytes().all(|b| b.is_ascii_digit());
        let has_status = trimmed
            .split_whitespace()
            .skip(1)
            .any(is_helm_history_status_token);
        if has_rev && has_status {
            matched += 1;
        }
    }
    matched >= 3 && matched.saturating_mul(5) >= total.saturating_mul(4)
}

fn detect_helm_status(clean_lines: &[Cow<'_, str>]) -> bool {
    let mut saw_name = false;
    let mut saw_status = false;
    let mut saw_revision = false;
    let mut saw_helm_marker = false;
    let mut in_meta = true;

    for line in clean_lines {
        let raw = line.as_ref();
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if in_meta {
            if is_cloud_warning_line(trimmed) {
                continue;
            }
            if !raw.starts_with([' ', '\t'])
                && matches!(trimmed, "HOOKS:" | "RESOURCES:" | "NOTES:")
            {
                saw_helm_marker = true;
                in_meta = false;
                continue;
            }
            if raw.starts_with("NAME:") {
                saw_name = true;
            } else if raw.starts_with("STATUS:") {
                saw_status = true;
            } else if raw.starts_with("REVISION:") {
                saw_revision = true;
            } else if raw.starts_with("LAST DEPLOYED:") || raw.starts_with("TEST SUITE:") {
                saw_helm_marker = true;
            } else if raw.starts_with("NAMESPACE:") || raw.starts_with("DESCRIPTION:") {
                // Valid Helm status metadata fields.
            } else if !saw_name {
                return false;
            } else {
                // Unexpected non-metadata line before any Helm section.
                return false;
            }
        } else if !raw.starts_with([' ', '\t'])
            && matches!(trimmed, "HOOKS:" | "RESOURCES:" | "NOTES:")
        {
            saw_helm_marker = true;
        }
    }

    saw_name && saw_status && saw_revision && saw_helm_marker
}

fn detect_az_table_command(clean_lines: &[Cow<'_, str>]) -> Option<&'static [&'static str]> {
    let mut header_idx = None;
    for (idx, line) in clean_lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || is_cloud_warning_line(trimmed) {
            continue;
        }
        if let Some(next) = clean_lines.get(idx + 1)
            && is_az_underline_row(next.trim())
        {
            header_idx = Some(idx);
            break;
        }
        return None;
    }
    let h_idx = header_idx?;
    let data_rows = clean_lines[h_idx + 2..]
        .iter()
        .filter(|l| {
            let t = l.trim();
            !t.is_empty() && !is_cloud_warning_line(t)
        })
        .count();
    if data_rows < 4 {
        return None;
    }
    let cols: Vec<&str> = CLOUD_TABLE_COL_RE
        .find_iter(clean_lines[h_idx].as_ref())
        .map(|m| m.as_str())
        .collect();
    if cols.len() < 3 {
        return None;
    }
    let has = |name: &str| cols.iter().any(|c| c.eq_ignore_ascii_case(name));
    if !has("Name") {
        return None;
    }
    if has("ProvisioningState")
        && (has("OsType") || has("PowerState") || has("VmSize") || has("OrchestratorVersion"))
    {
        return Some(&["az", "aks", "nodepool", "list", "-o", "table"]);
    }
    if has("ResourceGroup") {
        if has("KubernetesVersion") {
            return Some(&["az", "aks", "list", "-o", "table"]);
        }
        if has("DefaultHostName") {
            return Some(&["az", "webapp", "list", "-o", "table"]);
        }
        if has("RunningStatus") || has("Fqdn") {
            return Some(&["az", "containerapp", "list", "-o", "table"]);
        }
        if has("PowerState") || has("HardwareProfile") {
            return Some(&["az", "vm", "list", "-o", "table"]);
        }
        if has("Location") && has("ProvisioningState") {
            return Some(&["az", "resource", "list", "-o", "table"]);
        }
    }
    None
}

fn detect_gcloud_table_command(clean_lines: &[Cow<'_, str>]) -> Option<&'static [&'static str]> {
    let mut header_idx = None;
    for (idx, line) in clean_lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || is_cloud_warning_line(trimmed) {
            continue;
        }
        if clean_lines
            .get(idx + 1)
            .is_some_and(|next| is_az_underline_row(next.trim()))
        {
            return None;
        }
        header_idx = Some(idx);
        break;
    }
    let h_idx = header_idx?;
    let cols = split_allcaps_table_header(clean_lines[h_idx].as_ref())?;
    let data_rows = clean_lines[h_idx + 1..]
        .iter()
        .filter(|l| {
            let t = l.trim();
            !t.is_empty() && !t.starts_with("Listed ") && !is_cloud_warning_line(t)
        })
        .count();
    if data_rows < 4 {
        return None;
    }
    let has = |name: &str| cols.contains(&name);
    if has("NAME") && has("DATABASE_VERSION") && has("STATUS") && (has("TIER") || has("LOCATION")) {
        return Some(&["gcloud", "sql", "instances", "list"]);
    }
    if has("NAME") && has("ZONE") && has("MACHINE_TYPE") && has("STATUS") {
        return Some(&["gcloud", "compute", "instances", "list"]);
    }
    if has("NAME") && has("LOCATION") && has("MASTER_VERSION") && has("STATUS") {
        return Some(&["gcloud", "container", "clusters", "list"]);
    }
    if has("SERVICE") && has("REGION") && has("URL") {
        return Some(&["gcloud", "run", "services", "list"]);
    }
    None
}

// ---------------------------------------------------------------------------
// 7. Compose ps views (`justless_views::cli_views::ViewKind::ComposePs`)

enum ComposePsCmdHint {
    Supported(Vec<String>),
    ExplicitMachineMode,
    Unknown,
}

fn classify_compose_ps_cmd_hint(cmd: &str) -> ComposePsCmdHint {
    let Some(words) = extract_final_simple_command(cmd, 0) else {
        return ComposePsCmdHint::Unknown;
    };
    let refs: Vec<&str> = words.iter().map(String::as_str).collect();
    if justless_views::cli_views::kind_tag(&refs) == Some("compose_ps") {
        return ComposePsCmdHint::Supported(words);
    }
    if is_rejected_compose_ps_command(&refs) {
        return ComposePsCmdHint::ExplicitMachineMode;
    }
    ComposePsCmdHint::Unknown
}

fn is_rejected_compose_ps_command(words: &[&str]) -> bool {
    let tail = skip_leading_cmd_wrappers(words);
    let Some((&prog_raw, rest)) = tail.split_first() else {
        return false;
    };
    match normalized_prog_name(prog_raw).as_str() {
        "docker" | "podman" => rest.first() == Some(&"compose") && rest.contains(&"ps"),
        "docker-compose" | "podman-compose" => rest.contains(&"ps"),
        _ => false,
    }
}

fn is_compose_ps_status(status: &str) -> bool {
    let lower = status.trim().to_ascii_lowercase();
    lower == "up"
        || lower.starts_with("up ")
        || lower == "running"
        || lower.starts_with("running ")
        || lower.starts_with("exited")
        || lower.starts_with("exit ")
        || lower.starts_with("restarting")
        || lower.starts_with("dead")
        || lower.starts_with("created")
        || lower.starts_with("paused")
        || lower.starts_with("removing")
        || lower.starts_with("removal")
}

fn detect_compose_ps_candidate(text: &str) -> Option<&'static [&'static str]> {
    let clean_lines: Vec<Cow<'_, str>> = text
        .lines()
        .map(|l| strip_ansi_cow(l.trim_end_matches('\r')))
        .collect();
    let mut header_idx = None;
    for (idx, line) in clean_lines.iter().enumerate() {
        if !line.trim().is_empty() {
            header_idx = Some(idx);
            break;
        }
    }
    let h_idx = header_idx?;
    let header_raw = clean_lines[h_idx].as_ref().trim_end();
    let use_tabs = header_raw.contains('\t');
    let cols: Vec<(String, usize)> = if use_tabs {
        header_raw
            .split('\t')
            .enumerate()
            .map(|(i, h)| (h.trim().to_ascii_uppercase(), i))
            .collect()
    } else {
        let mut parsed = Vec::new();
        let ascii = header_raw.is_ascii();
        for m in CLOUD_TABLE_COL_RE.find_iter(header_raw) {
            let c = m.as_str();
            let valid = c.bytes().any(|b| b.is_ascii_uppercase())
                && c.bytes().all(|b| {
                    b.is_ascii_uppercase()
                        || b.is_ascii_digit()
                        || matches!(b, b'_' | b'-' | b' ' | b'/')
                });
            if !valid {
                return None;
            }
            let pos = if ascii {
                m.start()
            } else {
                header_raw[..m.start()].chars().count()
            };
            parsed.push((c.to_ascii_uppercase(), pos));
        }
        parsed
    };
    if cols.len() < 3 {
        return None;
    }
    let find_col = |names: &[&str]| cols.iter().position(|(h, _)| names.iter().any(|n| h == n));
    if find_col(&["READY", "RESTARTS", "NAMESPACE", "DESIRED", "AVAILABLE"]).is_some() {
        return None;
    }
    let name_idx = find_col(&["NAME", "NAMES"])?;
    let status_idx = find_col(&["STATUS", "STATE"])?;
    let has_service = find_col(&["SERVICE"]).is_some();
    let has_container_id = find_col(&["CONTAINER ID"]).is_some();
    let has_image = find_col(&["IMAGE"]).is_some();
    let has_cmd_ports_created = find_col(&["COMMAND", "PORTS", "CREATED"]).is_some();
    if !(has_service || has_container_id || (has_image && has_cmd_ports_created)) {
        return None;
    }

    let mut rows = 0usize;
    for line in clean_lines.iter().skip(h_idx + 1) {
        let raw = line.as_ref().trim_end();
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.bytes().all(|b| matches!(b, b'-' | b' ' | b'\t')) {
            continue;
        }
        let field = |ci: usize| -> Option<&str> {
            if use_tabs && raw.contains('\t') {
                return raw.split('\t').nth(ci).map(str::trim);
            }
            let start = cols.get(ci)?.1;
            let end = cols.get(ci + 1).map(|(_, p)| *p);
            if raw.is_ascii() {
                let s = start.min(raw.len());
                let e = end.map_or(raw.len(), |c| c.min(raw.len()));
                raw.get(s..e).map(str::trim)
            } else {
                let s = raw.char_indices().nth(start).map(|(b, _)| b)?;
                let e = match end {
                    Some(c) => raw.char_indices().nth(c).map_or(raw.len(), |(b, _)| b),
                    None => raw.len(),
                };
                raw.get(s..e).map(str::trim)
            }
        };
        let name = field(name_idx)?;
        let status = field(status_idx)?;
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            || !is_compose_ps_status(status)
        {
            return None;
        }
        rows += 1;
    }
    if rows < 3 {
        return None;
    }
    if has_container_id && !has_service {
        Some(&["podman", "compose", "ps"])
    } else {
        Some(&["docker", "compose", "ps"])
    }
}

// ---------------------------------------------------------------------------
// 8. Security audit views (`justless_views::cli_views`)

enum AuditCmdHint {
    Supported(Vec<String>),
    ExplicitMachineMode,
    Unknown,
}

fn rewrite_python_pip_audit(words: &[String]) -> Option<Vec<String>> {
    let refs: Vec<&str> = words.iter().map(String::as_str).collect();
    let tail = skip_leading_cmd_wrappers(&refs);
    let (&prog_raw, rest) = tail.split_first()?;
    let prog = normalized_prog_name(prog_raw);
    if !(prog == "python" || prog == "python3" || prog.starts_with("python3.")) {
        return None;
    }
    let ["-m", "pip_audit", args @ ..] = rest else {
        return None;
    };
    let mut out = Vec::with_capacity(args.len() + 1);
    out.push("pip-audit".to_owned());
    out.extend(args.iter().map(|s| (*s).to_owned()));
    Some(out)
}

fn classify_security_audit_cmd_hint(cmd: &str) -> AuditCmdHint {
    let Some(raw_words) = extract_final_simple_command(cmd, 0) else {
        return AuditCmdHint::Unknown;
    };
    let words = rewrite_python_pip_audit(&raw_words).unwrap_or(raw_words);
    let refs: Vec<&str> = words.iter().map(String::as_str).collect();
    if justless_views::cli_views::kind_tag(&refs) == Some("security_audit") {
        return AuditCmdHint::Supported(words);
    }
    if is_rejected_security_audit_command(&refs) {
        return AuditCmdHint::ExplicitMachineMode;
    }
    AuditCmdHint::Unknown
}

fn is_rejected_security_audit_command(words: &[&str]) -> bool {
    let tail = skip_leading_cmd_wrappers(words);
    let Some((&prog_raw, rest)) = tail.split_first() else {
        return false;
    };
    match normalized_prog_name(prog_raw).as_str() {
        "pip-audit" | "bundle-audit" | "bundler-audit" => true,
        "bundle" | "bundler" => rest.contains(&"audit"),
        "cargo" => matches!(cargo_subcommand_args(rest), ["audit", ..]),
        "npm" | "pnpm" | "yarn" => rest.contains(&"audit"),
        _ => false,
    }
}

fn is_audit_severity_word(s: &str) -> bool {
    matches!(
        s.trim().to_ascii_lowercase().as_str(),
        "critical" | "high" | "moderate" | "medium" | "low" | "info"
    )
}

fn parse_audit_box_row(trimmed: &str) -> Option<(&str, &str)> {
    let sep = if trimmed.starts_with('│') && trimmed.ends_with('│') {
        '│'
    } else if trimmed.starts_with('|') && trimmed.ends_with('|') {
        '|'
    } else {
        return None;
    };
    let inner = trimmed.strip_prefix(sep)?.strip_suffix(sep)?;
    let (left, right) = inner.split_once(sep)?;
    Some((left.trim(), right.trim()))
}

fn detect_security_audit_candidates(text: &str) -> Vec<&'static [&'static str]> {
    let clean_lines: Vec<Cow<'_, str>> = text
        .lines()
        .map(|l| strip_ansi_cow(l.trim_end_matches('\r')))
        .collect();

    // 1. `pip-audit` table (`Name  Version  ID  [Fix Versions ...]`)
    let mut pip_found_banner = false;
    let mut pip_header_with_dash = false;
    let mut pip_advisory_rows = 0usize;

    // 2. `bundle-audit` blocks (`Name:` / `Version:` / `CVE:`|`GHSA:`|`Advisory:`|`Criticality:`|`Solution:`)
    let mut ba_blocks = 0usize;
    let mut ba_cur_name = false;
    let mut ba_cur_version = false;
    let mut ba_cur_meta = false;
    let mut ba_has_footer = false;
    let mut ba_has_title_or_url = false;

    // 3. `cargo audit` blocks (`Crate:` / `Version:` / `ID: RUSTSEC-...`)
    let mut cargo_crates = 0usize;
    let mut cargo_versions = 0usize;
    let mut cargo_titles = 0usize;
    let mut cargo_rustsec = 0usize;
    let mut cargo_meta = 0usize;

    // 4. `npm audit` v7+ text report
    let mut npm_v7_banner = false;
    let mut npm_v7_blocks = 0usize;
    let mut npm_v7_signals = 0usize;

    // 5. Box-table audit (`pnpm audit` / `yarn audit` / `npm audit` v6)
    let mut box_borders = 0usize;
    let mut box_sev_rows = 0usize;
    let mut box_pkg_rows = 0usize;
    let mut box_patched_in = 0usize;
    let mut box_patched_versions = 0usize;
    let mut box_more_info = 0usize;

    let flush_ba = |blocks: &mut usize, name: &mut bool, ver: &mut bool, meta: &mut bool| {
        if *name && *ver && *meta {
            *blocks += 1;
        }
        *name = false;
        *ver = false;
        *meta = false;
    };

    for (idx, cow) in clean_lines.iter().enumerate() {
        let raw = cow.as_ref();
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }

        // `pip-audit`
        if trimmed.starts_with("Found ") && trimmed.contains("vulnerabilit") {
            pip_found_banner = true;
        }
        if let Some(next) = clean_lines.get(idx + 1)
            && is_az_underline_row(next.trim())
        {
            let cols: Vec<&str> = CLOUD_TABLE_COL_RE
                .find_iter(raw)
                .map(|m| m.as_str())
                .collect();
            let has = |name: &str| cols.iter().any(|c| c.eq_ignore_ascii_case(name));
            if has("Name") && has("Version") && has("ID") {
                pip_header_with_dash = true;
            }
        }
        if pip_header_with_dash && AUDIT_ADVISORY_ID_RE.is_match(trimmed) {
            pip_advisory_rows += 1;
        }

        // `bundle-audit`
        if trimmed == "Vulnerabilities found!" || trimmed.starts_with("Insecure Source URI found:")
        {
            flush_ba(
                &mut ba_blocks,
                &mut ba_cur_name,
                &mut ba_cur_version,
                &mut ba_cur_meta,
            );
            ba_has_footer = true;
        } else if trimmed.starts_with("Name:") {
            flush_ba(
                &mut ba_blocks,
                &mut ba_cur_name,
                &mut ba_cur_version,
                &mut ba_cur_meta,
            );
            ba_cur_name = true;
        } else if ba_cur_name {
            if trimmed.starts_with("Version:") {
                ba_cur_version = true;
            } else if trimmed.starts_with("Advisory:")
                || trimmed.starts_with("CVE:")
                || trimmed.starts_with("GHSA:")
                || trimmed.starts_with("OSVDB:")
                || trimmed.starts_with("Criticality:")
                || trimmed.starts_with("Solution:")
            {
                ba_cur_meta = true;
            } else if trimmed.starts_with("Title:") || trimmed.starts_with("URL:") {
                ba_has_title_or_url = true;
            }
        }

        // `cargo audit`
        if trimmed.starts_with("Crate:") {
            cargo_crates += 1;
        } else if trimmed.starts_with("Version:") {
            cargo_versions += 1;
        } else if trimmed.starts_with("Title:") {
            cargo_titles += 1;
        } else if let Some(rest) = trimmed.strip_prefix("ID:") {
            if rest.trim().starts_with("RUSTSEC-") {
                cargo_rustsec += 1;
            }
            cargo_meta += 1;
        } else if trimmed.starts_with("Warning:") || trimmed == "Dependency tree:" {
            cargo_meta += 1;
        }

        // `npm audit` v7+
        if trimmed == "# npm audit report" {
            npm_v7_banner = true;
        }
        if !raw.starts_with([' ', '\t'])
            && let Some(next) = clean_lines.get(idx + 1)
            && let Some(sev) = next.trim().strip_prefix("Severity:")
            && is_audit_severity_word(sev)
            && trimmed.split_whitespace().count() >= 2
        {
            npm_v7_blocks += 1;
        }
        if trimmed.starts_with("fix available")
            || trimmed.starts_with("No fix available")
            || trimmed.starts_with("Depends on vulnerable versions of ")
            || ((trimmed.contains("vulnerabilities") || trimmed.contains("vulnerability"))
                && trimmed.starts_with(|c: char| c.is_ascii_digit()))
            || AUDIT_ADVISORY_ID_RE.is_match(trimmed)
        {
            npm_v7_signals += 1;
        }

        // Box-table security audits (`pnpm audit` / `yarn audit` / `npm audit` v6)
        if trimmed.starts_with(['┌', '├', '└'])
            || (trimmed.starts_with('+') && trimmed.ends_with('+') && trimmed.contains("---"))
        {
            box_borders += 1;
        } else if let Some((left, right)) = parse_audit_box_row(trimmed)
            && !right.is_empty()
        {
            if is_audit_severity_word(left) {
                box_sev_rows += 1;
            } else if left == "Package" {
                box_pkg_rows += 1;
            } else if left == "Patched in" {
                box_patched_in += 1;
            } else if left == "Patched versions" {
                box_patched_versions += 1;
            } else if left == "More info" {
                box_more_info += 1;
            }
        }
    }
    flush_ba(
        &mut ba_blocks,
        &mut ba_cur_name,
        &mut ba_cur_version,
        &mut ba_cur_meta,
    );

    let mut out: Vec<&'static [&'static str]> = Vec::new();
    if pip_header_with_dash && (pip_found_banner || pip_advisory_rows >= 1) {
        out.push(&["pip-audit"]);
    }
    if ba_blocks >= 2 || (ba_blocks >= 1 && (ba_has_footer || ba_has_title_or_url)) {
        out.push(&["bundle-audit"]);
    }
    if (cargo_crates >= 1 && cargo_rustsec >= 1)
        || (cargo_crates >= 2 && cargo_versions >= 2 && cargo_titles >= 2 && cargo_meta >= 2)
    {
        out.push(&["cargo", "audit"]);
    }
    if (npm_v7_banner && npm_v7_blocks >= 1) || (npm_v7_blocks >= 2 && npm_v7_signals >= 1) {
        out.push(&["npm", "audit"]);
    }
    if box_borders >= 2
        && box_sev_rows >= 1
        && box_pkg_rows >= 1
        && (box_patched_in + box_patched_versions + box_more_info) >= 1
    {
        if box_patched_versions > box_patched_in {
            out.push(&["npm", "audit"]);
        } else {
            out.push(&["pnpm", "audit"]);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// 9. `kubectl events` / `oc events` (`justless_views::cli_views::ViewKind::KubeEvents`)

enum KubeEventsCmdHint {
    Supported(Vec<String>),
    ExplicitMachineMode,
    Unknown,
}

fn classify_kube_events_cmd_hint(cmd: &str) -> KubeEventsCmdHint {
    let Some(words) = extract_final_simple_command(cmd, 0) else {
        return KubeEventsCmdHint::Unknown;
    };
    let refs: Vec<&str> = words.iter().map(String::as_str).collect();
    if justless_views::cli_views::kind_tag(&refs) == Some("kube_events") {
        return KubeEventsCmdHint::Supported(words);
    }
    if is_rejected_kube_events_command(&refs) {
        return KubeEventsCmdHint::ExplicitMachineMode;
    }
    KubeEventsCmdHint::Unknown
}

fn kube_events_tail_has_rejected_flag(tail: &[&str]) -> bool {
    const EXCEPT: &[&str] = &[
        "-w",
        "--watch",
        "--watch-only",
        "-o",
        "--output",
        "--raw",
        "--json",
        "--yaml",
        "--no-headers",
        "-h",
        "--help",
    ];
    for &arg in tail.iter().take_while(|&&a| a != "--") {
        let flag = arg.split_once('=').map_or(arg, |(f, _)| f);
        if EXCEPT.contains(&flag) {
            return true;
        }
        if let Some(short) = arg
            .strip_prefix('-')
            .filter(|s| !s.is_empty() && !s.starts_with('-'))
        {
            for ch in short.chars() {
                if matches!(ch, 'o' | 'w' | 'h') {
                    return true;
                }
                if matches!(ch, 'n' | 'l' | 'v' | 'f') {
                    break;
                }
            }
        }
    }
    false
}

fn is_rejected_kube_events_command(words: &[&str]) -> bool {
    if is_secret_bearing_cloud_command(words) {
        return true;
    }
    let tail = skip_leading_cmd_wrappers(words);
    let Some((&prog_raw, rest)) = tail.split_first() else {
        return false;
    };
    if !matches!(normalized_prog_name(prog_raw).as_str(), "kubectl" | "oc") {
        return false;
    }
    let args = skip_global_flags(rest, KUBECTL_VALUE_FLAGS, &["--insecure-skip-tls-verify"]);
    match args {
        // `cli_views::kind_tag` already rejected this `events` invocation.
        ["events", ..] => true,
        ["get", "ev" | "event" | "events", get_tail @ ..] => {
            kube_events_tail_has_rejected_flag(get_tail)
        }
        _ => false,
    }
}

fn detect_kube_events_candidate(text: &str) -> Option<&'static [&'static str]> {
    let clean_lines: Vec<Cow<'_, str>> = text
        .lines()
        .map(|l| strip_ansi_cow(l.trim_end_matches('\r')))
        .collect();
    let (header_idx, header_cow) = clean_lines
        .iter()
        .enumerate()
        .find(|(_, line)| !line.trim().is_empty())?;
    let header = header_cow.as_ref().trim_end();
    let col = |name: &str| {
        header.match_indices(name).map(|(at, _)| at).find(|&at| {
            (at == 0 || header[..at].ends_with(' '))
                && header[at + name.len()..]
                    .chars()
                    .next()
                    .is_none_or(|c| c == ' ')
        })
    };
    let namespace = col("NAMESPACE");
    let last_seen = col("LAST SEEN")?;
    let kind_col = col("TYPE")?;
    let reason_col = col("REASON")?;
    let object_col = col("OBJECT")?;
    let message_col = col("MESSAGE")?;
    if !(namespace.is_none_or(|at| at == 0)
        && (last_seen == 0 || namespace.is_some())
        && last_seen < kind_col
        && kind_col < reason_col
        && reason_col < object_col
        && object_col < message_col)
    {
        return None;
    }

    let mut data_rows = 0usize;
    let mut normal_rows = 0usize;
    for cow in clean_lines.iter().skip(header_idx + 1) {
        let row = cow.as_ref().trim_end();
        if row.trim().is_empty() {
            continue;
        }
        data_rows += 1;
        let bytes = row.as_bytes();
        let starts_cell = |at: usize| {
            bytes.get(at).is_some_and(|b| *b != b' ')
                && (at == 0 || bytes.get(at - 1) == Some(&b' '))
        };
        if starts_cell(kind_col)
            && starts_cell(reason_col)
            && starts_cell(object_col)
            && row
                .get(kind_col..reason_col)
                .is_some_and(|cell| cell.trim() == "Normal")
        {
            normal_rows += 1;
        }
    }
    (data_rows >= 3 && normal_rows >= 1).then_some(&["kubectl", "events"])
}

// ---------------------------------------------------------------------------
// 10. `gh pr|issue|run list` (`justless_views::cli_views::ViewKind::ForgeList`)

enum GhListCmdHint {
    Supported(Vec<String>),
    ExplicitMachineMode,
    Unknown,
}

fn classify_gh_list_cmd_hint(cmd: &str) -> GhListCmdHint {
    let Some(words) = extract_final_simple_command(cmd, 0) else {
        return GhListCmdHint::Unknown;
    };
    let refs: Vec<&str> = words.iter().map(String::as_str).collect();
    if justless_views::cli_views::kind_tag(&refs) == Some("forge_list") {
        return GhListCmdHint::Supported(words);
    }
    if is_rejected_gh_list_command(&refs) {
        return GhListCmdHint::ExplicitMachineMode;
    }
    GhListCmdHint::Unknown
}

fn is_rejected_gh_list_command(words: &[&str]) -> bool {
    let tail = skip_leading_cmd_wrappers(words);
    let Some((&prog_raw, rest)) = tail.split_first() else {
        return false;
    };
    if normalized_prog_name(prog_raw) != "gh" {
        return false;
    }
    let mut args = rest;
    while let Some((&arg, next)) = args.split_first() {
        if ["-R", "--repo", "--hostname"].contains(&arg)
            && next.first().is_some_and(|v| !v.starts_with('-'))
        {
            args = &next[1..];
        } else if arg.starts_with("--repo=") || arg.starts_with("--hostname=") {
            args = next;
        } else {
            break;
        }
    }
    matches!(args, ["pr" | "issue" | "run", "list" | "ls", ..])
}

fn looks_like_iso_utc_ts(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 19
        && b[0..4].iter().all(u8::is_ascii_digit)
        && b[4] == b'-'
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[7] == b'-'
        && b[8..10].iter().all(u8::is_ascii_digit)
        && b[10] == b'T'
        && b[11..13].iter().all(u8::is_ascii_digit)
        && b[13] == b':'
        && b[14..16].iter().all(u8::is_ascii_digit)
}

fn detect_gh_list_candidate(text: &str) -> Option<&'static [&'static str]> {
    let clean_lines: Vec<Cow<'_, str>> = text
        .lines()
        .map(|l| strip_ansi_cow(l.trim_end_matches('\r')))
        .collect();
    let non_empty: Vec<&str> = clean_lines
        .iter()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .collect();
    if non_empty.len() < 5 {
        return None;
    }

    let mut idx = 0usize;
    let mut preamble_kind: Option<&'static [&'static str]> = None;
    if non_empty[0].starts_with("Showing ") {
        let lower = non_empty[0].to_ascii_lowercase();
        if lower.contains(" pull request") {
            preamble_kind = Some(&["gh", "pr", "list"]);
        } else if lower.contains(" issue") {
            preamble_kind = Some(&["gh", "issue", "list"]);
        }
        idx = 1;
    }

    if let Some(&hdr) = non_empty.get(idx) {
        let cols: Vec<&str> = if hdr.contains('\t') {
            hdr.split('\t').map(str::trim).collect()
        } else {
            CLOUD_TABLE_COL_RE
                .find_iter(hdr)
                .map(|m| m.as_str())
                .collect()
        };
        let has = |name: &str| cols.contains(&name);
        let rows = &non_empty[idx + 1..];

        // 1. TTY `gh run list` header (`STATUS  TITLE  WORKFLOW  BRANCH  EVENT  ID  ...`)
        if has("STATUS")
            && has("TITLE")
            && has("WORKFLOW")
            && has("BRANCH")
            && has("EVENT")
            && has("ID")
            && rows.len() >= 4
        {
            return Some(&["gh", "run", "list"]);
        }

        // 2. TTY `gh pr list` / `gh issue list` header (`ID  TITLE  BRANCH|LABELS  ...`)
        if has("ID") && has("TITLE") && rows.len() >= 4 {
            let hash_rows = rows
                .iter()
                .filter(|r| {
                    r.strip_prefix('#')
                        .and_then(|rest| rest.split_whitespace().next())
                        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
                })
                .count();
            if hash_rows.saturating_mul(5) >= rows.len().saturating_mul(4) {
                if let Some(kind) = preamble_kind {
                    return Some(kind);
                }
                if has("BRANCH") {
                    return Some(&["gh", "pr", "list"]);
                }
                if has("LABELS") && has("UPDATED") {
                    return Some(&["gh", "issue", "list"]);
                }
            }
        }
    }

    // 3. Non-TTY tab-separated `gh run list` / `gh pr list` / `gh issue list`.
    if non_empty.len() < 6 {
        return None;
    }
    let mut run_rows = 0usize;
    let mut pr_rows = 0usize;
    let mut issue_rows = 0usize;
    for &line in &non_empty {
        if !line.contains('\t') {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').map(str::trim).collect();
        if cols.len() >= 7
            && matches!(
                cols[0],
                "completed" | "in_progress" | "queued" | "waiting" | "requested" | "pending"
            )
            && matches!(
                cols[1],
                "" | "success"
                    | "failure"
                    | "cancelled"
                    | "skipped"
                    | "timed_out"
                    | "action_required"
                    | "startup_failure"
                    | "neutral"
                    | "stale"
            )
            && cols
                .get(6)
                .or_else(|| cols.get(5))
                .is_some_and(|id| id.len() >= 6 && id.bytes().all(|b| b.is_ascii_digit()))
        {
            run_rows += 1;
            continue;
        }
        if cols.len() >= 4
            && !cols[0].is_empty()
            && cols[0].bytes().all(|b| b.is_ascii_digit())
            && cols.last().is_some_and(|ts| looks_like_iso_utc_ts(ts))
        {
            if matches!(cols[3], "OPEN" | "CLOSED" | "MERGED" | "DRAFT") {
                pr_rows += 1;
            } else if matches!(cols[1], "OPEN" | "CLOSED") {
                issue_rows += 1;
            }
        }
    }
    let total = non_empty.len();
    if run_rows >= 6 && run_rows.saturating_mul(5) >= total.saturating_mul(4) {
        return Some(&["gh", "run", "list"]);
    }
    if pr_rows >= 6 && pr_rows.saturating_mul(5) >= total.saturating_mul(4) {
        return Some(&["gh", "pr", "list"]);
    }
    if issue_rows >= 6 && issue_rows.saturating_mul(5) >= total.saturating_mul(4) {
        return Some(&["gh", "issue", "list"]);
    }
    None
}

// ---------------------------------------------------------------------------
// 11. `cargo deny check` / `cargo-deny check` display gate (parity with `filters.rs`)

fn cargo_deny_extract_format<'a>(
    arg: &'a str,
    iter: &mut std::iter::Peekable<std::slice::Iter<'a, &'a str>>,
) -> Option<Option<&'a str>> {
    let (flag, inline) = arg
        .split_once('=')
        .map_or((arg, None), |(f, v)| (f, Some(v)));
    if flag == "--format" || flag == "-f" {
        let val = inline.or_else(|| iter.next_if(|next| !next.starts_with('-')).copied());
        return Some(val);
    }
    if let Some(attached) = arg.strip_prefix("-f")
        && !attached.is_empty()
        && !arg.starts_with("--")
    {
        return Some(Some(attached));
    }
    None
}

/// Mirrors `justless_shell::filters::cargo_deny_check_display`: returns `true`
/// only for human-readable `check` invocations (rejecting `-f`/`--format` other
/// than `human`, `--json`, `-o`/`--output`, `-g`/`--graph`, non-`check`
/// subcommands such as `fetch`/`init`/`list`/`repair`, and `-h`/`--help`/`-V`).
fn cargo_deny_check_display(args: &[&str]) -> bool {
    let mut iter = args.iter().peekable();
    let mut saw_check = false;
    while let Some(&arg) = iter.next() {
        if arg == "--" {
            break;
        }
        if let Some(val) = cargo_deny_extract_format(arg, &mut iter) {
            if val != Some("human") {
                return false;
            }
            continue;
        }
        let (flag, inline) = arg
            .split_once('=')
            .map_or((arg, None), |(f, v)| (f, Some(v)));
        if matches!(
            flag,
            "-h" | "--help" | "-V" | "--version" | "--json" | "-o" | "--output" | "-g" | "--graph"
        ) || (arg.starts_with("-o") && arg.len() > 2 && !arg.starts_with("--"))
            || (arg.starts_with("-g") && arg.len() > 2 && !arg.starts_with("--"))
        {
            return false;
        }
        if inline.is_none()
            && matches!(
                flag,
                "-L" | "--log-level"
                    | "--manifest-path"
                    | "-c"
                    | "--config"
                    | "--feature-depth"
                    | "--target"
                    | "-F"
                    | "--features"
                    | "--color"
                    | "-A"
                    | "--allow"
                    | "-W"
                    | "--warn"
                    | "-D"
                    | "--deny"
            )
        {
            let _ = iter.next_if(|next| !next.starts_with('-'));
            continue;
        }
        if arg.starts_with('-') {
            continue;
        }
        if !saw_check {
            if arg == "check" {
                saw_check = true;
            } else {
                return false;
            }
        }
    }
    saw_check
}

fn is_rejected_cargo_deny_cmd_hint(cmd: &str) -> bool {
    let Some(words) = extract_final_simple_command(cmd, 0) else {
        return false;
    };
    let refs: Vec<&str> = words.iter().map(String::as_str).collect();
    let tail = skip_leading_cmd_wrappers(&refs);
    let Some((&prog_raw, rest)) = tail.split_first() else {
        return false;
    };
    match normalized_prog_name(prog_raw).as_str() {
        "cargo-deny" => !cargo_deny_check_display(rest),
        "cargo" => match cargo_subcommand_args(rest) {
            ["deny", deny_args @ ..] => !cargo_deny_check_display(deny_args),
            _ => false,
        },
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Unit tests

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_ripgrep_output(lines: usize) -> String {
        let files = [
            "crates/billing/src/invoice.rs",
            "crates/billing/src/ledger.rs",
            "crates/billing/src/checkout.rs",
            "crates/billing/src/settlement.rs",
            "crates/billing/src/webhooks.rs",
            "crates/billing/src/retry.rs",
        ];
        let mut out = String::new();
        for i in 0..lines {
            let file = files[i % files.len()];
            let ln = 10 + (i / files.len()) * 7;
            out.push_str(&format!(
                "{file}:{ln}:    let settlement_result = dispatch_payment_intent(ctx, invoice_id, amount_cents, currency_code)?;\n"
            ));
        }
        out
    }

    fn sample_find_listing(entries: usize) -> String {
        let dirs = [
            "crates/api/src/handlers",
            "crates/api/src/models",
            "crates/api/src/middleware",
            "crates/worker/src/jobs",
            "crates/worker/src/queues",
            "web/src/components/checkout",
            "web/src/hooks",
            "docs/architecture",
        ];
        let mut out = String::new();
        for i in 0..entries {
            let dir = dirs[i % dirs.len()];
            let ext = if dir.starts_with("web/") {
                "tsx"
            } else if dir.starts_with("docs/") {
                "md"
            } else {
                "rs"
            };
            out.push_str(&format!("{dir}/module_component_handler_{i:03}.{ext}\n"));
        }
        out
    }

    fn sample_ls_la_output(rows: usize) -> String {
        let mut out = String::from("total 2048\n");
        for i in 0..rows {
            let ext = match i % 3 {
                0 => "rs",
                1 => "ts",
                _ => "md",
            };
            out.push_str(&format!(
                "-rw-r--r--  1 developer  staff  {:>6} Dec 12 10:{:02} service_module_file_{i:03}.{ext}\n",
                1200 + i * 37,
                i % 60
            ));
        }
        out
    }

    fn sample_clippy_output(warnings: usize) -> String {
        let mut out = String::from("    Checking billing v0.1.0 (/workspace/crates/billing)\n");
        out.push_str(
            "error[E0308]: mismatched types\n \
             --> src/ledger.rs:42:12\n  \
              |\n\
             42 |     return \"invalid\";\n  \
              |            ^^^^^^^^^ expected `i64`, found `&str`\n\n",
        );
        for i in 0..warnings {
            let file = format!("src/handler_{:02}.rs", i % 6);
            let line = 10 + i * 5;
            out.push_str(&format!(
                "warning: unneeded `return` statement\n \
                 --> {file}:{line}:5\n  \
                  |\n\
                 {line} |     return total_cents;\n  \
                  |     ^^^^^^^^^^^^^^^^^^^\n  \
                  |\n  \
                  = help: for further information visit https://rust-lang.github.io/rust-clippy/master/index.html#needless_return\n  \
                  = note: `#[warn(clippy::needless_return)]` on by default\n\n"
            ));
        }
        out.push_str(&format!(
            "warning: `billing` (lib) generated {warnings} warnings\n\
             error: could not compile `billing` (lib) due to 1 previous error; {warnings} warnings emitted\n"
        ));
        out
    }

    fn sample_cargo_test_output(passing: usize) -> String {
        let mut out = String::from(
            "    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.42s\n\
             \x20    Running unittests src/lib.rs (target/debug/deps/billing-abc123)\n\n",
        );
        out.push_str(&format!("running {} tests\n", passing + 1));
        for i in 0..passing {
            out.push_str(&format!(
                "test billing::settlement::test_valid_case_{i:03} ... ok\n"
            ));
        }
        out.push_str("test billing::settlement::test_negative_refund ... FAILED\n\n");
        out.push_str(
            "failures:\n\n\
             ---- billing::settlement::test_negative_refund stdout ----\n\
             thread 'billing::settlement::test_negative_refund' panicked at crates/billing/src/settlement.rs:88:9:\n\
             assertion `left == right` failed\n  \
               left: -500\n \
              right: 0\n\
             note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace\n\n\
             failures:\n    \
             billing::settlement::test_negative_refund\n\n",
        );
        out.push_str(&format!(
            "test result: FAILED. {passing} passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.31s\n"
        ));
        out
    }

    fn sample_pytest_output(passing: usize) -> String {
        let mut out = String::from(
            "============================= test session starts ==============================\n\
             platform darwin -- Python 3.12.4, pytest-8.3.2\n\
             collected 51 items\n\n",
        );
        for i in 0..passing {
            out.push_str(&format!(
                "tests/test_billing_pipeline.py::test_settlement_case_{i:03} PASSED [ {:>2}%]\n",
                (i * 100) / (passing + 1)
            ));
        }
        out.push_str(
            "tests/test_billing_pipeline.py::test_currency_overflow FAILED [100%]\n\n\
             =================================== FAILURES ===================================\n\
             ___________________________ test_currency_overflow _____________________________\n\n\
             \x20   def test_currency_overflow():\n\
             >       assert convert_cents(100, 'JPY') == 1000\n\
             E       AssertionError: assert 100 == 1000\n\
             E        +  where 100 = convert_cents(100, 'JPY')\n\n\
             tests/test_billing_pipeline.py:142: AssertionError\n\
             =========================== short test summary info ============================\n\
             FAILED tests/test_billing_pipeline.py::test_currency_overflow - AssertionError: assert 100 == 1000\n\
             ========================= 1 failed, 50 passed in 0.48s =========================\n",
        );
        out
    }

    fn sample_go_test_output(passing: usize) -> String {
        let mut out = String::new();
        for i in 0..passing {
            out.push_str(&format!(
                "=== RUN   TestSettlementCase{i:03}\n--- PASS: TestSettlementCase{i:03} (0.00s)\n"
            ));
        }
        out.push_str(
            "=== RUN   TestNegativeRefund\n\
             \x20   settlement_test.go:74: expected 0, got -500\n\
             --- FAIL: TestNegativeRefund (0.01s)\n\
             FAIL\n\
             FAIL\tgithub.com/acme/billing/settlement\t0.142s\n",
        );
        for i in 0..12 {
            out.push_str(&format!(
                "ok  \tgithub.com/acme/billing/pkg{i:02}\t0.015s\n"
            ));
        }
        out
    }

    #[test]
    fn compacts_ripgrep_search_output_with_high_reduction_and_proxy_line_refs() {
        let dir = tempfile::tempdir().unwrap();
        let raw = sample_ripgrep_output(120);
        assert!(raw.len() > 12_000);
        let out = compact_search(&raw, 3900, dir.path()).expect("search compacted");
        let saved_pct = (raw.len() - out.len()) * 100 / raw.len();
        assert!(
            saved_pct >= 70,
            "expected >=70% reduction, got {saved_pct}% ({} -> {})\n{out}",
            raw.len(),
            out.len()
        );
        assert!(out.starts_with("search: 120 matches in 6 files"), "{out}");
        assert!(out.contains("invoice.rs (20)"), "{out}");
        assert!(out.contains("[L"), "{out}");
        assert!(!out.contains("[stdout:"), "must not leak stdout tag: {out}");
    }

    #[test]
    fn compacts_heading_grouped_ripgrep_output() {
        let dir = tempfile::tempdir().unwrap();
        let mut raw = String::new();
        for f in 0..6 {
            raw.push_str(&format!("crates/core/src/mod_{f:02}.rs\n"));
            for l in 0..20 {
                raw.push_str(&format!(
                    "{}:    let value = compute_invoice_total(ledger_state, item_{l:02});\n",
                    10 + l * 3
                ));
            }
            raw.push('\n');
        }
        let out = compact_search(&raw, 3900, dir.path()).expect("heading search compacted");
        let saved_pct = (raw.len() - out.len()) * 100 / raw.len();
        assert!(saved_pct >= 70, "got {saved_pct}%\n{out}");
        assert!(out.starts_with("search: 120 matches in 6 files"), "{out}");
        assert!(!out.contains("[stdout:"), "{out}");
    }

    #[test]
    fn compacts_find_and_ls_la_listings_with_high_reduction() {
        let find_raw = sample_find_listing(140);
        assert!(find_raw.len() > 7_000);
        let find_out = compact_listing(&find_raw, 3900).expect("find listing compacted");
        let find_saved = (find_raw.len() - find_out.len()) * 100 / find_raw.len();
        assert!(
            find_saved >= 70,
            "expected >=70% reduction on find listing, got {find_saved}% ({} -> {})\n{find_out}",
            find_raw.len(),
            find_out.len()
        );
        assert!(
            find_out.starts_with("listing: 140 entries in 8 directories"),
            "{find_out}"
        );
        assert!(!find_out.contains("[stdout:"), "{find_out}");

        let ls_raw = sample_ls_la_output(160);
        assert!(ls_raw.len() > 11_000);
        let ls_out = compact_listing(&ls_raw, 3900).expect("ls -la listing compacted");
        let ls_saved = (ls_raw.len() - ls_out.len()) * 100 / ls_raw.len();
        assert!(
            ls_saved >= 70,
            "expected >=70% reduction on ls -la listing, got {ls_saved}% ({} -> {})\n{ls_out}",
            ls_raw.len(),
            ls_out.len()
        );
        assert!(
            ls_out.contains("default: -rw-r--r-- 1 developer:staff"),
            "{ls_out}"
        );
        assert!(!ls_out.contains("[stdout:"), "{ls_out}");
    }

    #[test]
    fn compacts_clippy_tsc_and_ruff_lint_diagnostics_grouped_by_rule() {
        let dir = tempfile::tempdir().unwrap();

        let clippy_raw = sample_clippy_output(45);
        assert!(clippy_raw.len() > 11_000);
        let clippy_out =
            compact_lint(&clippy_raw, 3900, dir.path()).expect("clippy lint compacted");
        let clippy_saved = (clippy_raw.len() - clippy_out.len()) * 100 / clippy_raw.len();
        assert!(clippy_saved >= 70, "got {clippy_saved}%\n{clippy_out}");
        assert!(clippy_out.contains("error E0308 ×1"), "{clippy_out}");
        assert!(clippy_out.contains("src/ledger.rs:42:12"), "{clippy_out}");
        assert!(
            clippy_out.contains("warning clippy::needless_return ×45"),
            "{clippy_out}"
        );
        assert!(!clippy_out.contains("[stdout:"), "{clippy_out}");

        // TypeScript `tsc` output
        let mut tsc_raw = String::new();
        for i in 0..60 {
            tsc_raw.push_str(&format!(
                "src/components/form_{:02}.tsx({},5): error TS2322: Type 'string' is not assignable to type 'number'.\n",
                i % 8,
                12 + i
            ));
        }
        let tsc_out = compact_lint(&tsc_raw, 3900, dir.path()).expect("tsc lint compacted");
        assert!(tsc_out.contains("error TS2322 ×60"), "{tsc_out}");
        assert!(!tsc_out.contains("[stdout:"), "{tsc_out}");

        // Ruff concise output
        let mut ruff_raw = String::new();
        for i in 0..60 {
            ruff_raw.push_str(&format!(
                "services/billing/worker_{:02}.py:{}:5: F401 [*] `os` imported but unused\n",
                i % 6,
                1 + i
            ));
        }
        let ruff_out = compact_lint(&ruff_raw, 3900, dir.path()).expect("ruff lint compacted");
        assert!(ruff_out.contains("warning F401 ×60"), "{ruff_out}");
        assert!(!ruff_out.contains("[stdout:"), "{ruff_out}");
    }

    #[test]
    fn compacts_cargo_test_pytest_and_go_test_with_failures_first() {
        let cargo_raw = sample_cargo_test_output(120);
        let cargo_out = compact_tests(&cargo_raw, 3900).expect("cargo test compacted");
        let cargo_saved = (cargo_raw.len() - cargo_out.len()) * 100 / cargo_raw.len();
        assert!(cargo_saved >= 70, "got {cargo_saved}%\n{cargo_out}");
        assert!(
            cargo_out.contains("billing::settlement::test_negative_refund"),
            "{cargo_out}"
        );
        assert!(
            cargo_out.contains("crates/billing/src/settlement.rs:88:9"),
            "{cargo_out}"
        );
        assert!(cargo_out.contains("120 passed; 1 failed"), "{cargo_out}");
        assert!(!cargo_out.contains("[stdout:"), "{cargo_out}");

        let pytest_raw = sample_pytest_output(50);
        let pytest_out = compact_tests(&pytest_raw, 3900).expect("pytest compacted");
        let pytest_saved = (pytest_raw.len() - pytest_out.len()) * 100 / pytest_raw.len();
        assert!(pytest_saved >= 70, "got {pytest_saved}%\n{pytest_out}");
        assert!(
            pytest_out.contains("test_currency_overflow"),
            "{pytest_out}"
        );
        assert!(pytest_out.contains("AssertionError"), "{pytest_out}");
        assert!(pytest_out.contains("50 passed"), "{pytest_out}");
        assert!(!pytest_out.contains("[stdout:"), "{pytest_out}");

        let go_raw = sample_go_test_output(80);
        let go_out = compact_tests(&go_raw, 3900).expect("go test compacted");
        let go_saved = (go_raw.len() - go_out.len()) * 100 / go_raw.len();
        assert!(go_saved >= 70, "got {go_saved}%\n{go_out}");
        assert!(go_out.contains("TestNegativeRefund"), "{go_out}");
        assert!(go_out.contains("settlement_test.go:74"), "{go_out}");
        assert!(go_out.contains("12 passed package(s)"), "{go_out}");
        assert!(!go_out.contains("[stdout:"), "{go_out}");
    }

    #[test]
    fn fail_closed_on_prose_timestamps_urls_code_yaml_and_already_compacted() {
        let dir = tempfile::tempdir().unwrap();

        // 1. Prose paragraphs with colons
        let prose = "Note: the settlement worker retries failed webhooks automatically.\n\
                     Reason: downstream providers may return HTTP 503 during deploys.\n\
                     Action: inspect metrics before escalating to on-call engineering.\n"
            .repeat(60);

        // 2. Clock timestamps (`12:34:56 ...`)
        let mut timestamps = String::new();
        for i in 0..100 {
            timestamps.push_str(&format!(
                "12:{:02}:{:02} worker tick completed batch={i} status=ok\n",
                i / 60,
                i % 60
            ));
        }

        // 3. URLs
        let mut urls = String::new();
        for i in 0..80 {
            urls.push_str(&format!(
                "https://api.example.com:8443/v1/settlements/batch_{i:03}/status\n"
            ));
        }

        // 4. Rust source code without `file_hint`
        let mut rust_code = String::new();
        for i in 0..80 {
            rust_code.push_str(&format!(
                "pub fn process_item_{i:02}(ctx: &Context, id: u64) -> Result<i64, Error> {{\n\
                     let value: i64 = ctx.lookup(id)?;\n\
                     Ok(value + {i})\n\
                 }}\n"
            ));
        }

        // 5. YAML config
        let mut yaml = String::from(
            "apiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: billing\nspec:\n  containers:\n",
        );
        for i in 0..80 {
            yaml.push_str(&format!(
                "    - name: worker-{i:02}\n      image: registry.internal/billing:v1.{i}\n      port: 8080\n"
            ));
        }

        // 6. Already-compacted `[justless ...]` payload
        let already = format!(
            "[justless recall {} · cached]\n{}",
            "a".repeat(64),
            sample_ripgrep_output(60)
        );

        // 7. Truncated failing cargo test where failure line is missing (must fail closed!)
        let mut broken_cargo = String::from("running 40 tests\n");
        for i in 0..39 {
            broken_cargo.push_str(&format!("test suite::ok_{i:02} ... ok\n"));
        }
        broken_cargo.push_str("test result: FAILED. 39 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.05s\n");

        for (label, payload) in [
            ("prose", &prose),
            ("timestamps", &timestamps),
            ("urls", &urls),
            ("rust_code", &rust_code),
            ("yaml", &yaml),
            ("already_compacted", &already),
            ("broken_cargo", &broken_cargo),
        ] {
            assert!(
                compact_tests(payload, 3900).is_none(),
                "{label} must NOT match compact_tests"
            );
            assert!(
                compact_lint(payload, 3900, dir.path()).is_none(),
                "{label} must NOT match compact_lint"
            );
            assert!(
                compact_search(payload, 3900, dir.path()).is_none(),
                "{label} must NOT match compact_search"
            );
            assert!(
                compact_listing(payload, 3900).is_none(),
                "{label} must NOT match compact_listing"
            );
        }
    }

    #[test]
    fn compacts_ripgrep_against_real_workspace_files_via_reports_search() {
        let dir = tempfile::tempdir().unwrap();
        let src_dir = dir.path().join("crates/billing/src");
        std::fs::create_dir_all(&src_dir).unwrap();
        for name in [
            "invoice.rs",
            "ledger.rs",
            "checkout.rs",
            "settlement.rs",
            "webhooks.rs",
            "retry.rs",
        ] {
            std::fs::write(src_dir.join(name), "// fixture\n").unwrap();
        }
        let raw = sample_ripgrep_output(120);
        let out = compact_search(&raw, 3900, dir.path()).expect("real-file search compacted");
        let saved_pct = (raw.len() - out.len()) * 100 / raw.len();
        assert!(saved_pct >= 70, "got {saved_pct}%\n{out}");
        assert!(out.starts_with("search: 120 matches in 6 files"), "{out}");
        assert!(out.contains("invoice.rs"), "{out}");
        assert!(out.contains("[L"), "{out}");
        assert!(!out.contains("[stdout:"), "{out}");
    }

    #[test]
    fn compacts_eslint_mypy_golangci_and_tree_ls_recursive() {
        let dir = tempfile::tempdir().unwrap();

        // ESLint file-header table
        let mut eslint_raw = String::new();
        for f in 0..5 {
            eslint_raw.push_str(&format!("/workspace/web/src/page_{f:02}.tsx\n"));
            for r in 0..12 {
                let sev = if r == 0 && f == 0 {
                    "error  "
                } else {
                    "warning"
                };
                let rule = if r == 0 && f == 0 {
                    "@typescript-eslint/no-explicit-any"
                } else {
                    "@typescript-eslint/no-unused-vars"
                };
                eslint_raw.push_str(&format!(
                    "  {}:5  {sev}  Identifier 'val_{r}' issue description  {rule}\n",
                    10 + r * 3
                ));
            }
            eslint_raw.push('\n');
        }
        eslint_raw.push_str("✖ 60 problems (1 error, 59 warnings)\n");
        let eslint_out = compact_lint(&eslint_raw, 3900, dir.path()).expect("eslint compacted");
        assert!(
            eslint_out.contains("error @typescript-eslint/no-explicit-any ×1"),
            "{eslint_out}"
        );
        assert!(
            eslint_out.contains("warning @typescript-eslint/no-unused-vars ×59"),
            "{eslint_out}"
        );
        assert!(!eslint_out.contains("[stdout:"), "{eslint_out}");

        // Mypy diagnostics
        let mut mypy_raw = String::new();
        for i in 0..50 {
            mypy_raw.push_str(&format!(
                "services/billing/calc_{:02}.py:{}: error: Incompatible types in assignment (expression has type \"str\", variable has type \"int\")  [assignment]\n",
                i % 5,
                10 + i
            ));
        }
        mypy_raw.push_str("Found 50 errors in 5 files (checked 18 source files)\n");
        let mypy_out = compact_lint(&mypy_raw, 3900, dir.path()).expect("mypy compacted");
        assert!(mypy_out.contains("error assignment ×50"), "{mypy_out}");
        assert!(!mypy_out.contains("[stdout:"), "{mypy_out}");

        // golangci-lint diagnostics
        let mut go_lint_raw = String::new();
        for i in 0..45 {
            go_lint_raw.push_str(&format!(
                "pkg/billing/store_{:02}.go:{}:14: Error return value of `tx.Rollback` is not checked (errcheck)\n",
                i % 5,
                20 + i
            ));
        }
        let go_lint_out =
            compact_lint(&go_lint_raw, 3900, dir.path()).expect("golangci-lint compacted");
        assert!(go_lint_out.contains("errcheck ×45"), "{go_lint_out}");
        assert!(!go_lint_out.contains("[stdout:"), "{go_lint_out}");

        // Recursive `ls -laR`
        let mut ls_r = String::new();
        for d in 0..6 {
            ls_r.push_str(&format!("./crates/mod_{d:02}/src:\ntotal 128\n"));
            for f in 0..20 {
                ls_r.push_str(&format!(
                    "-rw-r--r--  1 dev  staff  {:>5} Dec 12 10:{:02} handler_{f:02}.rs\n",
                    1024 + f * 17,
                    f
                ));
            }
            ls_r.push('\n');
        }
        let ls_r_out = compact_listing(&ls_r, 3900).expect("ls -laR compacted");
        let ls_r_saved = (ls_r.len() - ls_r_out.len()) * 100 / ls_r.len();
        assert!(ls_r_saved >= 70, "got {ls_r_saved}%\n{ls_r_out}");
        assert!(
            ls_r_out.starts_with("listing: 120 entries in 6 directories"),
            "{ls_r_out}"
        );
        assert!(!ls_r_out.contains("[stdout:"), "{ls_r_out}");

        // `tree` listing
        let mut tree_raw = String::from(".\n");
        for d in 0..4 {
            let branch = if d == 3 { "└──" } else { "├──" };
            let bar = if d == 3 { "    " } else { "│   " };
            tree_raw.push_str(&format!("{branch} dir_{d:02}\n"));
            for f in 0..25 {
                let leaf = if f == 24 { "└──" } else { "├──" };
                tree_raw.push_str(&format!("{bar}{leaf} module_item_{f:02}.rs\n"));
            }
        }
        tree_raw.push_str("\n4 directories, 100 files\n");
        let tree_out = compact_listing(&tree_raw, 3900).expect("tree compacted");
        let tree_saved = (tree_raw.len() - tree_out.len()) * 100 / tree_raw.len();
        assert!(tree_saved >= 70, "got {tree_saved}%\n{tree_out}");
        assert!(!tree_out.contains("[stdout:"), "{tree_out}");
    }

    #[test]
    fn compacts_vitest_jest_bare_cargo_test_and_pytest_with_embedded_traceback() {
        // Bare `cargo test` without `Running unittests ...` header
        let mut bare_cargo = String::from("running 101 tests\n");
        for i in 0..100 {
            bare_cargo.push_str(&format!("test billing::case_{i:03} ... ok\n"));
        }
        bare_cargo.push_str(
            "test billing::refund_fails ... FAILED\n\n\
             failures:\n\n\
             ---- billing::refund_fails stdout ----\n\
             thread 'billing::refund_fails' panicked at src/billing.rs:51:5:\n\
             assertion `left == right` failed\n  \
               left: 10\n \
              right: 20\n\n\
             failures:\n    \
             billing::refund_fails\n\n\
             test result: FAILED. 100 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.14s\n",
        );
        let bare_out = compact_tests(&bare_cargo, 3900).expect("bare cargo test compacted");
        assert!(bare_out.contains("billing::refund_fails"), "{bare_out}");
        assert!(bare_out.contains("src/billing.rs:51:5"), "{bare_out}");
        assert!(bare_out.contains("100 passed; 1 failed"), "{bare_out}");
        assert!(!bare_out.contains("[stdout:"), "{bare_out}");

        // Jest output with 40 PASS suites + 1 FAIL suite
        let mut jest_raw = String::new();
        for i in 0..40 {
            jest_raw.push_str(&format!("PASS src/billing/suite_{i:02}.test.ts\n"));
        }
        jest_raw.push_str(
            "FAIL src/billing/refund.test.ts\n\
             \x20 ● refund › rejects negative total\n\n\
             \x20   expect(received).toBe(expected) // Object.is equality\n\n\
             \x20   Expected: 0\n\
             \x20   Received: -500\n\n\
             \x20     at Object.<anonymous> (src/billing/refund.test.ts:42:21)\n\n\
             Test Suites: 1 failed, 40 passed, 41 total\n\
             Tests:       1 failed, 160 passed, 161 total\n\
             Snapshots:   0 total\n\
             Time:        2.41 s\n",
        );
        let jest_out = compact_tests(&jest_raw, 3900).expect("jest compacted");
        assert!(jest_out.contains("rejects negative total"), "{jest_out}");
        assert!(jest_out.contains("Expected: 0"), "{jest_out}");
        assert!(jest_out.contains("40 passed"), "{jest_out}");
        assert!(!jest_out.contains("[stdout:"), "{jest_out}");

        // Vitest output with 45 passing files + 1 failing file
        let mut vitest_raw = String::from(" RUN  v2.1.4 /workspace\n\n");
        for i in 0..45 {
            vitest_raw.push_str(&format!(
                " ✓ src/billing/case_{i:02}.test.ts (5 tests) 12ms\n"
            ));
        }
        vitest_raw.push_str(
            " ❯ src/billing/tax.test.ts (3 tests | 1 failed) 24ms\n\
             \x20  × tax > calculates vat\n\
             \x20    → expected 19 to be 20\n\n\
             ⎯⎯⎯⎯⎯⎯⎯ Failed Tests 1 ⎯⎯⎯⎯⎯⎯⎯\n\n\
             FAIL  src/billing/tax.test.ts > tax > calculates vat\n\
             AssertionError: expected 19 to be 20\n\
             \x20❯ src/billing/tax.test.ts:18:17\n\n\
             \x20Test Files  1 failed | 45 passed (46)\n\
             \x20     Tests  1 failed | 227 passed (228)\n",
        );
        let vitest_out = compact_tests(&vitest_raw, 3900).expect("vitest compacted");
        assert!(vitest_out.contains("calculates vat"), "{vitest_out}");
        assert!(vitest_out.contains("expected 19 to be 20"), "{vitest_out}");
        assert!(!vitest_out.contains("[stdout:"), "{vitest_out}");

        // Pytest with an embedded 30-frame Python traceback inside the 1 failing test
        let mut py_tb = String::from(
            "============================= test session starts ==============================\n\
             collected 51 items\n\n",
        );
        for i in 0..50 {
            py_tb.push_str(&format!(
                "tests/test_api.py::test_route_{i:03} PASSED [ {:>2}%]\n",
                i * 2
            ));
        }
        py_tb.push_str(
            "tests/test_api.py::test_charge_declined FAILED [100%]\n\n\
             =================================== FAILURES ===================================\n\
             ____________________________ test_charge_declined ______________________________\n\
             Traceback (most recent call last):\n",
        );
        for f in 0..25 {
            py_tb.push_str(&format!(
                "  File \"/usr/lib/python3.12/site-packages/starlette/mw_{f:02}.py\", line {}, in __call__\n    return await self.app(scope)\n",
                100 + f
            ));
        }
        py_tb.push_str(
            "  File \"services/billing/charge.py\", line 92, in execute_charge\n\
             \x20   raise ValueError('card expired')\n\
             E   ValueError: card expired\n\n\
             services/billing/charge.py:92: ValueError\n\
             =========================== short test summary info ============================\n\
             FAILED tests/test_api.py::test_charge_declined - ValueError: card expired\n\
             ========================= 1 failed, 50 passed in 0.91s =========================\n",
        );
        let py_out = compact_tests(&py_tb, 3900).expect("pytest with traceback compacted");
        assert!(py_out.contains("test_charge_declined"), "{py_out}");
        assert!(py_out.contains("ValueError: card expired"), "{py_out}");
        assert!(py_out.contains("services/billing/charge.py:92"), "{py_out}");
        assert!(!py_out.contains("[stdout:"), "{py_out}");
    }

    #[test]
    fn fail_closed_on_grep_matching_error_strings_stacktraces_and_truncated_failures() {
        let dir = tempfile::tempdir().unwrap();

        // Grep searching for `"error:"` across Rust files MUST route to search, NOT lint!
        let mut grep_errors = String::new();
        for i in 0..60 {
            grep_errors.push_str(&format!(
                "crates/api/src/mod_{:02}.rs:{}:    tracing::error!(\"error: downstream timeout on batch {i}\");\n",
                i % 6,
                15 + i * 2
            ));
        }
        assert!(
            compact_lint(&grep_errors, 3900, dir.path()).is_none(),
            "grep matching error strings must NOT trigger lint"
        );
        let grep_out =
            compact_search(&grep_errors, 3900, dir.path()).expect("grep must route to search");
        assert!(
            grep_out.starts_with("search: 60 matches in 6 files"),
            "{grep_out}"
        );

        // Standalone Python traceback must NOT match test/lint/search/listing (leaves it for stacktrace::collapse!)
        let mut tb = String::from("Traceback (most recent call last):\n");
        for i in 0..80 {
            tb.push_str(&format!(
                "  File \"/usr/lib/python3.12/site-packages/pkg/layer_{i:02}.py\", line {}, in run\n    return nxt()\n",
                50 + i
            ));
        }
        tb.push_str("ValueError: unexpected negative balance\n");
        assert!(compact_tests(&tb, 3900).is_none());
        assert!(compact_lint(&tb, 3900, dir.path()).is_none());
        assert!(compact_search(&tb, 3900, dir.path()).is_none());
        assert!(compact_listing(&tb, 3900).is_none());

        // Truncated pytest reporting `2 failed` with zero parsed failures MUST fail closed!
        let mut broken_pytest = String::from(
            "============================= test session starts ==============================\n\
             collected 52 items\n\n",
        );
        for i in 0..50 {
            broken_pytest.push_str(&format!("tests/test_a.py::test_ok_{i:02} PASSED\n"));
        }
        broken_pytest.push_str(
            "========================= 2 failed, 50 passed in 0.40s =========================\n",
        );
        assert!(
            compact_tests(&broken_pytest, 3900).is_none(),
            "pytest with unparsed failures must fail closed"
        );
    }

    #[test]
    fn compacts_tflint_bandit_semgrep_helm_lint_and_cargo_deny_live() {
        let dir = tempfile::tempdir().unwrap();

        // 1. TFLint default output
        let mut tflint_raw = String::from("12 issue(s) found:\n\n");
        for i in 0..10 {
            tflint_raw.push_str(&format!(
                "Warning: `t2.micro` is not a valid instance type (aws_instance_invalid_type)\n\n  on modules/svc_{i:02}/main.tf line {}:\n  {}:   instance_type = \"t2.micro\"\n\nReference: https://github.com/terraform-linters/tflint-ruleset-aws/blob/v0.21.1/docs/rules/aws_instance_invalid_type.md\n\n",
                10 + i,
                10 + i
            ));
        }
        for i in 0..2 {
            tflint_raw.push_str(&format!(
                "Error: Missing version constraint for provider \"aws\" in `required_providers` (terraform_required_providers)\n\n  on modules/svc_{i:02}/versions.tf line 1:\n   1: resource \"aws_instance\" \"web\" {{\n\nReference: https://github.com/terraform-linters/tflint-ruleset-terraform/blob/v0.5.0/docs/rules/terraform_required_providers.md\n\n"
            ));
        }
        let tf_out = compact_lint(&tflint_raw, 3900, dir.path()).expect("tflint compacted");
        assert!(
            tf_out.contains("error terraform_required_providers ×2"),
            "{tf_out}"
        );
        assert!(
            tf_out.contains("warning aws_instance_invalid_type ×10"),
            "{tf_out}"
        );
        assert!(tf_out.contains("[L"), "{tf_out}");
        assert!(!tf_out.contains("[stdout:"), "{tf_out}");

        // 2. Bandit output
        let mut bandit_raw =
            String::from("Run started:2026-12-27 05:00:00.123456\n\nTest results:\n");
        for i in 0..8 {
            bandit_raw.push_str(&format!(
                ">> Issue: [B101:assert_used] Use of assert detected. The enclosed code will be removed when compiling to optimised byte code.\n   Severity: Low   Confidence: High\n   CWE: CWE-703 (https://cwe.mitre.org/data/definitions/703.html)\n   Location: src/mod_{i:02}.py:{}:4\n   More Info: https://bandit.readthedocs.io/en/1.7.9/plugins/b101_assert_used.html\n{}\t    assert ok\n\n--------------------------------------------------\n",
                20 + i,
                20 + i
            ));
        }
        for i in 0..2 {
            bandit_raw.push_str(&format!(
                ">> Issue: [B602:subprocess_popen_with_shell_equals_true] subprocess call with shell=True identified, security issue.\n   Severity: High   Confidence: High\n   CWE: CWE-78 (https://cwe.mitre.org/data/definitions/78.html)\n   Location: src/runner_{i:02}.py:18:4\n   More Info: https://bandit.readthedocs.io/en/1.7.9/plugins/b602_subprocess_popen_with_shell_equals_true.html\n18\t    subprocess.Popen(cmd, shell=True)\n\n--------------------------------------------------\n"
            ));
        }
        bandit_raw.push_str("\nCode scanned:\n\tTotal lines of code: 910\n\nRun metrics:\n\tTotal issues (by severity):\n\t\tUndefined: 0\n\t\tLow: 8\n\t\tMedium: 0\n\t\tHigh: 2\nFiles skipped (0):\n");
        let bandit_out = compact_lint(&bandit_raw, 3900, dir.path()).expect("bandit compacted");
        assert!(
            bandit_out.contains("error B602:subprocess_popen_with_shell_equals_true ×2  [High]"),
            "{bandit_out}"
        );
        assert!(
            bandit_out.contains("warning B101:assert_used ×8  [Low]"),
            "{bandit_out}"
        );
        assert!(!bandit_out.contains("[stdout:"), "{bandit_out}");

        // 3. Semgrep output
        let mut semgrep_raw = String::from(
            "┌──── ○○○ ────┐\n│ Scan Status │\n└─────────────┘\n  Scanning 20 files tracked by git with 64 Code rules:\n\n",
        );
        for i in 0..6 {
            semgrep_raw.push_str(&format!(
                "    src/api/handler_{i:02}.py\n   ❯❯❱ python.lang.security.audit.hardcoded-jwt-secret\n        Hardcoded JWT secret detected.\n        Details: https://sg.run/1234\n\n         {}┆ SECRET = \"hardcoded\"\n\n",
                10 + i
            ));
        }
        semgrep_raw.push_str(
            "┌──────────────┐\n│ Scan Summary │\n└──────────────┘\n✅ Scan completed successfully.\n • Findings: 6 (6 blocking)\nRan 64 rules on 20 files: 6 findings.\n",
        );
        let semgrep_out = compact_lint(&semgrep_raw, 3900, dir.path()).expect("semgrep compacted");
        assert!(
            semgrep_out.contains("error python.lang.security.audit.hardcoded-jwt-secret ×6"),
            "{semgrep_out}"
        );
        assert!(!semgrep_out.contains("[stdout:"), "{semgrep_out}");

        // 4. Helm lint output
        let mut helm_raw = String::new();
        for i in 0..5 {
            helm_raw.push_str(&format!(
                "==> Linting ./charts/svc_{i:02}\n[INFO] Chart.yaml: icon is recommended\n[WARNING] templates/deployment.yaml: object name does not conform to Kubernetes naming requirements\n[ERROR] templates/service.yaml: parse error at (svc_{i:02}/templates/service.yaml:12): unclosed action\n\n"
            ));
        }
        helm_raw.push_str("5 chart(s) linted, 5 chart(s) failed\n");
        let helm_out = compact_lint(&helm_raw, 3900, dir.path()).expect("helm lint compacted");
        assert!(
            helm_out.contains("error [ERROR] parse-error ×5"),
            "{helm_out}"
        );
        assert!(
            helm_out.contains("warning [WARNING] k8s-naming ×5"),
            "{helm_out}"
        );
        assert!(!helm_out.contains("[stdout:"), "{helm_out}");

        // 5. `cargo deny check` output
        let mut deny_raw = String::new();
        for i in 0..6 {
            deny_raw.push_str(&format!(
                "error[unlicensed]: failed to satisfy license requirements\n   ┌─ Cargo.toml:{}:1\n   │\n{} │ dep_{i:02} = \"1.0\"\n   │ ─── license expression was not encountered\n   │\n   = dep_{i:02} v1.0.0\n     └── app v0.1.0\n\n",
                10 + i * 2,
                10 + i * 2
            ));
        }
        deny_raw.push_str("advisories ok, bans ok, licenses FAILED, sources ok\n");
        let deny_out = compact_lint(&deny_raw, 3900, dir.path()).expect("cargo deny compacted");
        assert!(deny_out.contains("error unlicensed ×6"), "{deny_out}");
        assert!(
            deny_out.contains("advisories ok, bans ok, licenses FAILED, sources ok"),
            "{deny_out}"
        );
        assert!(!deny_out.contains("[stdout:"), "{deny_out}");
    }

    #[test]
    fn proxy_live_compacts_bazel_minitest_zig_and_mocha_tests() {
        // 1. Bazel test
        let mut bazel_raw = String::from(
            "INFO: Analyzed 40 targets (12 packages loaded, 300 targets configured).\n\
             INFO: Found 40 test targets...\n",
        );
        for i in 1..=39 {
            bazel_raw.push_str(&format!(
                "//services/auth:token_test_{i:02}                                  (cached) PASSED in 0.2s\n"
            ));
        }
        bazel_raw.push_str(concat!(
            "//services/orders:checkout_test                                          FAILED in 1.4s\n",
            "  /private/var/tmp/_bazel_dev/testlogs/services/orders/checkout_test/test.log\n",
            "Executed 39 out of 40 tests: 39 tests pass and 1 fails locally.\n",
        ));
        let bazel_out = compact_tests(&bazel_raw, 3900).expect("bazel compacted");
        assert!(
            bazel_out.contains("//services/orders:checkout_test"),
            "{bazel_out}"
        );
        assert!(bazel_out.contains("[L42-L43]"), "{bazel_out}");
        assert!(!bazel_out.contains("[stdout:"), "{bazel_out}");
        assert!(bazel_out.len() * 4 < bazel_raw.len(), "{bazel_out}");

        // 2. Minitest / Rails test
        let mut minitest_raw = String::from(
            "Running 60 tests in a single process (parallelization threshold is 50)\n\
             Run options: --seed 42109\n\n\
             # Running:\n\n",
        );
        for i in 1..=59 {
            minitest_raw.push_str(&format!("OrderTest#test_ok_case_{i:02} = 0.01 s = .\n"));
        }
        minitest_raw.push_str(concat!(
            "\nFinished in 1.123456s, 53.4066 runs/s, 120.1650 assertions/s.\n\n",
            "  1) Failure:\n",
            "OrderTest#test_applies_vat [test/models/order_test.rb:14]:\n",
            "Expected: 120\n",
            "  Actual: 100\n\n",
            "60 runs, 135 assertions, 1 failures, 0 errors, 0 skips\n",
        ));
        let minitest_out = compact_tests(&minitest_raw, 3900).expect("minitest compacted");
        assert!(
            minitest_out.contains("OrderTest#test_applies_vat"),
            "{minitest_out}"
        );
        assert!(
            minitest_out.contains("Expected: 120, Actual: 100"),
            "{minitest_out}"
        );
        assert!(minitest_out.contains("--seed 42109"), "{minitest_out}");
        assert!(!minitest_out.contains("[stdout:"), "{minitest_out}");
        assert!(
            minitest_out.len() * 4 < minitest_raw.len(),
            "{minitest_out}"
        );

        // 3. Zig test
        let mut zig_raw = String::new();
        for i in 1..=47 {
            zig_raw.push_str(&format!("{i}/48 test.parse_case_{i:02}...OK\n"));
        }
        zig_raw.push_str(concat!(
            "48/48 test.calculate_vat...FAIL (TestExpectedEqual)\n",
            "/workspace/src/tax.zig:42:5: 0x104a2b3c in calculateVat (test)\n",
            "    return error.TestExpectedEqual;\n",
            "47 passed; 0 skipped; 1 failed.\n",
        ));
        let zig_out = compact_tests(&zig_raw, 3900).expect("zig compacted");
        assert!(zig_out.contains("test.calculate_vat"), "{zig_out}");
        assert!(zig_out.contains("/workspace/src/tax.zig:42:5"), "{zig_out}");
        assert!(zig_out.contains("[L48-L50]"), "{zig_out}");
        assert!(!zig_out.contains("[stdout:"), "{zig_out}");
        assert!(zig_out.len() * 4 < zig_raw.len(), "{zig_out}");

        // 4. Mocha
        let mut mocha_raw = String::from("\n  OrderService\n");
        for i in 1..=48 {
            mocha_raw.push_str(&format!("    ✓ computes subtotal case #{i:02} (2ms)\n"));
        }
        mocha_raw.push_str(concat!(
            "    1) applies VAT to EU orders\n",
            "    - skips legacy tax\n\n",
            "  48 passing (182ms)\n",
            "  1 pending\n",
            "  1 failing\n\n",
            "  1) OrderService\n",
            "       applies VAT to EU orders:\n",
            "     AssertionError: expected 100 to equal 120\n",
            "      + expected - actual\n",
            "      -100\n",
            "      +120\n",
            "      at Context.<anonymous> (test/orders.test.js:42:14)\n",
        ));
        let mocha_out = compact_tests(&mocha_raw, 3900).expect("mocha compacted");
        assert!(
            mocha_out.contains("OrderService > applies VAT to EU orders"),
            "{mocha_out}"
        );
        assert!(
            mocha_out.contains("test/orders.test.js:42:14"),
            "{mocha_out}"
        );
        assert!(
            mocha_out.contains("48 passing (182ms), 1 pending, 1 failing"),
            "{mocha_out}"
        );
        assert!(!mocha_out.contains("[stdout:"), "{mocha_out}");
        assert!(mocha_out.len() * 4 < mocha_raw.len(), "{mocha_out}");

        // 5. Fail-closed on prose mentioning test counts.
        let prose = "We ran 48 passing checks in the staging environment.\n\
                     Also executed 10 tests in docs and reviewed 1 failing metric.\n\
                     Nothing here is structured test runner output.\n\
                     Line four of plain prose.\n\
                     Line five of plain prose.\n\
                     Line six of plain prose.\n";
        assert!(compact_tests(prose, 3900).is_none());
    }

    fn sample_cargo_tree_output() -> String {
        let mut out = String::from("billing-api v0.4.2 (/workspace/billing-api)\n");
        for i in 0..14 {
            let syn_ver = if i % 5 == 0 { "v1.0.109" } else { "v2.0.87" };
            out.push_str(&format!(
                "├── billing-crate-{i:02} v1.{i}.0\n\
                 │   ├── serde v1.0.215\n\
                 │   │   └── serde_derive v1.0.215 (proc-macro)\n\
                 │   │       ├── proc-macro2 v1.0.89\n\
                 │   │       │   └── unicode-ident v1.0.13\n\
                 │   │       ├── quote v1.0.37\n\
                 │   │       │   └── proc-macro2 v1.0.89 (*)\n\
                 │   │       └── syn {syn_ver}\n\
                 │   │           ├── proc-macro2 v1.0.89 (*)\n\
                 │   │           ├── quote v1.0.37 (*)\n\
                 │   │           └── unicode-ident v1.0.13 (*)\n\
                 │   └── tokio v1.40.0\n\
                 │       ├── bytes v1.7.2\n\
                 │       ├── mio v1.0.2\n\
                 │       │   └── libc v0.2.159\n\
                 │       └── pin-project-lite v0.2.14\n"
            ));
        }
        out.push_str(
            "[dev-dependencies]\n\
             └── tempfile v3.13.0\n\
             \x20   ├── cfg-if v1.0.0\n\
             \x20   └── fastrand v2.1.1\n",
        );
        out
    }

    fn sample_npm_ls_output() -> String {
        let mut out = String::from("web-console@1.2.0 /workspace/web-console\n");
        out.push_str("├── UNMET PEER DEPENDENCY react@^18.0.0\n");
        for i in 0..14 {
            out.push_str(&format!(
                "├─┬ @acme/feature-{i:02}@2.{i}.0\n\
                 │ ├─┬ express@4.21.1\n\
                 │ │ ├─┬ body-parser@1.20.3\n\
                 │ │ │ ├── bytes@3.1.2\n\
                 │ │ │ ├── debug@2.6.9\n\
                 │ │ │ │ └── ms@2.0.0\n\
                 │ │ │ └── raw-body@2.5.2\n\
                 │ │ ├── cookie@0.7.1\n\
                 │ │ └── debug@2.6.9 deduped\n\
                 │ └── semver@7.6.3\n"
            ));
        }
        out.push_str("└── lodash@4.17.21 deduped\n");
        out
    }

    fn sample_poetry_tree_output() -> String {
        let mut out = String::from(
            "Warning: The lock file is not up to date with the latest changes in pyproject.toml.\n",
        );
        for i in 0..10 {
            let core_ver = if i == 9 { "2.20.1" } else { "2.23.4" };
            out.push_str(&format!(
                "service-pkg-{i:02} 1.{i}.0 Internal HTTP and validation framework package #{i} for billing workers\n\
                 ├── pydantic >=1.7.4,<3.0.0\n\
                 │   ├── annotated-types >=0.4.0\n\
                 │   ├── pydantic-core {core_ver}\n\
                 │   │   └── typing-extensions >=4.6.0\n\
                 │   └── typing-extensions >=4.6.1\n\
                 └── starlette >=0.37.2,<0.40.0\n\
                 \x20   └── anyio >=3.4.0,<5\n\
                 \x20       ├── idna >=2.8\n\
                 \x20       └── sniffio >=1.1\n"
            ));
        }
        out
    }

    fn sample_dotnet_package_output() -> String {
        let mut out = String::from(
            "Project 'Billing.Api' has the following package references\n\
             \x20  [net8.0]: \n\
             \x20  Top-level Package                     Requested   Resolved\n\
             \x20  > Microsoft.AspNetCore.OpenApi        8.0.8       8.0.8\n\
             \x20  > Newtonsoft.Json                     13.0.1      13.0.1\n\
             \x20  > Serilog.AspNetCore                  8.0.2       8.0.2   (A)\n\n\
             \x20  Transitive Package                                Resolved\n",
        );
        for i in 1..=45 {
            out.push_str(&format!(
                "   > Microsoft.Extensions.Component{i:02}            8.0.0\n"
            ));
        }
        for i in 1..=40 {
            out.push_str(&format!(
                "   > System.Runtime.Feature{i:02}                    8.0.4\n"
            ));
        }
        out.push_str("   > Polly                                           8.4.1\n");
        out
    }

    fn sample_flutter_pub_deps_output() -> String {
        let mut out = String::from(
            "Dart SDK 3.5.4\n\
             Flutter SDK 3.24.5\n\
             billing_mobile 1.0.0+1\n\
             dependencies:\n",
        );
        for i in 0..14 {
            out.push_str(&format!(
                "├── feature_module_{i:02} 1.{i}.0\n\
                 │   ├── http 1.2.2\n\
                 │   │   ├── async 2.11.0\n\
                 │   │   ├── http_parser 4.0.2\n\
                 │   │   │   ├── collection 1.18.0\n\
                 │   │   │   ├── source_span 1.10.0\n\
                 │   │   │   └── typed_data 1.3.2\n\
                 │   │   └── meta 1.15.0\n\
                 │   └── provider 6.1.2\n\
                 │       └── nested 1.0.0\n"
            ));
        }
        out.push_str("└── intl 0.19.0\n");
        out
    }

    #[test]
    fn compacts_polyglot_dependency_trees_with_and_without_cmd_hints() {
        let cargo = sample_cargo_tree_output();
        let npm = sample_npm_ls_output();
        let poetry = sample_poetry_tree_output();
        let dotnet = sample_dotnet_package_output();
        let flutter = sample_flutter_pub_deps_output();

        // 1. Pure content-based auto-detection (cmd_hint = None).
        for (label, raw, expected_prefix, expected_detail) in [
            (
                "cargo",
                &cargo,
                "cargo tree: billing-api v0.4.2",
                "syn (v1.0.109",
            ),
            (
                "npm",
                &npm,
                "npm ls: web-console@1.2.0",
                "UNMET PEER DEPENDENCY",
            ),
            ("poetry", &poetry, "poetry show --tree:", "pydantic-core"),
            ("dotnet", &dotnet, "dotnet list package:", "Microsoft.* ×45"),
            (
                "flutter",
                &flutter,
                "flutter pub deps: billing_mobile 1.0.0+1",
                "Flutter SDK 3.24.5",
            ),
        ] {
            let out = compact_deptree(raw, 3900, None)
                .unwrap_or_else(|| panic!("{label} should auto-compact via deptree"));
            assert!(
                out.starts_with(expected_prefix),
                "{label} prefix mismatch:\n{out}"
            );
            assert!(
                out.contains(expected_detail),
                "{label} missing `{expected_detail}`:\n{out}"
            );
            assert!(
                out.contains("[L"),
                "{label} missing [L...] pointers:\n{out}"
            );
            assert!(
                !out.contains("[stdout:"),
                "{label} must rewrite [stdout:] to [L]:\n{out}"
            );
            let pct = (raw.len() - out.len()) * 100 / raw.len();
            assert!(pct >= 65, "{label} saved only {pct}%:\n{out}");
        }

        // 2. Command-hint assisted inverted mode (`cargo tree -i syn`) and chained `cd && ...`.
        let cargo_inv = "\
syn v2.0.87
├── serde_derive v1.0.215 (proc-macro)
│   └── serde v1.0.215
│       ├── api-server v0.1.0 (/home/dev/enterprise-monorepo/crates/api-server)
│       ├── cli-tool v0.1.0 (/home/dev/enterprise-monorepo/crates/cli-tool)
│       └── worker-svc v0.1.0 (/home/dev/enterprise-monorepo/crates/worker-svc)
├── thiserror-impl v1.0.64 (proc-macro)
│   └── thiserror v1.0.64
│       └── api-server v0.1.0 (/home/dev/enterprise-monorepo/crates/api-server)
├── clap_derive v4.5.18 (proc-macro)
│   └── clap v4.5.20
│       └── cli-tool v0.1.0 (/home/dev/enterprise-monorepo/crates/cli-tool)
[build-dependencies]
├── tree-sitter-rust v0.23.0
│   └── api-server v0.1.0 (/home/dev/enterprise-monorepo/crates/api-server)
├── tree-sitter-python v0.25.0
│   └── api-server v0.1.0 (/home/dev/enterprise-monorepo/crates/api-server)
├── tree-sitter-go v0.25.0
│   └── api-server v0.1.0 (/home/dev/enterprise-monorepo/crates/api-server)
└── tree-sitter-bash v0.25.0
    └── api-server v0.1.0 (/home/dev/enterprise-monorepo/crates/api-server)
";
        let inv_out = compact_deptree(cargo_inv, 3900, Some("cd /repo && cargo tree -i syn 2>&1"))
            .expect("cargo tree -i with cmd_hint should compact in inverted mode");
        assert!(
            inv_out.starts_with("cargo tree -i: syn v2.0.87"),
            "{inv_out}"
        );
        assert!(!inv_out.contains("[stdout:"), "{inv_out}");

        // 3. Additional polyglot formats: go mod graph, pipdeptree, uv tree, mvn, gradle, mix, swift, composer.
        let mut go_graph = String::new();
        for i in 0..40 {
            go_graph.push_str(&format!(
                "github.com/acme/billing github.com/acme/service-{i:02}@v1.{i}.0\n\
                 github.com/acme/service-{i:02}@v1.{i}.0 github.com/pkg/errors@v0.9.1\n\
                 github.com/acme/service-{i:02}@v1.{i}.0 golang.org/x/sync@v0.8.0\n"
            ));
        }
        let go_out = compact_deptree(&go_graph, 3900, None).expect("go mod graph compacted");
        assert!(go_out.starts_with("go mod graph:"), "{go_out}");
        assert!(!go_out.contains("[stdout:"), "{go_out}");

        let mut uv_raw =
            String::from("Using Python 3.12.7 environment at: .venv\nbilling-app v0.1.0\n");
        for i in 0..12 {
            uv_raw.push_str(&format!(
                "├── worker-mod-{i:02} v1.{i}.0\n\
                 │   ├── pydantic v2.9.2 [required: >=2.7.0]\n\
                 │   │   ├── annotated-types v0.7.0 [required: >=0.6.0]\n\
                 │   │   └── typing-extensions v4.12.2 [required: >=4.6.0]\n\
                 │   └── anyio v4.6.2 [required: >=3.4.0] (*)\n"
            ));
        }
        uv_raw.push_str("(*) Package tree already displayed\n");
        let uv_out = compact_deptree(&uv_raw, 3900, None).expect("uv tree compacted");
        assert!(uv_out.starts_with("uv tree:"), "{uv_out}");
        assert!(!uv_out.contains("[stdout:"), "{uv_out}");

        let mut pip_raw = String::new();
        for i in 0..10 {
            pip_raw.push_str(&format!(
                "service-worker-{i:02}==1.{i}.0\n\
                 ├── requests [required: >=2.31.0, installed: 2.32.3]\n\
                 │   ├── certifi [required: >=2017.4.17, installed: 2024.8.30]\n\
                 │   ├── charset-normalizer [required: >=2,<4, installed: 3.4.0]\n\
                 │   ├── idna [required: >=2.5,<4, installed: 3.10]\n\
                 │   └── urllib3 [required: >=1.21.1,<3, installed: 2.2.3]\n\
                 └── pydantic [required: >=2.0, installed: 2.9.2]\n\
                 \x20   └── typing-extensions [required: >=4.6.1, installed: 4.12.2]\n"
            ));
        }
        let pip_out = compact_deptree(&pip_raw, 3900, None).expect("pipdeptree compacted");
        assert!(pip_out.starts_with("pipdeptree:"), "{pip_out}");
        assert!(!pip_out.contains("[stdout:"), "{pip_out}");

        // 4. Fail-closed checks: filesystem `tree`, prose, source code, Markdown bullets,
        //    JSON, and explicit machine-mode command flags must all return `None`.
        let mut fs_tree = String::from(".\n");
        for i in 0..25 {
            fs_tree.push_str(&format!(
                "├── crates/module_{i:02}\n│   ├── lib.rs\n│   └── tests.rs\n"
            ));
        }
        fs_tree.push_str("25 directories, 50 files\n");
        assert!(
            compact_deptree(&fs_tree, 3900, None).is_none(),
            "filesystem tree must NOT be claimed by deptree"
        );
        assert!(
            compact_listing(&fs_tree, 3900).is_some(),
            "filesystem tree should still compact via compact_listing"
        );

        let prose = "Dependency trees show transitive crates such as serde v1.0.215.\n\
                     We discussed how npm ls and cargo tree visualize graphs.\n\
                     This paragraph is ordinary engineering documentation.\n"
            .repeat(20);
        assert!(compact_deptree(&prose, 3900, None).is_none());

        let code = (0..60)
            .map(|i| format!("pub fn helper_{i:02}(v: &str) -> usize {{ v.len() + {i} }}\n"))
            .collect::<String>();
        assert!(compact_deptree(&code, 3900, None).is_none());

        let md_bullets = (0..60)
            .map(|i| format!("- Item {i}: summary note\n  - Sub-item {i}: extra detail\n"))
            .collect::<String>();
        assert!(compact_deptree(&md_bullets, 3900, None).is_none());

        assert!(compact_deptree("{\"dependencies\":{}}", 3900, None).is_none());
        // Explicit machine-mode command hints fail closed.
        assert!(compact_deptree(&cargo, 3900, Some("cargo tree --prefix none")).is_none());
        assert!(compact_deptree(&npm, 3900, Some("npm ls --long")).is_none());
        assert!(
            compact_deptree(&dotnet, 3900, Some("dotnet list package --format json")).is_none()
        );
    }

    #[test]
    fn compacts_oxlint_trivy_checkov_detekt_and_gitleaks_live_with_secret_safety() {
        let dir = tempfile::tempdir().unwrap();

        // 1. Oxlint (Unicode graphical + ASCII `x` / `,-[...]` + line >= 100 snippets).
        let mut oxlint_raw = String::new();
        for i in 0..8 {
            oxlint_raw.push_str(&format!(
                "  × typescript-eslint(no-explicit-any): Unexpected `any`. Specify a different type.\n\
                 \x20  ╭─[src/api_{i:02}.ts:{}:20]\n\
                 {} │ export function parse_{i:02}(\n\
                 {} │   payload: any,\n\
                 \x20   ·            ───\n\
                 {} │ ): void {{}}\n\
                 \x20   ╰────\n\
                 \x20 help: Use `unknown` instead.\n\n",
                104 + i,
                103 + i,
                104 + i,
                105 + i
            ));
        }
        for i in 0..6 {
            oxlint_raw.push_str(&format!(
                "  ⚠ eslint(no-unused-vars): Variable 'tmp_{i:02}' is declared but never used.\n\
                 \x20  ╭─[src/util_{i:02}.ts:{}:7]\n\
                 \x20 {} │ const tmp_{i:02} = 1;\n\
                 \x20   ·       ───────\n\
                 \x20   ╰────\n\n",
                12 + i,
                12 + i
            ));
        }
        oxlint_raw.push_str(
            "  x react-hooks(exhaustive-deps): React Hook useEffect has a missing dependency.\n\
             \x20  ,-[src/App.tsx:22:6]\n\
             \x2022 |   }, []);\n\
             \x20   `----\n\n\
             Found 6 warnings and 9 errors.\n\
             Finished in 14ms on 84 files with 92 rules using 8 threads.\n",
        );
        let oxlint_out = compact_lint(&oxlint_raw, 3900, dir.path()).expect("oxlint compacted");
        assert!(
            oxlint_out.contains("error typescript-eslint(no-explicit-any) ×8"),
            "{oxlint_out}"
        );
        assert!(
            oxlint_out.contains("error react-hooks(exhaustive-deps) ×1"),
            "{oxlint_out}"
        );
        assert!(
            oxlint_out.contains("warning eslint(no-unused-vars) ×6"),
            "{oxlint_out}"
        );
        assert!(oxlint_out.contains("[L1-L8]"), "{oxlint_out}");
        assert!(!oxlint_out.contains("[stdout:"), "{oxlint_out}");

        // 2. Trivy fs vulnerability tables (Unicode box + ASCII `+---+`, wrapped cells, CRITICAL > HIGH > MEDIUM > LOW).
        let trivy_vuln_raw = "\
2026-12-27T09:00:00Z\tINFO\t[vuln] Vulnerability scanning is enabled
2026-12-27T09:00:00Z\tINFO\t[secret] Secret scanning is enabled
2026-12-27T09:00:01Z\tINFO\tNumber of language-specific files\tnum=2

web/package-lock.json (npm)
===========================
Total: 5 (UNKNOWN: 0, LOW: 1, MEDIUM: 1, HIGH: 2, CRITICAL: 1)

┌──────────────────┬────────────────┬──────────┬────────┬───────────────────┬───────────────┬──────────────────────────────────────────────┐
│     Library      │ Vulnerability  │ Severity │ Status │ Installed Version │ Fixed Version │                    Title                     │
├──────────────────┼────────────────┼──────────┼────────┼───────────────────┼───────────────┼──────────────────────────────────────────────┤
│ lodash           │ CVE-2021-23337 │ HIGH     │ fixed  │ 4.17.15           │ 4.17.21       │ lodash: command injection via template       │
│                  │                │          │        │                   │               │ https://avd.aquasec.com/nvd/cve-2021-23337   │
├──────────────────┼────────────────┼──────────┼────────┼───────────────────┼───────────────┼──────────────────────────────────────────────┤
│ express          │ CVE-2024-29041 │ MEDIUM   │ fixed  │ 4.18.2            │ 4.19.2        │ express: open redirect vulnerability         │
│                  │                │          │        │                   │               │ https://avd.aquasec.com/nvd/cve-2024-29041   │
├──────────────────┼────────────────┼──────────┼────────┼───────────────────┼───────────────┼──────────────────────────────────────────────┤
│ minimist         │ CVE-2021-44906 │ LOW      │ fixed  │ 1.2.5             │ 1.2.6         │ minimist: prototype pollution                │
│                  │                │          │        │                   │               │ https://avd.aquasec.com/nvd/cve-2021-44906   │
├──────────────────┼────────────────┼──────────┼────────┼───────────────────┼───────────────┼──────────────────────────────────────────────┤
│ axios            │ CVE-2023-45857 │ CRITICAL │ fixed  │ 0.27.2            │ 1.6.0,        │ axios: CSRF vulnerability exposing           │
│                  │                │          │        │                   │ 0.28.0        │ XSRF-TOKEN header                            │
│                  │                │          │        │                   │               │ https://avd.aquasec.com/nvd/cve-2023-45857   │
├──────────────────┼────────────────┼──────────┼────────┼───────────────────┼───────────────┼──────────────────────────────────────────────┤
│ semver           │ CVE-2022-25883 │ HIGH     │ fixed  │ 7.3.5             │ 7.5.2         │ nodejs-semver: regular expression denial     │
│                  │                │          │        │                   │               │ https://avd.aquasec.com/nvd/cve-2022-25883   │
└──────────────────┴────────────────┴──────────┴────────┴───────────────────┴───────────────┴──────────────────────────────────────────────┘

api/package-lock.json (npm)
===========================
Total: 1 (UNKNOWN: 0, LOW: 0, MEDIUM: 0, HIGH: 1, CRITICAL: 0)

+--------+----------------+----------+-------------------+---------------+----------------------------------------+
| Library| Vulnerability  | Severity | Installed Version | Fixed Version | Title                                  |
+--------+----------------+----------+-------------------+---------------+----------------------------------------+
| lodash | CVE-2021-23337 | HIGH     | 4.17.15           | 4.17.21       | lodash: command injection via template |
+--------+----------------+----------+-------------------+---------------+----------------------------------------+
";
        let trivy_vuln_out =
            compact_lint(trivy_vuln_raw, 3900, dir.path()).expect("trivy fs compacted");
        let crit_pos = trivy_vuln_out
            .find("error CVE-2023-45857 ×1  [CRITICAL]")
            .expect(&trivy_vuln_out);
        let high_pos = trivy_vuln_out
            .find("error CVE-2021-23337 ×2  [HIGH]")
            .expect(&trivy_vuln_out);
        let med_pos = trivy_vuln_out
            .find("warning CVE-2024-29041 ×1  [MEDIUM]")
            .expect(&trivy_vuln_out);
        assert!(
            crit_pos < high_pos && high_pos < med_pos,
            "{trivy_vuln_out}"
        );
        assert!(trivy_vuln_out.contains("[L21-L23]"), "{trivy_vuln_out}");
        assert!(!trivy_vuln_out.contains("[stdout:"), "{trivy_vuln_out}");

        // 3. Trivy config misconfigurations + secret block (MUST NEVER leak raw secret snippet!).
        let trivy_secret_val =
            ["CUSTOM_SECRET_TOKEN=", "ultra_sensitive_", "trivy_987654"].concat();
        let trivy_cfg_raw = format!(
            "\
2026-12-27T09:00:00Z\tINFO\t[misconfig] Misconfiguration scanning is enabled

Dockerfile (dockerfile)
=======================
Tests: 24 (SUCCESSES: 22, FAILURES: 2)
Failures: 2 (UNKNOWN: 0, LOW: 0, MEDIUM: 1, HIGH: 1, CRITICAL: 0)

DS002 (HIGH): Specify at least 1 USER command in Dockerfile with non-root user as argument
═════════════════════════════════════════════════════════════════════════════════════════
Running containers with 'root' user can lead to a container escape situation.

See https://avd.aquasec.com/misconfig/ds002
─────────────────────────────────────────────────────────────────────────────────────────
 Dockerfile:1-18
─────────────────────────────────────────────────────────────────────────────────────────
   1 ┌ FROM node:20-alpine
   2 │ WORKDIR /app
  18 └ CMD [\"node\", \"server.js\"]
─────────────────────────────────────────────────────────────────────────────────────────

DS026 (MEDIUM): Add HEALTHCHECK instruction in your Dockerfile
══════════════════════════════════════════════════════════════
You should add HEALTHCHECK instruction in your docker container images.

See https://avd.aquasec.com/misconfig/ds026
──────────────────────────────────────────────────────────────
 Dockerfile:1-18
──────────────────────────────────────────────────────────────

infra/storage.tf (terraform)
============================
Tests: 10 (SUCCESSES: 9, FAILURES: 1)
Failures: 1 (UNKNOWN: 0, LOW: 0, MEDIUM: 0, HIGH: 0, CRITICAL: 1)

AVD-AWS-0086 (CRITICAL): S3 Bucket does not block public access
═══════════════════════════════════════════════════════════════
Public access to S3 buckets should be blocked.

See https://avd.aquasec.com/misconfig/avd-aws-0086
───────────────────────────────────────────────────────────────
 infra/storage.tf:12-24
───────────────────────────────────────────────────────────────
  12 ┌ resource \"aws_s3_bucket\" \"assets\" {{
  24 └ }}
───────────────────────────────────────────────────────────────

config.env (secrets)
====================
Total: 1 (UNKNOWN: 0, LOW: 0, MEDIUM: 0, HIGH: 1, CRITICAL: 0)

HIGH: AWS (aws-access-key-id)
═════════════════════════════
AWS Access Key ID
─────────────────────────────
 config.env:4
─────────────────────────────
   4 [ {trivy_secret_val}
─────────────────────────────
"
        );
        let trivy_cfg_out =
            compact_lint(&trivy_cfg_raw, 3900, dir.path()).expect("trivy config compacted");
        assert!(
            trivy_cfg_out.contains("error AVD-AWS-0086 ×1  [CRITICAL]"),
            "{trivy_cfg_out}"
        );
        assert!(
            trivy_cfg_out.contains("error DS002 ×1  [HIGH]"),
            "{trivy_cfg_out}"
        );
        assert!(
            trivy_cfg_out.contains("error aws-access-key-id ×1  [HIGH]"),
            "{trivy_cfg_out}"
        );
        assert!(trivy_cfg_out.contains("[L"), "{trivy_cfg_out}");
        assert!(!trivy_cfg_out.contains("[stdout:"), "{trivy_cfg_out}");
        assert!(
            !trivy_cfg_out.contains(&trivy_secret_val),
            "trivy config proxy compaction must never echo raw secrets:\n{trivy_cfg_out}"
        );

        // 4. Checkov (FAILED checks grouped by CKV_*, PASSED checks omitted, HCL snippets folded).
        let checkov_raw = "\
       _               _
   ___| |__   ___  ___| | _______   __
  / __| '_ \\ / _ \\/ __| |/ / _ \\ \\ / /
 | (__| | | |  __/ (__|   < (_) \\ V /
  \\___|_| |_|\\___|\\___|_|\\_\\___/ \\_/

By Prisma Cloud | version: 3.2.142

terraform scan results:

Passed checks: 42, Failed checks: 4, Skipped checks: 1

Check: CKV_AWS_18: \"Ensure the S3 bucket has access logging enabled\"
\tFAILED for resource: aws_s3_bucket.logs
\tFile: /infra/s3.tf:1-14
\tGuide: https://docs.prismacloud.io/aws/s3-13-enable-logging

\t\t1  | resource \"aws_s3_bucket\" \"logs\" {
\t\t2  |   bucket = \"acme-logs\"
\t\t14 | }

Check: CKV_AWS_18: \"Ensure the S3 bucket has access logging enabled\"
\tFAILED for resource: aws_s3_bucket.assets
\tFile: /infra/s3.tf:16-28
\tGuide: https://docs.prismacloud.io/aws/s3-13-enable-logging

\t\t16 | resource \"aws_s3_bucket\" \"assets\" {
\t\t28 | }

Check: CKV_AWS_20: \"S3 Bucket has an ACL defined which allows public READ access.\"
\tFAILED for resource: aws_s3_bucket_acl.public
\tFile: /infra/s3.tf:30-35
\tGuide: https://docs.prismacloud.io/aws/s3-1-acl

Check: CKV_AWS_19: \"Ensure all data stored in the S3 bucket is securely encrypted at rest\"
\tPASSED for resource: aws_s3_bucket.logs
\tFile: /infra/s3.tf:1-14

Check: CKV_K8S_43: \"Image should use digest\"
\tFAILED for resource: Deployment.default.api
\tFile: /k8s/deploy.yaml:1-42
\tGuide: https://docs.prismacloud.io/k8s/image-digest
";
        let checkov_out = compact_lint(checkov_raw, 3900, dir.path()).expect("checkov compacted");
        assert!(checkov_out.contains("error CKV_AWS_18 ×2"), "{checkov_out}");
        assert!(checkov_out.contains("error CKV_AWS_20 ×1"), "{checkov_out}");
        assert!(checkov_out.contains("error CKV_K8S_43 ×1"), "{checkov_out}");
        assert!(!checkov_out.contains("CKV_AWS_19"), "{checkov_out}");
        assert!(checkov_out.contains("[L13-L20]"), "{checkov_out}");
        assert!(!checkov_out.contains("[stdout:"), "{checkov_out}");

        // 4b. Checkov with explicit `Severity: LOW` warning-only failed checks.
        let mut checkov_low_raw = String::from(
            "terraform scan results:\n\nPassed checks: 10, Failed checks: 6, Skipped checks: 0\n\n",
        );
        for i in 0..6 {
            checkov_low_raw.push_str(&format!(
                "Check: CKV_AWS_144: \"Ensure that S3 bucket has cross-region replication enabled\"\n\
                 \tFAILED for resource: aws_s3_bucket.bucket_{i:02}\n\
                 \tFile: /infra/s3_{i:02}.tf:1-12\n\
                 \tSeverity: LOW\n\
                 \tGuide: https://docs.prismacloud.io/aws/s3-replication\n\n\
                 \t\t1  | resource \"aws_s3_bucket\" \"bucket_{i:02}\" {{\n\
                 \t\t12 | }}\n\n"
            ));
        }
        let checkov_low_out =
            compact_lint(&checkov_low_raw, 3900, dir.path()).expect("warning-only checkov");
        assert!(
            checkov_low_out.contains("warning CKV_AWS_144 ×6"),
            "{checkov_low_out}"
        );
        assert!(!checkov_low_out.contains("[stdout:"), "{checkov_low_out}");

        // 5. Detekt (rulesets, potential-bugs errors ahead of style/complexity warnings).
        let detekt_raw = "\
potential-bugs - 20min debt
\tUnsafeCast - [cast] at /repo/src/main/kotlin/com/acme/Parser.kt:18:12 - Signature=Parser.kt$Parser$parse
\tUnsafeCast - [cast] at /repo/src/main/kotlin/com/acme/Codec.kt:44:9 - Signature=Codec.kt$Codec$decode
complexity - 10min debt
\tLongMethod - [handleRequest] at /repo/src/main/kotlin/com/acme/ApiHandler.kt:42:5 - Signature=ApiHandler.kt$ApiHandler$handleRequest
\tLongMethod - [processOrder] at /repo/src/main/kotlin/com/acme/OrderService.kt:88:5 - Signature=OrderService.kt$OrderService$processOrder
style - 15min debt
\tMagicNumber - [42] at /repo/src/main/kotlin/com/acme/Pricing.kt:19:21
\tMagicNumber - [100] at /repo/src/main/kotlin/com/acme/Pricing.kt:27:14
\tMagicNumber - [250] at /repo/src/main/kotlin/com/acme/Pricing.kt:35:18

Overall debt: 45min

potential-bugs - 2 findings
complexity - 2 findings
style - 3 findings
Analysis failed with 7 weighted issues.
";
        let detekt_out = compact_lint(detekt_raw, 3900, dir.path()).expect("detekt compacted");
        let bug_pos = detekt_out
            .find("error potential-bugs/UnsafeCast ×2")
            .expect(&detekt_out);
        let style_pos = detekt_out
            .find("warning style/MagicNumber ×3")
            .expect(&detekt_out);
        assert!(bug_pos < style_pos, "{detekt_out}");
        assert!(detekt_out.contains("[L2]"), "{detekt_out}");
        assert!(!detekt_out.contains("[stdout:"), "{detekt_out}");

        // 6. Gitleaks (groups by RuleID, links exact `[LA-LB]` spans, NEVER leaks raw secrets!).
        let secret_a = ["MY_PRIVATE_", "RAW_CREDENTIAL_", "ALPHA9999"].concat();
        let secret_b = ["MY_PRIVATE_", "RAW_CREDENTIAL_", "BETA8888"].concat();
        let secret_c = ["MY_PRIVATE_", "RAW_CREDENTIAL_", "GAMMA7777"].concat();
        let gitleaks_raw = format!(
            "\
    ○
    │╲
    │ ○
    ○ ░
    ░    gitleaks

Finding:     AWS_KEY={secret_a}
Secret:      {secret_a}
RuleID:      aws-access-token
Entropy:     3.684184
File:        config/aws.env
Line:        12
Fingerprint: a1b2c3d4:config/aws.env:aws-access-token:12

Finding:     TOKEN={secret_b}
Secret:      {secret_b}
RuleID:      github-pat
Entropy:     4.123456
File:        scripts/deploy.sh
Line:        44
Commit:      9f8e7d6c5b4a3210fedcba9876543210abcdef01
Author:      Alice Dev
Email:       alice@example.com
Date:        2026-12-20T10:15:00Z
Message:     temp token commit
Fingerprint: 9f8e7d6c5b4a3210:scripts/deploy.sh:github-pat:44

Finding:     BACKUP={secret_c}
Secret:      {secret_c}
RuleID:      github-pat
Entropy:     4.250000
File:        scripts/release.sh
StartLine:   19
Fingerprint: 11223344:scripts/release.sh:github-pat:19

9:22AM INF 42 commits scanned.
9:22AM INF scan completed in 182ms
9:22AM WRN leaks found: 3
"
        );
        let gitleaks_out =
            compact_lint(&gitleaks_raw, 3900, dir.path()).expect("gitleaks compacted");
        assert!(
            gitleaks_out.contains("error github-pat ×2  secret leak detected"),
            "{gitleaks_out}"
        );
        assert!(
            gitleaks_out.contains("error aws-access-token ×1  secret leak detected"),
            "{gitleaks_out}"
        );
        assert!(gitleaks_out.contains("[L7-L13]"), "{gitleaks_out}");
        assert!(gitleaks_out.contains("[L15-L26]"), "{gitleaks_out}");
        assert!(!gitleaks_out.contains("[stdout:"), "{gitleaks_out}");
        for forbidden in [
            secret_a.as_str(),
            secret_b.as_str(),
            secret_c.as_str(),
            "AWS_KEY=",
            "TOKEN=",
            "BACKUP=",
            "temp token commit",
        ] {
            assert!(
                !gitleaks_out.contains(forbidden),
                "gitleaks proxy compaction must never echo {forbidden:?}:\n{gitleaks_out}"
            );
        }
    }

    #[test]
    fn fail_closed_on_wave27_json_sarif_xml_prose_non_verbose_gitleaks_and_passed_checkov() {
        let dir = tempfile::tempdir().unwrap();

        let trivy_json = r#"{"SchemaVersion": 2, "Results": [{"Target": "package-lock.json", "Vulnerabilities": [{"VulnerabilityID": "CVE-2021-23337", "Severity": "HIGH"}]}]}"#;
        let sarif = r#"{"$schema": "https://json.schemastore.org/sarif-2.1.0.json", "version": "2.1.0", "runs": [{"tool": {"driver": {"name": "gitleaks"}}, "results": []}]}"#;
        let checkov_json = r#"[{"check_type": "terraform", "results": {"failed_checks": [{"check_id": "CKV_AWS_18"}]}}]"#;
        let detekt_xml = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<checkstyle version=\"4.3\"><file name=\"App.kt\"/></checkstyle>\n";
        let gitleaks_non_verbose = "\
    ○
    │╲
    │ ○
    ○ ░
    ░    gitleaks

9:22AM INF 42 commits scanned.
9:22AM INF scan completed in 182ms
9:22AM WRN leaks found: 2
";
        let checkov_all_passed = "\
terraform scan results:

Passed checks: 3, Failed checks: 0, Skipped checks: 0

Check: CKV_AWS_19: \"Ensure S3 bucket is encrypted\"
\tPASSED for resource: aws_s3_bucket.a
\tFile: /infra/s3.tf:1-10

Check: CKV_AWS_20: \"Ensure S3 bucket is not public\"
\tPASSED for resource: aws_s3_bucket.b
\tFile: /infra/s3.tf:12-20
";
        let prose_security = "\
Security review notes for Q4 release:
Check: verify that CKV_AWS_18 and CVE-2021-23337 are tracked in Jira.
Finding: our gitleaks CI job runs on pull requests against main.
RuleID: custom-team-policy is documented in the wiki.
File: docs/security-runbook.md explains rotation steps.
x todo-item: review detekt rulesets before next sprint.
"
        .repeat(12);
        let iso_logs = (0..60)
            .map(|i| {
                format!(
                    "2026-12-27T09:00:{:02}Z\tINFO\tworker processed request_id={i}\n",
                    i % 60
                )
            })
            .collect::<String>();

        for (label, payload) in [
            ("trivy_json", trivy_json),
            ("sarif", sarif),
            ("checkov_json", checkov_json),
            ("detekt_xml", detekt_xml),
            ("gitleaks_non_verbose", gitleaks_non_verbose),
            ("checkov_all_passed", checkov_all_passed),
            ("prose_security", &prose_security),
            ("iso_logs", &iso_logs),
        ] {
            assert!(
                compact_lint(payload, 3900, dir.path()).is_none(),
                "{label} must fail closed in compact_lint"
            );
        }

        // Multi-line secret payload in Gitleaks must NEVER leak stray PEM or secret lines.
        let gitleaks_multiline_secret = "\
    ○
    │╲
    │ ○
    ○ ░
    ░    gitleaks

Finding:     -----BEGIN PRIVATE KEY-----
STRAY_UNMATCHED_PEM_LINE_SECRET_XYZ123
Secret:      RAW_SECRET_ABC
RuleID:      private-key
File:        keys/id.pem
Line:        1

Finding:     TOKEN=RAW_SECRET_DEF
Secret:      RAW_SECRET_DEF
RuleID:      github-pat
File:        scripts/deploy.sh
Line:        10

9:22AM WRN leaks found: 2
";
        if let Some(out) = compact_lint(gitleaks_multiline_secret, 3900, dir.path()) {
            for forbidden in [
                "BEGIN PRIVATE KEY",
                "STRAY_UNMATCHED_PEM_LINE_SECRET_XYZ123",
                "RAW_SECRET_ABC",
                "RAW_SECRET_DEF",
            ] {
                assert!(
                    !out.contains(forbidden),
                    "gitleaks leaked {forbidden:?}:\n{out}"
                );
            }
        }
    }

    #[test]
    fn normalize_proxy_refs_rewrites_bracketed_and_logview_repeat_tags() {
        let input = "\
stdout: summary line [stdout:4-18]
stderr: err line [stderr:42]
  [api] ERROR db timeout [stdout:12] [×5, first stdout:12, last stdout:99]
  [worker] ERROR panic [stderr:10-14] [×2, first stderr:10-14, last stderr:50-54]
  prose mentioning stdout:12 or [stdout:not-a-number] stays untouched
";
        let out = normalize_proxy_refs(input);
        assert!(out.contains("summary line [L4-L18]\n"), "{out}");
        assert!(out.contains("err line [L42]\n"), "{out}");
        assert!(
            out.contains("[api] ERROR db timeout [L12] [×5, first L12, last L99]\n"),
            "{out}"
        );
        assert!(
            out.contains("[worker] ERROR panic [L10-L14] [×2, first L10-L14, last L50-L54]\n"),
            "{out}"
        );
        assert!(
            out.contains("prose mentioning stdout:12 or [stdout:not-a-number] stays untouched"),
            "{out}"
        );
        assert!(!out.contains("[stdout:4"), "{out}");
        assert!(!out.contains("[stderr:"), "{out}");
        assert!(!out.contains("first stdout:"), "{out}");
    }

    #[test]
    fn cloud_views_dispatch_by_cmd_hint_and_content_and_fail_closed_on_machine_or_prose() {
        // 1. `terraform validate` / `tofu validate`
        let mut tf_raw = String::new();
        for i in 0..8 {
            tf_raw.push_str(&format!(
                "╷\n│ Warning: Argument is deprecated\n│\n│   with module.net.aws_s3_bucket.b_{i:02},\n│   on modules/net/s3.tf line {}, in resource \"aws_s3_bucket\" \"b_{i:02}\":\n│   {}:   acl = \"private\"\n│\n│ Use the aws_s3_bucket_acl resource instead.\n╵\n",
                10 + i * 5,
                10 + i * 5
            ));
        }
        tf_raw.push_str(
            "╷\n│ Error: Missing required argument\n│\n│   on main.tf line 22, in resource \"aws_instance\" \"web\":\n│   22: resource \"aws_instance\" \"web\" {\n│\n│ The argument \"ami\" is required, but no definition was found.\n╵\n",
        );
        let tf_hint = compact_cloud_view(&tf_raw, 4096, Some("tofu -chdir=infra validate"))
            .expect("tofu validate cmd_hint");
        assert!(tf_hint.starts_with("tofu validate:"), "{tf_hint}");
        assert!(
            tf_hint.contains("error Missing required argument ×1"),
            "{tf_hint}"
        );
        assert!(tf_hint.contains("[L"), "{tf_hint}");
        assert!(!tf_hint.contains("[stdout:"), "{tf_hint}");

        let tf_content =
            compact_cloud_view(&tf_raw, 4096, None).expect("terraform validate content");
        assert!(
            tf_content.starts_with("terraform validate:"),
            "{tf_content}"
        );
        assert!(!tf_content.contains("[stdout:"), "{tf_content}");
        assert!(compact_cloud_view(&tf_raw, 4096, Some("terraform validate -json")).is_none());
        assert!(
            compact_cloud_view(
                "{\"valid\":false,\"diagnostics\":[]}\n",
                4096,
                Some("terraform validate")
            )
            .is_none()
        );

        // 2. `kubectl rollout history` / `oc rollout history`
        let mut rollout_raw = String::from("deployment.apps/api\nREVISION  CHANGE-CAUSE\n");
        for rev in 1..=35 {
            rollout_raw.push_str(&format!("{rev:<10}<none>\n"));
        }
        rollout_raw.push_str(
            "36        kubectl set image deployment/api api=ghcr.io/acme/api:1.4.0 --record=true\n",
        );
        for rev in 37..=45 {
            rollout_raw.push_str(&format!("{rev:<10}<none>\n"));
        }
        rollout_raw.push_str(
            "46        kubectl set image deployment/api api=ghcr.io/acme/api:1.4.1 --record=true\n",
        );

        let oc_out = compact_cloud_view(
            &rollout_raw,
            4096,
            Some("oc -n prod rollout history deployment/api"),
        )
        .expect("oc rollout history cmd_hint");
        assert!(oc_out.starts_with("oc rollout history:"), "{oc_out}");
        assert!(
            oc_out.contains("#1..#35 (35 revisions, <none>) [L3-L37]"),
            "{oc_out}"
        );
        assert!(!oc_out.contains("[stdout:"), "{oc_out}");

        let rollout_content =
            compact_cloud_view(&rollout_raw, 4096, None).expect("rollout history content");
        assert!(
            rollout_content.starts_with("kubectl rollout history:"),
            "{rollout_content}"
        );
        assert!(!rollout_content.contains("[stdout:"), "{rollout_content}");
        assert!(
            compact_cloud_view(
                &rollout_raw,
                4096,
                Some("kubectl rollout history deploy/api --revision=4")
            )
            .is_none()
        );
        assert!(
            compact_cloud_view(
                &rollout_raw,
                4096,
                Some("kubectl rollout history deploy/api -o yaml")
            )
            .is_none()
        );

        // 3. `aws ec2 describe-instances` (`--output text` & `--output table`)
        let mut ec2_text = String::new();
        for i in 1..=20 {
            ec2_text.push_str(&format!(
                "RESERVATIONS\t123456789012\tr-{i:08x}\nINSTANCES\t0\tx86_64\ti-{i:016x}\tm6i.large\t10.0.1.{i}\nSTATE\t16\trunning\nTAGS\tName\tapi-node-{i:02}\n"
            ));
        }
        ec2_text.push_str(
            "RESERVATIONS\t123456789012\tr-deadbeef\nINSTANCES\t0\tx86_64\ti-00000000deadbeef\tc7g.xlarge\t10.0.2.9\nSTATE\t80\tstopped\nTAGS\tName\tbatch-worker-01\n",
        );
        let ec2_out = compact_cloud_view(&ec2_text, 4096, None).expect("aws ec2 text content");
        assert!(
            ec2_out.contains("i-00000000deadbeef (batch-worker-01)"),
            "{ec2_out}"
        );
        assert!(ec2_out.contains("running (m6i.large) ×20"), "{ec2_out}");
        assert!(!ec2_out.contains("[stdout:"), "{ec2_out}");
        assert!(
            compact_cloud_view(
                &ec2_text,
                4096,
                Some("aws ec2 describe-instances --output json")
            )
            .is_none()
        );
        assert!(compact_cloud_view(&ec2_text, 4096, Some("aws sts get-caller-identity")).is_none());

        let mut cfn_table = String::from(
            "-------------------------------------------------------------------------------------------\n\
             |                                   DescribeStackEvents                                   |\n\
             +---------------------------+----------------------+-----------------------+--------------+\n\
             | LogicalResourceId         | ResourceStatus       | ResourceType          | Reason       |\n\
             +---------------------------+----------------------+-----------------------+--------------+\n",
        );
        for i in 1..=18 {
            cfn_table.push_str(&format!(
                "| WorkerRole{i:02}              | CREATE_COMPLETE      | AWS::IAM::Role        |              |\n"
            ));
        }
        cfn_table.push_str(
            "| BillingDbCluster          | CREATE_FAILED        | AWS::RDS::DBCluster   | Quota limit  |\n\
             +---------------------------+----------------------+-----------------------+--------------+\n",
        );
        let cfn_tbl_out =
            compact_cloud_view(&cfn_table, 4096, None).expect("aws cfn table content");
        assert!(cfn_tbl_out.contains("BillingDbCluster"), "{cfn_tbl_out}");
        assert!(cfn_tbl_out.contains("CREATE_FAILED"), "{cfn_tbl_out}");
        assert!(!cfn_tbl_out.contains("[stdout:"), "{cfn_tbl_out}");

        // 4. `gcloud sql instances list`
        let mut gcloud_sql = String::from(
            "NAME            DATABASE_VERSION  LOCATION       TIER              PRIMARY_ADDRESS  STATUS\n",
        );
        for i in 1..=14 {
            gcloud_sql.push_str(&format!(
                "pg-prod-{i:02}      POSTGRES_16       us-central1-a  db-custom-4-16384 10.10.0.{i:<3}      RUNNABLE\n"
            ));
        }
        gcloud_sql.push_str(
            "pg-staging-01   POSTGRES_16       us-central1-b  db-custom-2-8192  10.10.1.9        SUSPENDED\n",
        );
        let sql_out = compact_cloud_view(&gcloud_sql, 4096, None).expect("gcloud sql content");
        assert!(sql_out.contains("pg-staging-01"), "{sql_out}");
        assert!(
            sql_out.contains("RUNNABLE (us-central1-a) ×14"),
            "{sql_out}"
        );
        assert!(!sql_out.contains("[stdout:"), "{sql_out}");
        assert!(
            compact_cloud_view(
                &gcloud_sql,
                4096,
                Some("gcloud sql instances list --format=json")
            )
            .is_none()
        );
        assert!(compact_cloud_view(&gcloud_sql, 4096, Some("gcloud secrets list")).is_none());

        // 5. `az aks nodepool list -o table`
        let mut az_np = String::from(
            "Name        OsType    Count    ProvisioningState    PowerState\n\
             ----------  --------  -------  -------------------  ------------\n",
        );
        for i in 1..=14 {
            az_np.push_str(&format!(
                "pool{i:02}      Linux     3        Succeeded            Running\n"
            ));
        }
        az_np.push_str("gpupool     Linux     0        Failed               Stopped\n");
        let az_out = compact_cloud_view(&az_np, 4096, None).expect("az aks nodepool content");
        assert!(az_out.contains("gpupool"), "{az_out}");
        assert!(az_out.contains("Succeeded / Running ×14"), "{az_out}");
        assert!(!az_out.contains("[stdout:"), "{az_out}");
        assert!(compact_cloud_view(&az_np, 4096, Some("az aks nodepool list -o json")).is_none());
        assert!(
            compact_cloud_view(&az_np, 4096, Some("az keyvault secret list -o table")).is_none()
        );

        // 6. Fail-closed checks: prose, YAML, JSON, generic psql table, terraform plan
        let prose = "This deployment guide explains how to validate Terraform modules and review rollout history.\n".repeat(40);
        assert!(compact_cloud_view(&prose, 4096, None).is_none());
        let yaml =
            "---\napiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: web\n".repeat(20);
        assert!(compact_cloud_view(&yaml, 4096, None).is_none());
        let mut psql = String::from(
            "+----+----------+--------+\n| id | customer | status |\n+----+----------+--------+\n",
        );
        for i in 1..=15 {
            psql.push_str(&format!("| {i:<2} | acme_{i:02}  | active |\n"));
        }
        psql.push_str("+----+----------+--------+\n");
        assert!(compact_cloud_view(&psql, 4096, None).is_none());
        let tf_plan = format!("{tf_raw}\nPlan: 3 to add, 1 to change, 0 to destroy.\n");
        assert!(compact_cloud_view(&tf_plan, 4096, None).is_none());
    }

    #[test]
    fn security_audit_views_dispatch_by_cmd_hint_and_content_and_fail_closed() {
        // 1. `pip-audit` (both cmd_hint including `python3 -m pip_audit` and content-only)
        let mut pip_raw = String::from(
            "Found 10 known vulnerabilities in 8 packages\n\
             Name           Version  ID                  Fix Versions  Aliases         Description\n\
             -------------- -------- ------------------- ------------- --------------- --------------------------------------------------------------------\n\
             cryptography   41.0.3   PYSEC-2023-254      41.0.6        CVE-2023-49083  NULL-dereference when loading PKCS7 certificates\n\
             \x20                                                                         using malformed ASN.1 input\n",
        );
        for i in 0..9 {
            pip_raw.push_str(&format!(
                "urllib3        1.26.{i}   GHSA-aaaa-bbbb-000{i} 1.26.19       CVE-2024-0000{i}  Proxy-Authorization header leak across cross-origin redirects in urllib3\n"
            ));
        }
        let pip_py = compact_security_audit(&pip_raw, 4096, Some("python3 -m pip_audit --desc"))
            .expect("python3 -m pip_audit");
        assert!(
            pip_py.contains("cryptography 41.0.3 (PYSEC-2023-254, CVE-2023-49083)"),
            "{pip_py}"
        );
        assert!(pip_py.contains("[L4-L5]"), "{pip_py}");
        assert!(!pip_py.contains("[stdout:"), "{pip_py}");
        let pip_content = compact_security_audit(&pip_raw, 4096, None).expect("pip-audit content");
        assert!(pip_content.starts_with("pip-audit:"), "{pip_content}");
        assert!(!pip_content.contains("[stdout:"), "{pip_content}");
        assert!(compact_security_audit(&pip_raw, 4096, Some("pip-audit -f json")).is_none());
        assert!(compact_security_audit(&pip_raw, 4096, Some("pip-audit --fix")).is_none());

        // 2. `bundle-audit` / `bundle audit`
        let mut ba_raw = String::new();
        for i in 0..10 {
            ba_raw.push_str(&format!(
                "Name: lowgem-{i:02}\nVersion: 1.0.{i}\nAdvisory: CVE-2024-100{i}\nCriticality: Low\nURL: https://example.test/adv/{i}\nTitle: Minor low-impact disclosure in lowgem-{i:02}\nSolution: upgrade to >= 1.0.99\n\n"
            ));
        }
        ba_raw.push_str(
            "Name: rack\nVersion: 2.2.6\nCVE: CVE-2024-99999\nGHSA: GHSA-2222-3333-4444\nCriticality: Critical\nURL: https://github.com/advisories/GHSA-2222-3333-4444\nTitle: Remote code execution in Rack multipart parser\nSolution: upgrade to >= 2.2.9\n\nVulnerabilities found!\n",
        );
        let ba_hint = compact_security_audit(&ba_raw, 4096, Some("bundle audit check"))
            .expect("bundle audit check");
        assert!(
            ba_hint.contains("[critical] rack 2.2.6 (CVE-2024-99999, GHSA-2222-3333-4444)"),
            "{ba_hint}"
        );
        assert!(!ba_hint.contains("[stdout:"), "{ba_hint}");
        let ba_content = compact_security_audit(&ba_raw, 4096, None).expect("bundle-audit content");
        assert!(ba_content.starts_with("bundle-audit:"), "{ba_content}");
        assert!(!ba_content.contains("[stdout:"), "{ba_content}");
        assert!(
            compact_security_audit(&ba_raw, 4096, Some("bundle-audit check -F json")).is_none()
        );
        assert!(
            compact_security_audit(&ba_raw, 4096, Some("bundle exec bundle-audit update"))
                .is_none()
        );

        // 3. `npm audit` (v7+), `pnpm audit` (box), `cargo audit`
        let mut npm_raw = String::from("# npm audit report\n\n");
        for i in 0..8 {
            npm_raw.push_str(&format!(
                "pkg-vuln-{i:02}  <=1.{i}.0\nSeverity: high\nPrototype Pollution in pkg-vuln-{i:02} - https://github.com/advisories/GHSA-1111-2222-000{i}\nfix available via `npm audit fix`\nnode_modules/pkg-vuln-{i:02}\n\n"
            ));
        }
        npm_raw.push_str("8 high severity vulnerabilities\n");
        let npm_out = compact_security_audit(&npm_raw, 4096, None).expect("npm audit content");
        assert!(npm_out.starts_with("npm audit:"), "{npm_out}");
        assert!(!npm_out.contains("[stdout:"), "{npm_out}");
        assert!(compact_security_audit(&npm_raw, 4096, Some("npm audit --json")).is_none());

        let mut pnpm_raw = String::new();
        for i in 0..8 {
            pnpm_raw.push_str(&format!(
                "┌───────────────┬──────────────────────────────────────────────────────┐\n\
                 │ high          │ Prototype Pollution in dep-{i:02}                        │\n\
                 ├───────────────┼──────────────────────────────────────────────────────┤\n\
                 │ Package       │ dep-{i:02}                                             │\n\
                 ├───────────────┼──────────────────────────────────────────────────────┤\n\
                 │ Patched in    │ >=2.{i}.1                                              │\n\
                 ├───────────────┼──────────────────────────────────────────────────────┤\n\
                 │ More info     │ https://github.com/advisories/GHSA-3333-4444-000{i}    │\n\
                 └───────────────┴──────────────────────────────────────────────────────┘\n"
            ));
        }
        let pnpm_out = compact_security_audit(&pnpm_raw, 4096, None).expect("pnpm audit box");
        assert!(pnpm_out.starts_with("pnpm audit:"), "{pnpm_out}");
        assert!(!pnpm_out.contains("[stdout:"), "{pnpm_out}");
        assert!(
            compact_security_audit(&pnpm_raw, 4096, Some("pnpm -F web audit --json")).is_none()
        );

        let mut cargo_raw = String::new();
        for i in 0..8 {
            cargo_raw.push_str(&format!(
                "Crate:     dep-{i:02}\nVersion:   0.1.{i}\nWarning:   unmaintained\nTitle:     Unmaintained crate {i:02}\nID:        RUSTSEC-2024-{i:04}\nDependency tree:\ndep-{i:02} 0.1.{i}\n└── app 1.0.0\n\n"
            ));
        }
        cargo_raw.push_str(
            "Crate:     tls-core\nVersion:   2.0.0\nTitle:     Certificate validation bypass\nID:        RUSTSEC-2026-0001\nSeverity:  9.1\nSolution:  Upgrade to >=2.0.1\nDependency tree:\ntls-core 2.0.0\n└── app 1.0.0\n\nerror: 1 vulnerability found!\n",
        );
        let cargo_out =
            compact_security_audit(&cargo_raw, 4096, None).expect("cargo audit content");
        assert!(cargo_out.starts_with("cargo audit:"), "{cargo_out}");
        assert!(
            cargo_out.contains("tls-core 2.0.0 (RUSTSEC-2026-0001)"),
            "{cargo_out}"
        );
        assert!(!cargo_out.contains("[stdout:"), "{cargo_out}");
        assert!(compact_security_audit(&cargo_raw, 4096, Some("cargo audit --json")).is_none());

        // 4. Fail-closed checks: JSON, YAML, `kubectl describe`, `pip show`, prose
        assert!(compact_security_audit("{\"advisories\":{}}\n", 4096, Some("npm audit")).is_none());
        let kube_desc =
            "Name: api-pod-0\nNamespace: prod\nStatus: Running\nIP: 10.0.0.1\n".repeat(15);
        assert!(compact_security_audit(&kube_desc, 4096, None).is_none());
        let pip_show = "Name: requests\nVersion: 2.31.0\nSummary: Python HTTP for Humans.\nHome-page: https://requests.readthedocs.io\n---\n".repeat(12);
        assert!(compact_security_audit(&pip_show, 4096, None).is_none());
    }

    #[test]
    fn wave31_8_helm_compose_ps_cloud_lists_and_audit_short_flags_fail_closed() {
        // 1. `helm history` (tab-delimited + space-aligned, cmd_hint + hintless content detection)
        let mut helm_hist = String::from(
            "REVISION\tUPDATED                 \tSTATUS         \tCHART        \tAPP VERSION\tDESCRIPTION\n",
        );
        for r in 1..=18 {
            helm_hist.push_str(&format!(
                "{r:<8}\tMon Jan {r:2} 10:00:00 2026\tsuperseded     \tapi-1.0.{:<5}\t1.0.{:<7}\tUpgrade complete\n",
                r - 1,
                r - 1
            ));
        }
        helm_hist.push_str(
            "19      \tTue Jan 19 14:22:00 2026\tfailed         \tapi-1.1.0    \t1.1.0      \tUpgrade \"api\" failed: timed out\n",
        );
        for r in 20..=30 {
            helm_hist.push_str(&format!(
                "{r:<8}\tWed Jan {:2} 11:00:00 2026\tsuperseded     \tapi-1.1.{:<5}\t1.1.{:<7}\tUpgrade complete\n",
                (r % 28) + 1,
                r - 19,
                r - 19
            ));
        }
        helm_hist.push_str(
            "31      \tThu Jan 31 09:10:00 2026\tpending-upgrade\tapi-1.2.0    \t1.2.0      \tPreparing upgrade\n",
        );
        helm_hist.push_str(
            "32      \tThu Jan 31 09:12:00 2026\tdeployed       \tapi-1.2.1    \t1.2.1      \tUpgrade complete\n",
        );

        let hh_hint = compact_cloud_view(&helm_hist, 4096, Some("helm -n prod history api"))
            .expect("helm history cmd_hint");
        assert!(
            hh_hint.starts_with("helm history: 32 revisions"),
            "{hh_hint}"
        );
        assert!(hh_hint.contains("#1..#18  superseded ×18"), "{hh_hint}");
        assert!(hh_hint.contains("#19  failed  api-1.1.0"), "{hh_hint}");
        assert!(hh_hint.contains("#31  pending-upgrade"), "{hh_hint}");
        assert!(hh_hint.contains("#32  deployed  api-1.2.1"), "{hh_hint}");
        assert!(hh_hint.contains("[L"), "{hh_hint}");
        assert!(!hh_hint.contains("[stdout:"), "{hh_hint}");

        let hh_content =
            compact_cloud_view(&helm_hist, 4096, None).expect("helm history content-only");
        assert!(
            hh_content.starts_with("helm history: 32 revisions"),
            "{hh_content}"
        );
        assert!(!hh_content.contains("[stdout:"), "{hh_content}");
        let hh_space = compact_cloud_view(&helm_hist.replace('\t', "  "), 4096, None)
            .expect("space-aligned helm history content-only");
        assert!(hh_space.contains("#19  failed"), "{hh_space}");
        assert!(!hh_space.contains("[stdout:"), "{hh_space}");

        // 2. `helm status` (cmd_hint + hintless content detection, pins failed hook + CrashLoopBackOff)
        let mut helm_status = String::from(
            "\
NAME: payments
LAST DEPLOYED: Thu Jan 31 09:12:00 2026
NAMESPACE: prod
STATUS: deployed
REVISION: 32
TEST SUITE: None
HOOKS:
---
NAME: payments-smoke
PHASE: Succeeded
---
NAME: payments-migrate
PHASE: Failed
RESOURCES:
==> v1/Pod(related)
NAME                             READY   STATUS             RESTARTS   AGE
",
        );
        for i in 1..=22 {
            helm_status.push_str(&format!(
                "payments-api-7f9b8c-pod{i:02}        1/1     Running            0          2d\n"
            ));
        }
        helm_status.push_str(
            "payments-api-7f9b8c-bad99        0/1     CrashLoopBackOff   9          8m\n\n\
NOTES:\n\
Service URL: https://payments.internal.example.com\n\
WARNING: Legacy webhook endpoint /v1/hook is deprecated.\n",
        );
        for i in 1..=20 {
            helm_status.push_str(&format!(
                "Step {i:02}: run kubectl -n prod port-forward svc/payments-api 8080:80 to inspect local diagnostics section {i}.\n"
            ));
        }
        let hs_hint = compact_cloud_view(
            &helm_status,
            4096,
            Some("helm -n prod status payments --show-resources"),
        )
        .expect("helm status cmd_hint");
        assert!(hs_hint.starts_with("helm status: payments"), "{hs_hint}");
        assert!(
            hs_hint.contains("hook payments-migrate phase=Failed"),
            "{hs_hint}"
        );
        assert!(hs_hint.contains("CrashLoopBackOff"), "{hs_hint}");
        assert!(hs_hint.contains("[L"), "{hs_hint}");
        assert!(!hs_hint.contains("[stdout:"), "{hs_hint}");

        let hs_content =
            compact_cloud_view(&helm_status, 4096, None).expect("helm status content-only");
        assert!(
            hs_content.starts_with("helm status: payments"),
            "{hs_content}"
        );
        assert!(hs_content.contains("CrashLoopBackOff"), "{hs_content}");
        assert!(!hs_content.contains("[stdout:"), "{hs_content}");

        // 3. `docker compose ps`, `podman compose ps`, `docker-compose ps`, `podman-compose ps`
        let mut docker_ps = String::from(
            "NAME                 IMAGE                  COMMAND                   SERVICE     CREATED       STATUS                       PORTS\n",
        );
        for i in 1..=14 {
            docker_ps.push_str(&format!(
                "shop-worker-{i:<2}       ghcr.io/acme/wrk:1.4   \"worker --queues=all\"     worker      3 hours ago   Up 3 hours (healthy)         8080/tcp\n"
            ));
        }
        docker_ps.push_str(
            "shop-migrate-1       ghcr.io/acme/api:1.4   \"./migrate up\"            migrate     6 min ago     Exited (1) 5 minutes ago\n",
        );
        docker_ps.push_str(
            "shop-billing-1       ghcr.io/acme/bill:1.4  \"./billing-srv\"           billing     2 hours ago   Up 2 hours (unhealthy)       9000/tcp\n",
        );
        for cmd in [
            "docker compose ps",
            "docker compose -f compose.yml ps -a",
            "docker-compose ps -a",
        ] {
            let out = compact_compose_ps(&docker_ps, 4096, Some(cmd))
                .unwrap_or_else(|| panic!("{cmd} should compact"));
            assert!(
                out.starts_with("docker compose ps: 16 containers (2 need attention, 14 healthy)"),
                "{cmd}:\n{out}"
            );
            assert!(out.contains("shop-migrate-1 (migrate)"), "{out}");
            assert!(out.contains("shop-billing-1 (billing)"), "{out}");
            assert!(out.contains("worker ×14"), "{out}");
            assert!(out.contains("[L"), "{out}");
            assert!(!out.contains("[stdout:"), "{out}");
        }
        let ps_content =
            compact_compose_ps(&docker_ps, 4096, None).expect("docker compose ps content");
        assert!(
            ps_content.contains("shop-migrate-1 (migrate)"),
            "{ps_content}"
        );
        assert!(!ps_content.contains("[stdout:"), "{ps_content}");

        let mut podman_ps = String::from(
            "CONTAINER ID  IMAGE                  COMMAND           CREATED       STATUS                     PORTS      NAMES\n",
        );
        for i in 1..=14 {
            podman_ps.push_str(&format!(
                "a1b2c3d4e5{i:02}  ghcr.io/acme/api:1.4   \"./api-server\"    2 hours ago   Up 2 hours (healthy)       8080/tcp   app_api_{i}\n"
            ));
        }
        podman_ps.push_str(
            "f9e8d7c6b5a4  ghcr.io/acme/cron:1.4  \"./cron-runner\"   1 hour ago    Exited (137) 4 minutes ago            app_cron_1\n",
        );
        for cmd in ["podman compose ps -a", "podman-compose ps -a"] {
            let out = compact_compose_ps(&podman_ps, 4096, Some(cmd))
                .unwrap_or_else(|| panic!("{cmd} should compact"));
            assert!(
                out.starts_with("podman compose ps: 15 containers (1 need attention, 14 healthy)"),
                "{cmd}:\n{out}"
            );
            assert!(out.contains("app_cron_1"), "{out}");
            assert!(!out.contains("[stdout:"), "{out}");
        }
        let podman_content =
            compact_compose_ps(&podman_ps, 4096, None).expect("podman compose ps content");
        assert!(
            podman_content.starts_with("podman compose ps:"),
            "{podman_content}"
        );
        assert!(!podman_content.contains("[stdout:"), "{podman_content}");

        // `kubectl get pods` must NEVER be misclassified as `compose ps`.
        let mut kube_pods =
            String::from("NAME                  READY   STATUS    RESTARTS   AGE\n");
        for i in 1..=12 {
            kube_pods.push_str(&format!(
                "web-pod-{i:02}            1/1     Running   0          2d\n"
            ));
        }
        assert!(compact_compose_ps(&kube_pods, 4096, None).is_none());

        // 4. `gcloud run services list`, `gcloud container clusters list`, `az webapp list`, `az containerapp list`
        let mut grun = String::from(
            "   SERVICE              REGION       URL                                              LAST DEPLOYED BY        LAST DEPLOYED AT\n",
        );
        for i in 1..=16 {
            grun.push_str(&format!(
                "✓  svc-edge-{i:02}          us-central1  https://svc-edge-{i:02}-abc-uc.a.run.app          deploy@acme.iam         2026-01-29T09:00:00Z\n"
            ));
        }
        grun.push_str(
            "!  svc-checkout-err     us-central1  https://svc-checkout-err-abc-uc.a.run.app      deploy@acme.iam         2026-01-29T09:05:00Z\n",
        );
        let gr_hint = compact_cloud_view(&grun, 4096, Some("gcloud run services list"))
            .expect("gcloud run services cmd_hint");
        assert!(
            gr_hint.contains("svc-checkout-err") && !gr_hint.contains("[stdout:"),
            "{gr_hint}"
        );
        let gr_content =
            compact_cloud_view(&grun, 4096, None).expect("gcloud run services content");
        assert!(
            gr_content.starts_with("gcloud run services list:") && !gr_content.contains("[stdout:"),
            "{gr_content}"
        );

        let mut gke = String::from(
            "NAME            LOCATION       MASTER_VERSION   MASTER_IP     MACHINE_TYPE   NODE_VERSION     NUM_NODES  STATUS\n",
        );
        for i in 1..=14 {
            gke.push_str(&format!(
                "prod-gke-{i:02}     us-central1-a  1.30.5-gke.1000  34.10.0.{i:<3}   e2-standard-4  1.30.5-gke.1000  6          RUNNING\n"
            ));
        }
        gke.push_str(
            "staging-gke-01  us-central1-b  1.30.5-gke.1000  34.10.1.9     e2-standard-4  1.30.5-gke.1000  3          DEGRADED\n",
        );
        let gke_out = compact_cloud_view(&gke, 4096, Some("gcloud container clusters list"))
            .expect("gcloud container clusters list");
        assert!(
            gke_out.contains("staging-gke-01") && !gke_out.contains("[stdout:"),
            "{gke_out}"
        );
        let gke_content =
            compact_cloud_view(&gke, 4096, None).expect("gcloud container clusters content");
        assert!(
            gke_content.starts_with("gcloud container clusters list:"),
            "{gke_content}"
        );

        let mut az_wa = String::from(
            "Name               Location    State      AvailabilityState    ResourceGroup    DefaultHostName\n\
             -----------------  ----------  ---------  -------------------  ---------------  -----------------------------------------\n",
        );
        for i in 1..=16 {
            az_wa.push_str(&format!(
                "web-frontend-{i:02}    eastus      Running    Normal               rg-prod          web-frontend-{i:02}.azurewebsites.net\n"
            ));
        }
        az_wa.push_str(
            "web-checkout-01    eastus      Stopped    Normal               rg-prod          web-checkout-01.azurewebsites.net\n",
        );
        let wa_out = compact_cloud_view(&az_wa, 4096, Some("az webapp list -o table"))
            .expect("az webapp list");
        assert!(
            wa_out.contains("web-checkout-01") && !wa_out.contains("[stdout:"),
            "{wa_out}"
        );
        let wa_content = compact_cloud_view(&az_wa, 4096, None).expect("az webapp list content");
        assert!(wa_content.starts_with("az webapp list:"), "{wa_content}");

        let mut az_ca = String::from(
            "Name               Location    ResourceGroup    ProvisioningState    RunningStatus    Fqdn\n\
             -----------------  ----------  ---------------  -------------------  ---------------  ----------------------------------------------------------\n",
        );
        for i in 1..=16 {
            az_ca.push_str(&format!(
                "ca-worker-{i:02}       eastus      rg-prod          Succeeded            Running          ca-worker-{i:02}.eastus.azurecontainerapps.io\n"
            ));
        }
        az_ca.push_str(
            "ca-jobs-stopped    eastus      rg-prod          Succeeded            Stopped          ca-jobs-stopped.eastus.azurecontainerapps.io\n",
        );
        let ca_out = compact_cloud_view(&az_ca, 4096, Some("az containerapp list -o table"))
            .expect("az containerapp list");
        assert!(
            ca_out.contains("ca-jobs-stopped") && !ca_out.contains("[stdout:"),
            "{ca_out}"
        );
        let ca_content =
            compact_cloud_view(&az_ca, 4096, None).expect("az containerapp list content");
        assert!(
            ca_content.starts_with("az containerapp list:"),
            "{ca_content}"
        );

        // 5. Strict fail-closed on attached short flags & bypass flags across all Wave 31-8 commands!
        for rejected_audit in [
            "pip-audit --fix",
            "pip-audit -f json",
            "pip-audit -fjson",
            "pip-audit --format=cyclonedx-json",
            "pip-audit -o report.json",
            "pip-audit -oreport.json",
            "pip-audit --json",
            "pip-audit --help",
            "uv run pip-audit --fix",
            "uv run --frozen pip-audit -fjson",
            "poetry run pip-audit -f json",
            "python3 -m pip_audit -fjson",
            "uv run python3 -m pip_audit --fix",
            "bundle-audit update",
            "bundle-audit stats",
            "bundle-audit version",
            "bundle-audit help",
            "bundle-audit check --update",
            "bundle-audit check -u",
            "bundle-audit check -lu",
            "bundle-audit check -F json",
            "bundle-audit check -Fjson",
            "bundle-audit check -fjson",
            "bundle-audit check --format=json",
            "bundle-audit check -o report.json",
            "bundle-audit check -oreport.json",
            "bundler-audit check -lu",
            "bundle audit update",
            "bundle audit stats",
            "bundle exec bundle-audit update",
            "bundle exec bundle-audit check -lu",
            "bundle exec bundle audit -Fjson",
        ] {
            assert!(
                cmd_hint_rejects_live_compaction(rejected_audit),
                "must reject live compaction for `{rejected_audit}`"
            );
        }
        for rejected_cloud in [
            "helm history api -o json",
            "helm history api -o yaml",
            "helm history api --output json",
            "helm history api --output=yaml",
            "helm history api -ojson",
            "helm history api -oyaml",
            "helm history api --debug",
            "helm history api --help",
            "helm -n prod history api -ojson",
            "helm status payments -o json",
            "helm status payments -o yaml",
            "helm status payments --output=json",
            "helm status payments -ojson",
            "helm status payments --debug",
            "helm status payments -h",
            "gcloud run services list --format json",
            "gcloud run services list --format=yaml",
            "gcloud run services list --uri",
            "gcloud run services list --raw-links",
            "gcloud run services list --format table --format json",
            "gcloud container clusters list --format=json",
            "gcloud secrets list",
            "az webapp list -o json",
            "az webapp list -o yaml",
            "az webapp list -o tsv",
            "az webapp list -ojson",
            "az webapp list -oyaml",
            "az webapp list -o",
            "az webapp list --output json",
            "az webapp list --output=yaml",
            "az webapp list --query [].name",
            "az webapp list -o table -o json",
            "az containerapp list -o json",
            "az containerapp list --output=yaml",
            "az containerapp list --query [].name",
            "az containerapp list --debug",
            "az keyvault secret list -o table",
            "aws sts get-caller-identity",
        ] {
            assert!(
                compact_cloud_view(&helm_hist, 4096, Some(rejected_cloud)).is_none(),
                "compact_cloud_view must fail closed for `{rejected_cloud}`"
            );
            assert!(
                compact_cloud_view(&helm_status, 4096, Some(rejected_cloud)).is_none(),
                "compact_cloud_view must fail closed on helm_status for `{rejected_cloud}`"
            );
            assert!(
                cmd_hint_rejects_live_compaction(rejected_cloud),
                "must reject live compaction for `{rejected_cloud}`"
            );
        }
        for rejected_compose in [
            "docker compose ps --format json",
            "docker compose ps --format=json",
            "docker compose ps -q",
            "docker compose ps --quiet",
            "docker compose ps -aq",
            "docker compose ps --services",
            "docker compose -f /tmp/compose.yml ps",
            "podman compose ps --format json",
            "podman compose ps -q",
            "podman compose ps --services",
            "podman compose -f ../outside.yml ps",
            "docker-compose ps --format json",
            "docker-compose ps -q",
            "docker-compose ps --services",
            "podman-compose ps --format json",
            "podman-compose ps --services",
        ] {
            assert!(
                compact_compose_ps(&docker_ps, 4096, Some(rejected_compose)).is_none(),
                "compact_compose_ps must fail closed for `{rejected_compose}`"
            );
            assert!(
                cmd_hint_rejects_live_compaction(rejected_compose),
                "must reject live compaction for `{rejected_compose}`"
            );
        }
        // Supported display invocations MUST NOT be rejected!
        for allowed in [
            "helm history api",
            "helm -n prod status payments --show-resources",
            "docker compose ps -a",
            "podman compose -f compose.yml ps",
            "docker-compose ps",
            "podman-compose ps -a",
            "gcloud run services list",
            "gcloud container clusters list",
            "az webapp list -o table",
            "az containerapp list -o table",
            "pip-audit --desc --aliases",
            "uv run --frozen pip-audit -r requirements.txt",
            "bundle-audit check",
            "bundle exec bundle audit",
            "bundle exec bundle-audit check",
        ] {
            assert!(
                !cmd_hint_rejects_live_compaction(allowed),
                "allowed display command must NOT be rejected: `{allowed}`"
            );
        }
    }

    #[test]
    fn wave34_dev_env_wrappers_unwrap_safely_and_reject_unsafe_forms() {
        // Safe Wave 34 dev-env wrappers (`mise exec --`, `mise x --`, `asdf exec`,
        // `volta run`, plus chaining with `timeout`/`env`) unwrap to the inner tool.
        for (cmd, expected) in [
            ("mise exec -- cargo audit", &["cargo", "audit"][..]),
            (
                "mise exec -q -- kubectl events -A",
                &["kubectl", "events", "-A"][..],
            ),
            (
                "mise x -C packages/api -- cargo-deny check",
                &["cargo-deny", "check"][..],
            ),
            (
                "mise x --cd=apps/web -- gh pr list",
                &["gh", "pr", "list"][..],
            ),
            (
                "asdf exec kubectl events -A",
                &["kubectl", "events", "-A"][..],
            ),
            ("asdf exec cargo audit", &["cargo", "audit"][..]),
            ("volta run gh run list", &["gh", "run", "list"][..]),
            (
                "volta run --node 20 gh issue list",
                &["gh", "issue", "list"][..],
            ),
            (
                "volta run --node=20.18.0 --npm=10 --bundled-npm --quiet -- npm audit",
                &["npm", "audit"][..],
            ),
            (
                "timeout 30 volta run --node 20 --no-yarn gh pr list",
                &["gh", "pr", "list"][..],
            ),
            (
                "env RUST_LOG=warn mise exec -- cargo deny check",
                &["cargo", "deny", "check"][..],
            ),
        ] {
            let words: Vec<&str> = cmd.split(' ').collect();
            assert_eq!(skip_leading_cmd_wrappers(&words), expected, "{cmd}");
        }

        // Unsafe / env-mutating / path-escaping forms MUST NOT unwrap!
        for unsafe_cmd in [
            "mise exec python@3.12 -- cargo audit",
            "mise x node@20 -- gh pr list",
            "mise exec -q python@3.12 -- kubectl events",
            "mise exec -C /tmp -- cargo audit",
            "mise exec -C ../outside -- cargo audit",
            "mise x --cd /etc -- cargo deny check",
            "mise x --cd=../outside -- cargo deny check",
            "mise x --cd ~/project -- kubectl events",
            "mise exec -E prod -- cargo audit",
            "mise exec --env prod -- cargo audit",
            "mise exec --help -- cargo audit",
            "mise exec cargo audit",
            "mise x kubectl events",
            "mise exec -q --",
            "mise exec -- -v cargo audit",
            "asdf exec",
            "asdf exec -- cargo audit",
            "asdf exec --help",
            "asdf exec ./local-script.sh",
            "asdf exec /usr/bin/cargo audit",
            "volta run",
            "volta run --env NODE_OPTIONS=--require=x.js gh pr list",
            "volta run --env=PATH=/tmp gh pr list",
            "volta run --node ../20 gh pr list",
            "volta run --node /tmp/node gh pr list",
            "volta run --unknown gh pr list",
            "volta run --help",
            "volta run -- -v",
        ] {
            let words: Vec<&str> = unsafe_cmd.split(' ').collect();
            assert_eq!(
                skip_leading_cmd_wrappers(&words),
                words.as_slice(),
                "must NOT unwrap unsafe wrapper: `{unsafe_cmd}`"
            );
        }
    }

    #[test]
    fn wave34_kube_events_cargo_audit_deny_and_gh_list_views_and_gates() {
        let dir = tempfile::tempdir().unwrap();

        // 1. `kubectl events` / `oc events` (`ViewKind::KubeEvents`)
        let mut kube_events = String::from(
            "NAMESPACE   LAST SEEN              TYPE      REASON             OBJECT                         MESSAGE\n",
        );
        for i in 1..=28 {
            let pod = format!("Pod/api-7f9b8c-p{i:02}x9");
            let age = format!("{}m", i + 2);
            kube_events.push_str(&format!(
                "prod        {age:<22} Normal    Scheduled          {pod:<30} Successfully assigned prod/api-{i:02} to node-01\n\
                 prod        {age:<22} Normal    Pulled             {pod:<30} Container image \"ghcr.io/acme/api:1.4\" already present on machine\n\
                 prod        {age:<22} Normal    Created            {pod:<30} Created container app\n\
                 prod        {age:<22} Normal    Started            {pod:<30} Started container app\n"
            ));
        }
        kube_events.push_str(
            "prod        4m12s                  Warning   BackOff            Pod/api-01                     Back-off restarting failed container app\n\
             prod        2m10s                  Warning   FailedMount        Pod/db-0                       MountVolume.SetUp failed for volume \"pgdata\"\n\
             prod        1m02s (x4 over 3m)     Warning   Unhealthy          Pod/api-02                     Readiness probe failed: HTTP 503\n",
        );

        for cmd in [
            "kubectl events -A",
            "kubectl -n prod events --for pod/api-01",
            "oc -n prod events",
            "mise exec -- kubectl events -A",
            "asdf exec kubectl events",
        ] {
            let out = compact_kube_events(&kube_events, 4096, Some(cmd))
                .unwrap_or_else(|| panic!("{cmd} should compact"));
            let expected_prefix = if cmd.starts_with("oc ") {
                "oc events:"
            } else {
                "kubectl events:"
            };
            assert!(out.starts_with(expected_prefix), "{cmd}:\n{out}");
            assert!(out.contains("Warning   BackOff"), "{out}");
            assert!(out.contains("Warning   FailedMount"), "{out}");
            assert!(out.contains("Warning   Unhealthy"), "{out}");
            assert!(out.contains("Normal ×112 in 4 reasons [L2-L113]:"), "{out}");
            assert!(out.contains("Scheduled ×28 [L2-L110]"), "{out}");
            assert!(out.contains("[L114]"), "{out}");
            assert!(
                !out.contains("[stdout:") && !out.contains("[stderr:"),
                "{cmd} leaked stream ref:\n{out}"
            );
        }
        // Hintless detection works for stateful delta requests too.
        let hintless_ev =
            compact_kube_events(&kube_events, 4096, None).expect("hintless kubectl events");
        assert!(hintless_ev.starts_with("kubectl events:"), "{hintless_ev}");
        assert!(hintless_ev.contains("Warning   BackOff"), "{hintless_ev}");
        assert!(!hintless_ev.contains("[stdout:"), "{hintless_ev}");

        // Rejected `kubectl events` / `oc events` / `kubectl get events` flags fail closed!
        for rejected in [
            "kubectl events -o json",
            "kubectl events -o yaml",
            "kubectl events -ojson",
            "kubectl events -oyaml",
            "kubectl events --output=wide",
            "kubectl events -w",
            "kubectl events --watch",
            "kubectl events --watch-only",
            "kubectl events -Aw",
            "kubectl events --no-headers",
            "kubectl events --raw",
            "kubectl events --json",
            "kubectl events --yaml",
            "kubectl events -h",
            "kubectl events --help",
            "oc events -o json",
            "oc events -w",
            "oc events --no-headers",
            "mise exec -- kubectl events -o json",
            "asdf exec kubectl events --watch",
            "kubectl get events -o json",
            "kubectl get ev -w",
            "kubectl get events --no-headers",
            "kubectl get secret db-creds -o yaml",
            "kubectl get secrets -A -o json",
            "oc describe secret tls-cert",
        ] {
            assert!(
                compact_kube_events(&kube_events, 4096, Some(rejected)).is_none(),
                "compact_kube_events must fail closed for `{rejected}`"
            );
            assert!(
                cmd_hint_rejects_live_compaction(rejected),
                "cmd_hint_rejects_live_compaction must reject `{rejected}`"
            );
        }
        // Display `kubectl get events` / `kubectl get pods` MUST NOT be rejected.
        for allowed in [
            "kubectl events",
            "kubectl events -A",
            "oc -n prod events",
            "mise exec -- kubectl events -A",
            "asdf exec kubectl events",
            "kubectl get events",
            "kubectl get pods",
        ] {
            assert!(
                !cmd_hint_rejects_live_compaction(allowed),
                "must NOT reject `{allowed}`"
            );
        }

        // 2. `cargo audit` & `cargo deny check` / `cargo-deny check`
        let mut cargo_audit_raw = String::new();
        for i in 0..10 {
            cargo_audit_raw.push_str(&format!(
                "Crate:     dep-{i:02}\nVersion:   0.1.{i}\nWarning:   unmaintained\nTitle:     Unmaintained crate {i:02}\nID:        RUSTSEC-2024-{i:04}\nDependency tree:\ndep-{i:02} 0.1.{i}\n└── app 1.0.0\n\n"
            ));
        }
        cargo_audit_raw.push_str(
            "Crate:     tls-core\nVersion:   2.0.0\nTitle:     Certificate validation bypass\nID:        RUSTSEC-2026-0001\nSeverity:  9.1\nSolution:  Upgrade to >=2.0.1\nDependency tree:\ntls-core 2.0.0\n└── app 1.0.0\n\nerror: 1 vulnerability found!\n",
        );
        for cmd in [
            "cargo audit",
            "cargo +nightly audit --deny warnings",
            "mise exec -- cargo audit",
            "mise x -q -- cargo audit",
            "asdf exec cargo audit",
        ] {
            let out = compact_security_audit(&cargo_audit_raw, 4096, Some(cmd))
                .unwrap_or_else(|| panic!("{cmd} should compact"));
            assert!(out.starts_with("cargo audit:"), "{cmd}:\n{out}");
            assert!(out.contains("RUSTSEC-2026-0001"), "{out}");
            assert!(!out.contains("[stdout:"), "{out}");
            assert!(!cmd_hint_rejects_live_compaction(cmd), "{cmd}");
        }
        for rejected in [
            "cargo audit --json",
            "cargo audit fix",
            "cargo audit --fix",
            "cargo audit fetch",
            "cargo audit bin target/release/app",
            "cargo audit -f Cargo.lock",
            "cargo audit -fCargo.lock",
            "cargo audit --file=Cargo.lock",
            "cargo audit -h",
            "cargo audit --help",
            "cargo audit -V",
            "cargo +nightly audit --json",
            "mise exec -- cargo audit --json",
            "mise exec -- cargo audit fix",
            "mise exec -- cargo audit fetch",
            "asdf exec cargo audit -f other.lock",
        ] {
            assert!(
                compact_security_audit(&cargo_audit_raw, 4096, Some(rejected)).is_none(),
                "compact_security_audit must fail closed for `{rejected}`"
            );
            assert!(
                cmd_hint_rejects_live_compaction(rejected),
                "cmd_hint_rejects_live_compaction must reject `{rejected}`"
            );
        }
        // `cargo test audit` runs tests named "audit" and MUST NOT be misrejected!
        assert!(!cmd_hint_rejects_live_compaction("cargo test audit"));

        let mut deny_raw = String::new();
        for i in 0..8 {
            deny_raw.push_str(&format!(
                "error[unlicensed]: failed to satisfy license requirements\n   ┌─ Cargo.lock:{}:1\n   │\n{} │ dep_{i:02} 1.0.0 registry+https://github.com/rust-lang/crates.io-index\n   │ ─── license expression was not encountered\n\n",
                10 + i * 4,
                10 + i * 4
            ));
        }
        deny_raw.push_str("advisories ok, bans ok, licenses FAILED, sources ok\n");
        for allowed in [
            "cargo deny check",
            "cargo +nightly deny check advisories bans",
            "cargo deny check --format human",
            "cargo-deny check",
            "cargo-deny check -f human",
            "mise exec -- cargo deny check",
            "mise x -C packages/api -- cargo-deny check",
            "asdf exec cargo-deny check",
        ] {
            let out = compact_lint_with_hint(&deny_raw, 4096, dir.path(), Some(allowed))
                .unwrap_or_else(|| panic!("{allowed} should compact"));
            assert!(out.contains("error unlicensed ×8"), "{allowed}:\n{out}");
            assert!(!out.contains("[stdout:"), "{out}");
            assert!(!cmd_hint_rejects_live_compaction(allowed), "{allowed}");
        }
        for rejected in [
            "cargo deny check --format json",
            "cargo deny check -f json",
            "cargo deny check -fjson",
            "cargo deny check --format=json",
            "cargo deny check --format sarif",
            "cargo deny check --json",
            "cargo deny check -g graph.dot",
            "cargo deny check -o out.txt",
            "cargo deny check --help",
            "cargo deny fetch",
            "cargo deny init",
            "cargo deny list",
            "cargo-deny check --format json",
            "cargo-deny check -f json",
            "cargo-deny check -fjson",
            "cargo-deny check --format=json",
            "cargo-deny check --json",
            "cargo-deny check -g graph.dot",
            "cargo-deny check --help",
            "cargo-deny fetch",
            "cargo-deny init",
            "mise exec -- cargo deny check --format json",
            "mise exec -- cargo-deny check -f json",
            "asdf exec cargo-deny fetch",
        ] {
            assert!(
                compact_lint_with_hint(&deny_raw, 4096, dir.path(), Some(rejected)).is_none(),
                "compact_lint_with_hint must fail closed for `{rejected}`"
            );
            assert!(
                cmd_hint_rejects_live_compaction(rejected),
                "cmd_hint_rejects_live_compaction must reject `{rejected}`"
            );
        }

        // 3. `gh pr list` / `gh issue list` / `gh run list`
        let mut gh_prs = String::from(
            "Showing 60 of 120 open pull requests in acme/widget\n\nID      TITLE                                                      BRANCH                          CREATED AT\n",
        );
        for i in 1..=60 {
            gh_prs.push_str(&format!(
                "#{:<6} {:<58} {:<31} about {} hours ago\n",
                500 + i,
                format!("feat(api): add cursor pagination batch {i:02}"),
                format!("feat/cursor-page-{i:02}"),
                i
            ));
        }
        let mut gh_issues = String::from(
            "Showing 60 of 180 open issues in acme/widget\n\nID      TITLE                                                      LABELS                          UPDATED\n",
        );
        for i in 1..=60 {
            gh_issues.push_str(&format!(
                "#{:<6} {:<58} {:<31} about {} hours ago\n",
                1000 + i,
                format!("bug(worker): timeout handling under burst load {i:02}"),
                "bug, backend",
                i
            ));
        }
        let mut gh_runs = String::from(
            "STATUS  TITLE                                            WORKFLOW  BRANCH  EVENT  ID          ELAPSED  AGE\n",
        );
        for i in 1..=60 {
            let (status, title) = if i == 42 {
                ("X", "fix(billing): reject negative invoice total")
            } else {
                ("✓", "chore(deps): sync workspace lockfile")
            };
            gh_runs.push_str(&format!(
                "{status:<7} {title:<48} CI        main    push   {}  2m14s    {}m\n",
                9_800_000_000u64 + i as u64,
                i
            ));
        }

        for (cmd, fixture, needle) in [
            ("gh pr list", &gh_prs, "#501"),
            ("gh -R acme/widget pr ls -L 60", &gh_prs, "#501"),
            ("asdf exec gh pr list", &gh_prs, "#501"),
            ("gh issue list", &gh_issues, "#1001"),
            (
                "volta run --node 20 gh issue list -A octocat",
                &gh_issues,
                "#1001",
            ),
            (
                "gh run list",
                &gh_runs,
                "fix(billing): reject negative invoice total",
            ),
            (
                "mise exec -- gh run list -L 60",
                &gh_runs,
                "fix(billing): reject negative invoice total",
            ),
            (
                "volta run --node 20 gh run list",
                &gh_runs,
                "fix(billing): reject negative invoice total",
            ),
        ] {
            let out = compact_gh_list(fixture, 2048, Some(cmd))
                .unwrap_or_else(|| panic!("{cmd} should compact"));
            assert!(out.contains(needle), "{cmd}:\n{out}");
            assert!(out.contains("more items [L"), "{cmd}:\n{out}");
            assert!(
                !out.contains("[stdout:") && !out.contains("[stderr:"),
                "{cmd} leaked stream ref:\n{out}"
            );
            assert!(!cmd_hint_rejects_live_compaction(cmd), "{cmd}");
        }
        // Hintless detection works for TTY and non-TTY tab-separated `gh run list`.
        let run_hintless = compact_gh_list(&gh_runs, 2048, None).expect("hintless gh run list");
        assert!(
            run_hintless.contains("fix(billing): reject negative invoice total")
                && run_hintless.contains("[L43]")
                && !run_hintless.contains("[stdout:"),
            "{run_hintless}"
        );
        let mut gh_runs_tsv = String::new();
        for i in 1..=60 {
            let (conclusion, title) = if i == 45 {
                ("failure", "fix(checkout): retry idempotency key")
            } else {
                ("success", "chore: routine build check")
            };
            gh_runs_tsv.push_str(&format!(
                "completed\t{conclusion}\t{title}\tCI\tmain\tpush\t{}\t1m40s\t2026-12-27T10:{:02}:00Z\n",
                9_900_000_000u64 + i as u64,
                i % 60
            ));
        }
        let tsv_out = compact_gh_list(&gh_runs_tsv, 2048, None).expect("hintless TSV gh run list");
        assert!(
            tsv_out.contains("fix(checkout): retry idempotency key")
                && tsv_out.contains("[L45]")
                && !tsv_out.contains("[stdout:"),
            "{tsv_out}"
        );

        for rejected in [
            "gh pr list --json number,title",
            "gh pr list -q .[].number",
            "gh pr list -q.[].number",
            "gh pr list --jq .[].number",
            "gh pr list -t {{.}}",
            "gh pr list -t{{.}}",
            "gh pr list --template {{.}}",
            "gh pr list -w",
            "gh pr list --web",
            "gh pr list -h",
            "gh pr list --help",
            "gh issue list --json number",
            "gh issue list -q .[].number",
            "gh issue list --template {{.}}",
            "gh issue list -w",
            "gh issue list -h",
            "gh run list --json databaseId",
            "gh run list -q .[].id",
            "gh run list -q.[].id",
            "gh run list --jq .[].id",
            "gh run list --template {{.}}",
            "gh run list -w",
            "gh run list --web",
            "gh run list --help",
            "mise exec -- gh run list --json databaseId",
            "volta run --node 20 gh pr list -q .[].number",
            "asdf exec gh issue list --template {{.}}",
        ] {
            assert!(
                compact_gh_list(&gh_runs, 2048, Some(rejected)).is_none(),
                "compact_gh_list must fail closed for `{rejected}`"
            );
            assert!(
                cmd_hint_rejects_live_compaction(rejected),
                "cmd_hint_rejects_live_compaction must reject `{rejected}`"
            );
        }

        // Fail closed on unrelated TSV/prose/JSON payloads.
        let generic_tsv =
            "col_a\tcol_b\tcol_c\tcol_d\n".to_owned() + &"alpha\tbeta\tgamma\tdelta\n".repeat(40);
        assert!(compact_gh_list(&generic_tsv, 2048, None).is_none());
        assert!(compact_kube_events(&generic_tsv, 2048, None).is_none());
    }

    #[test]
    fn rewrite_stream_tags_rewrites_comma_lists_ellipsis_and_deptree_views() {
        assert_eq!(
            normalize_proxy_refs(
                "dup [stdout:12, 34] many [stdout:12, 34, …, 99] rng [stderr:5-8, 12, …, 40]"
            ),
            "dup [L12, L34] many [L12, L34, …, L99] rng [L5-L8, L12, …, L40]"
        );
        // Non-line bracketed payloads must stay untouched.
        assert_eq!(
            normalize_proxy_refs("keep [stdout:…] [stdout:error] [stdout:12, ]"),
            "keep [stdout:…] [stdout:error] [stdout:12, ]"
        );

        // Real `npm ls` deptree with 5 repeated UNMET PEER DEPENDENCY lines produces
        // `[stdout:A, B, …, Z]` inside deptree and must normalize to `[LA, LB, …, LZ]`.
        let mut npm_ls = String::from("acme-web@1.0.0 /workspace/acme-web\n");
        for i in 0..45 {
            npm_ls.push_str(&format!("├── pkg-{i:02}@1.0.0\n"));
            if i % 9 == 0 {
                npm_ls.push_str("│   └── UNMET PEER DEPENDENCY react@^18.0.0\n");
            } else {
                npm_ls.push_str(&format!("│   ├── helper-{i:02}@2.1.0\n"));
                npm_ls.push_str(&format!("│   └── util-{i:02}@3.0.1\n"));
            }
        }
        let out = compact_deptree(&npm_ls, 2048, Some("npm ls --all"))
            .expect("npm ls deptree with repeated problem lines must compact");
        assert!(
            out.contains("UNMET PEER DEPENDENCY react@^18.0.0 ×5 [L"),
            "expected multi-line ref normalized to [L...]:\n{out}"
        );
        assert!(out.contains(", …, L"), "expected ellipsis list:\n{out}");
        assert!(
            !out.contains("[stdout:") && !out.contains("[stderr:"),
            "stream pointer leaked in deptree output:\n{out}"
        );
    }

    #[test]
    fn broadened_secret_paths_and_shell_cmd_hints_reject_live_compaction() {
        for secret in [
            "prod.tfstate.1700000000.backup",
            "infra/staging.tfstate.bak",
            "infra/secrets.tfvars.bak",
            "client_secret.json",
            "config/gcp-secrets-prod.json",
            ".justless/runs/r1/stdout",
            "repo/.JUSTLESS/observations/abcd.json",
            "kubeconfig",
            "/etc/kubernetes/kubeconfig.yaml",
            "clusters/prod.kubeconfig",
        ] {
            assert!(is_secret_path(secret), "must classify as secret: {secret}");
        }
        for cmd in [
            "cat .env",
            "cat prod.tfvars",
            "cat terraform.tfstate",
            "cat .justless/runs/r1/stdout",
            "head -n 100 kubeconfig",
            "cat prod.tfstate.1700000000.backup",
            "cat staging.tfstate.bak",
            "cat secrets.tfvars.bak",
            "jq . client_secret.json",
            "sh -c \"cat .env\"",
            "terraform plan -var-file=prod.tfvars",
            "cat .env | grep DB_PASS",
        ] {
            assert!(
                cmd_hint_rejects_live_compaction(cmd),
                "cmd_hint must reject secret path command: `{cmd}`"
            );
        }
        for safe in [
            "cargo test --locked",
            "cat src/main.rs",
            "kubectl get pods",
            "gh pr list",
            "cat package.json",
        ] {
            assert!(
                !cmd_hint_rejects_live_compaction(safe),
                "safe command must NOT be rejected: `{safe}`"
            );
        }
    }
}
