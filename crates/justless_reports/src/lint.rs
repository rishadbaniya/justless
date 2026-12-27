//! Group compiler and linter findings by rule across both output streams.
//!
//! Recognized shapes:
//! - rustc, Clippy, Ruff, Deno (`deno lint` / `deno check`), Oxlint and Biome blocks:
//!   a `warning:`/`error[E0308]:`/`F401`/`TS2322 [ERROR]:` header followed by a
//!   ` --> path:line:col` or `    at file:///path:line:col` location and detail lines.
//! - ShellCheck's default `In path line N:` blocks with `^-- SC2086 (info): message` rows.
//! - One finding per line: `path:line[:col]: message` (Ruff and flake8 concise output,
//!   pylint, mypy, rustc `--message-format=short`, ShellCheck `-f gcc`, golangci-lint,
//!   go vet, go build, staticcheck, RuboCop, SwiftLint, swiftc, gcc, clang, clang-tidy,
//!   cppcheck, yamllint `-f parsable`, ktlint, ansible-lint `-p`, actionlint, and Credo
//!   `--format flycheck`), PHPStan raw (`path.php:line:message [id]`), cppcheck classic
//!   (`[path:line]: (severity) message [id]`), markdownlint/markdownlint-cli2
//!   (`path:line[:col] MD013/line-length message`), stylelint compact
//!   (`path: line N, col M, error - message (rule)`), TypeScript's
//!   `path(line,col): error TS2322: message`, MSBuild/`dotnet`'s
//!   `path(line,col): error CS0103: message [project.csproj]`, Maven's
//!   `[ERROR] path:[line,col] message`, and Kotlin/Gradle's
//!   `e: file://path:line:col message`. Indented lines and snippet rows that follow one
//!   of these are kept as its detail; follow-up `note:` lines extend only the archive
//!   range `[stream:A-B]` without being counted as findings.
//! - File-header tables and blocks: ESLint, stylelint default (`✖`/`⚠` rows), yamllint
//!   standard (`(rule-name)` rows), PHPStan tables (`Line   path` + `🪪  id`),
//!   SQLFluff (`== [path] FAIL` + `L: N | P: M | RULE | message`), Ansible-lint two-line
//!   blocks (`rule[sub]: message` + `path:line`), Credo (`[W] ↗ message` +
//!   `┃   path:line:col` and `--format oneline`), TFLint default (`Warning: ... (rule)` +
//!   `  on path line N:`) and compact (`path:line:col: Warning - message (rule)`), Bandit
//!   (`>> Issue: [B101:assert_used] ...` + `Severity:` + `Location:`), Semgrep (`src/a.py` +
//!   `❯❱ rule.id` / dotted `rule.id` + `N┆ code`), Helm lint (`==> Linting ...` +
//!   `[ERROR]`/`[WARNING]`/`[INFO] file: msg`), and `cargo deny check` codespan blocks
//!   (`error[code]: msg` + `┌─ path:line:col` + `advisories ..., bans ..., licenses ...`).
//! - Pyright's `  path:line:col - error: message (rule)` rows, hadolint's
//!   `path:line DL3008 warning: message`, and Dart/Flutter analyzer's bullet (`•`)
//!   and dash (`-`) diagnostic rows (`severity • message • path:line:col • rule`
//!   and `severity - path:line:col - message - rule`).
//!
//! Errors without a source location and the tools' own totals stay visible as outcome
//! lines. A stream that produced no finding is summarized by its line range, so other
//! output such as a crash is never silently hidden. Findings are only reported when
//! at least one was recognized, so other output keeps the ordinary preview.
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt::Write as _;
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
use sha2::{Digest, Sha256};

use crate::summary::{Item, Summary, short};
use justless_core::text::Stream;
use justless_core::view_util::{
    contains_ascii_ci, starts_with_ascii_ci as starts_with_ignore_ascii_case, strip_ansi_cow,
};

/// Named ecosystem linters supported by [`Lint`].
///
/// [`Lint::new`] auto-detects every recognized shape without a hint; callers that
/// already know the invoked tool may pass a [`Tool`] via [`Lint::for_tool`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Tool {
    Phpstan,
    ClangTidy,
    Cppcheck,
    Yamllint,
    Markdownlint,
    Sqlfluff,
    Ktlint,
    Stylelint,
    Deno,
    AnsibleLint,
    Actionlint,
    Credo,
    DartAnalyze,
    Tflint,
    Bandit,
    Semgrep,
    HelmLint,
    CargoDeny,
    Oxlint,
    Trivy,
    Checkov,
    Detekt,
    Gitleaks,
}

impl Tool {
    pub const ALL: &[Self] = &[
        Self::Phpstan,
        Self::ClangTidy,
        Self::Cppcheck,
        Self::Yamllint,
        Self::Markdownlint,
        Self::Sqlfluff,
        Self::Ktlint,
        Self::Stylelint,
        Self::Deno,
        Self::AnsibleLint,
        Self::Actionlint,
        Self::Credo,
        Self::DartAnalyze,
        Self::Tflint,
        Self::Bandit,
        Self::Semgrep,
        Self::HelmLint,
        Self::CargoDeny,
        Self::Oxlint,
        Self::Trivy,
        Self::Checkov,
        Self::Detekt,
        Self::Gitleaks,
    ];

    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "phpstan" => Some(Self::Phpstan),
            "clang-tidy" => Some(Self::ClangTidy),
            "cppcheck" => Some(Self::Cppcheck),
            "yamllint" => Some(Self::Yamllint),
            "markdownlint" | "markdownlint-cli2" => Some(Self::Markdownlint),
            "sqlfluff" => Some(Self::Sqlfluff),
            "ktlint" => Some(Self::Ktlint),
            "stylelint" => Some(Self::Stylelint),
            "deno" => Some(Self::Deno),
            "ansible-lint" => Some(Self::AnsibleLint),
            "actionlint" => Some(Self::Actionlint),
            "credo" | "mix credo" => Some(Self::Credo),
            "dart-analyze" | "dart analyze" | "flutter analyze" => Some(Self::DartAnalyze),
            "tflint" => Some(Self::Tflint),
            "bandit" => Some(Self::Bandit),
            "semgrep" => Some(Self::Semgrep),
            "helm-lint" | "helm lint" => Some(Self::HelmLint),
            "cargo-deny" | "cargo deny" | "cargo deny check" => Some(Self::CargoDeny),
            "oxlint" => Some(Self::Oxlint),
            "trivy" | "trivy fs" | "trivy config" | "trivy repo" => Some(Self::Trivy),
            "checkov" => Some(Self::Checkov),
            "detekt" => Some(Self::Detekt),
            "gitleaks" | "gitleaks detect" | "gitleaks protect" => Some(Self::Gitleaks),
            _ => None,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Phpstan => "phpstan",
            Self::ClangTidy => "clang-tidy",
            Self::Cppcheck => "cppcheck",
            Self::Yamllint => "yamllint",
            Self::Markdownlint => "markdownlint",
            Self::Sqlfluff => "sqlfluff",
            Self::Ktlint => "ktlint",
            Self::Stylelint => "stylelint",
            Self::Deno => "deno",
            Self::AnsibleLint => "ansible-lint",
            Self::Actionlint => "actionlint",
            Self::Credo => "credo",
            Self::DartAnalyze => "dart-analyze",
            Self::Tflint => "tflint",
            Self::Bandit => "bandit",
            Self::Semgrep => "semgrep",
            Self::HelmLint => "helm-lint",
            Self::CargoDeny => "cargo-deny",
            Self::Oxlint => "oxlint",
            Self::Trivy => "trivy",
            Self::Checkov => "checkov",
            Self::Detekt => "detekt",
            Self::Gitleaks => "gitleaks",
        }
    }
}

/// Match display-oriented ecosystem linters and security scanners routed via
/// `known::ROUTED` (shared with `justless_analytics::filters_cli` so `filters show`
/// stays in lockstep with `justless_state::capture`).
pub fn known_tool_for_words(words: &[&str]) -> Option<Tool> {
    let owned = justless_shell::wrappers::effective(words);
    let refs: Vec<&str> = match &owned {
        Some(w) => w.iter().map(String::as_str).collect(),
        None => words.to_vec(),
    };
    let tool = justless_shell::filters::unwrap_tool(&refs);
    let (&program, args) = tool.split_first()?;
    let base = justless_core::view_util::program_name(program);
    match (base, args) {
        ("trivy", _) => justless_shell::known::is_trivy_display_args(args).then_some(Tool::Trivy),
        ("checkov", _) => {
            justless_shell::known::is_checkov_display_args(args).then_some(Tool::Checkov)
        }
        ("detekt", _) => {
            justless_shell::known::is_detekt_display_args(args).then_some(Tool::Detekt)
        }
        ("gitleaks", _) => {
            justless_shell::known::is_gitleaks_display_args(args).then_some(Tool::Gitleaks)
        }
        _ => {
            if justless_core::view_util::has_non_human_lint_flag(args, false) {
                return None;
            }
            match (base, args) {
                ("phpstan", ["analyse" | "analyze", ..]) => Some(Tool::Phpstan),
                ("clang-tidy", _) => Some(Tool::ClangTidy),
                ("cppcheck", _) => Some(Tool::Cppcheck),
                ("yamllint", _) => Some(Tool::Yamllint),
                ("markdownlint" | "markdownlint-cli2", _) => Some(Tool::Markdownlint),
                ("sqlfluff", ["lint", ..]) => Some(Tool::Sqlfluff),
                ("ktlint", _) => Some(Tool::Ktlint),
                ("stylelint", _) => Some(Tool::Stylelint),
                ("deno", ["lint" | "check", ..]) => Some(Tool::Deno),
                ("ansible-lint", _) => Some(Tool::AnsibleLint),
                ("actionlint", _) => Some(Tool::Actionlint),
                ("mix", ["credo", ..]) => Some(Tool::Credo),
                ("dart" | "flutter", ["analyze", tail @ ..]) => {
                    (!justless_core::view_util::has_non_human_lint_flag(tail, true))
                        .then_some(Tool::DartAnalyze)
                }
                _ => None,
            }
        }
    }
}

const MAX_FINDINGS: usize = 20_000;
const EXCERPT_LINES: usize = 10;
const SHOWN_LOCATIONS: usize = 4;
const SHOWN_OUTCOMES: usize = 4;
const SHOWN_CHANGES: usize = 24;
const SHOWN_PACKAGES: usize = 6;
const SHOWN_TARGETS: usize = 4;

static RUST_HEADER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(error|warning)(?:\[([A-Za-z0-9_/-]+)\])?: (.+)$").unwrap());
static DENO_CHECK_HEADER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(TS\d+)\s+\[(ERROR|WARNING)\]:\s+(.+)$").unwrap());
static CODE_HEADER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([A-Z]{1,4}[0-9]{2,5}) (?:\[\*\] )?(.+)$").unwrap());
static OXLINT_HEADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^\s*([×✖!⚠x])\x{fe0f}?\s+([A-Za-z0-9_@/-]+\([A-Za-z0-9_./-]+\)|(?:@[a-z0-9_-]+/)?[a-z][a-z0-9_]*(?:-[a-z0-9_]+|/[a-z0-9_-]+)+):\s+(.+)$",
    )
    .unwrap()
});
static OXLINT_ZERO: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^Found 0 warnings? and 0 errors?\.?\s*$").unwrap());
static OXLINT_FINISHED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^Finished in \S+ on \d+ files?(?: with \d+ rules?)?(?: using \d+ threads?)?\.?\s*$",
    )
    .unwrap()
});
static TRIVY_LOG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\d{4}-\d{2}-\d{2}T\S+\s+(?:INFO|WARN)\s+").unwrap());
static TRIVY_TARGET: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(\S.*?)\s+\((npm|cargo|pip|pipenv|poetry|uv|gomod|gobinary|yarn|pnpm|bun|bundler|composer|jar|pom|gradle|nuget|pub|mix|swift|dockerfile|terraform|cloudformation|kubernetes|helm|azure-arm|ansible|secrets|alpine|debian|ubuntu|redhat|centos|amazon|oracle|suse|photon|wolfi|chainguard|distroless|os-pkgs|python-pkg|node-pkg|rust-binary|conan|conda|cocoapods|hex|hackage)\)\s*$",
    )
    .unwrap()
});
static TRIVY_UNDERLINE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^={3,}\s*$").unwrap());
static TRIVY_TOTAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(Total|Failures):\s+(\d+)\s+\(UNKNOWN:\s*\d+,\s*LOW:\s*\d+").unwrap()
});
static TRIVY_TESTS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^Tests:\s+(\d+)\s+\(SUCCESSES:\s*\d+,\s*FAILURES:\s*(\d+)\)").unwrap()
});
static TRIVY_MISCONFIG_HEAD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^([A-Z][A-Z0-9_-]*\d[A-Z0-9_-]*)\s+\((CRITICAL|HIGH|MEDIUM|LOW|UNKNOWN)\):\s+(.+)$",
    )
    .unwrap()
});
static TRIVY_SEV_HEAD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(CRITICAL|HIGH|MEDIUM|LOW|UNKNOWN):\s+(.+?)\s+\(([A-Za-z0-9_.-]+)\)\s*$").unwrap()
});
static TRIVY_BLOCK_LOC: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s+([^\s:][^:\r\n]*):(\d+)(?:-(\d+))?\s*$").unwrap());
static TRIVY_BLOCK_SNIPPET: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*(?:\d+|\.\.\.)\s+[┌│└\[\s]").unwrap());
static CHECKOV_CHECK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"^Check:\s+([A-Z][A-Z0-9_]+):\s+"?(.+?)"?\s*$"#).unwrap());
static CHECKOV_RESULTS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^Passed checks:\s*(\d+),\s*Failed checks:\s*(\d+),\s*Skipped checks:\s*(\d+)")
        .unwrap()
});
static CHECKOV_FRAMEWORK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z][a-z0-9_-]* scan results:\s*$").unwrap());
static CHECKOV_RESOURCE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s+(FAILED|PASSED|SKIPPED) for resource:\s+(.+?)\s*$").unwrap());
static CHECKOV_FILE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s+File:\s+(.+?):(\d+)(?:-(\d+))?\s*$").unwrap());
static CHECKOV_SEVERITY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s+Severity:\s+(CRITICAL|HIGH|MEDIUM|LOW|INFO)\s*$").unwrap());
static DETEKT_RULESET: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([a-z][a-z0-9_-]*)\s+-\s+\d+(?:min|h|d|s)\s+debt\s*$").unwrap());
static DETEKT_FINDING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^\s+([A-Z][A-Za-z0-9_]+)\s+-\s+(.+?)\s+at\s+([^\s:](?:[^:]|:[^\s\d])*?\.(?:kt|kts|java)):(\d+)(?::(\d+))?(?:\s+-\s+(.+))?\s*$",
    )
    .unwrap()
});
static DETEKT_OVERALL_DEBT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^Overall debt:\s+(\S+)\s*$").unwrap());
static DETEKT_RULESET_COUNT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z][a-z0-9_-]*\s+-\s+\d+\s+findings?\s*$").unwrap());
static DETEKT_FAILED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:Build|Analysis) failed with \d+ (?:weighted )?issues?\.?\s*$").unwrap()
});
static DETEKT_CLEAN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^detekt finished in \d+\s*ms\.?\s*$").unwrap());
static GITLEAKS_FIELD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(Finding|Secret|RuleID|Entropy|File|Line|StartLine|EndLine|Commit|Author|Email|Date|Message|Link|Fingerprint):\s*(.*)$",
    )
    .unwrap()
});
static GITLEAKS_BANNER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*(?:○|│╲|│ ○|○ ░|░\s+gitleaks)\s*$").unwrap());
static GITLEAKS_LOG_INFO: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:\d{1,2}:\d{2}(?:AM|PM)\s+)?INF\s+(?:\d+\s+commits?\s+scanned\.?|scanned\s+~.*|scan completed in\s+\S+|no leaks found)\s*$",
    )
    .unwrap()
});
static GITLEAKS_LOG_LEAKS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:\d{1,2}:\d{2}(?:AM|PM)\s+)?WRN\s+leaks found:\s*(\d+)\s*$").unwrap()
});
static BIOME_HEADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(\S.*?)(?::(\d+):(\d+))?\s+((?:lint|format|organizeImports|assist|parse|suppressions)[/\w-]*)(?:\s+\[?(FIXABLE)\]?)?\s+━{3,}",
    )
    .unwrap()
});
static BIOME_SUMMARY_BAR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:check|lint|format|ci|migrate|search)\s+━{3,}").unwrap());
static BIOME_MSG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s+([×✖!⚠ℹ])\x{fe0f}?\s+(.+)$").unwrap());
static BIOME_FIX_NOTE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s+[ℹi]\s+(?i:(safe|unsafe))\s+fix:").unwrap());
static BIOME_SUMMARY_MSG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s+[×✖!⚠ℹ]\x{fe0f}?\s+Some (?:errors|warnings|infos) were emitted while running ")
        .unwrap()
});
static BIOME_STATUS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:Checked|Formatted|Linted) \d+ files? in \S+(?:\.\s+(?:No fixes applied\.|Fixed \d+ files?\.|Applied \d+ (?:safe |unsafe )?fix(?:es)?\.))?$",
    )
    .unwrap()
});
static ARROW: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^\s*(?:(?:-->|╭▸|┌─)\s*(.+?):(\d+)(?::(\d+))?\s*|(?:╭─|,-)\[(.+?):(\d+)(?::(\d+))?\]\s*)$",
    )
    .unwrap()
});
static AT_LOC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s+at\s+(?:file://)?([^()\r\n]+?\.[A-Za-z0-9]+):(\d+)(?::(\d+))?\s*$").unwrap()
});
static ATTRIBUTE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"#\[(?:warn|deny|forbid|allow|expect)\(([A-Za-z0-9_:]+)\)\]|`-[DWF] ([A-Za-z0-9_:-]+)` implied by|index\.html#([a-z0-9_]+)",
    )
    .unwrap()
});
// Source excerpts and suggested edits inside a rustc block, which can quote attributes.
static SNIPPET: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*(?:\d*\s*\||\d+\s*[+~-]\s)").unwrap());
static TSC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(\S.*?)\((\d+),(\d+)\): (error|warning) (TS\d+): (.+)$").unwrap()
});
static TSC_PRETTY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(\S.*?):(\d+):(\d+)\s+-\s+(error|warning)\s+(TS\d+):\s+(.+)$").unwrap()
});
static TSC_PRETTY_FRAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:\s*\d+\s+\S|\s*~+\s*$)").unwrap());
static TSC_CLEAN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^Found 0 errors?\.?\s*$").unwrap());
static MYPY_CLEAN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^Success: no issues found in \d+ source files?\s*$").unwrap());
static MYPY_FILE_NOTE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^([^\s:](?:[^:]|:[^\s\d])*?\.[A-Za-z0-9]+):\s+note:\s+").unwrap()
});
static MSBUILD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^\s*(\S.*?)\((\d+),(\d+)\): (error|warning) ([A-Z]{1,6}\d+): (.+?)(?: \[[^\]]+\])?$",
    )
    .unwrap()
});
static MAVEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\[(ERROR|WARNING)\] (.+?):\[(\d+)(?:,(\d+))?\] (.+)$").unwrap());
static JAVAC_LINT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\[([a-z][a-z0-9_-]*)\]\s+(.+)$").unwrap());
static KOTLIN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([ew]): (?:file://)?(.+?):(\d+):(\d+):?\s+(.+)$").unwrap());
static GO_PACKAGE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^# [A-Za-z0-9_./-]+(?: \[[A-Za-z0-9_./-]+\])?$").unwrap());
static CPPCHECK_BRACKET: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:\[.+?:\d+(?::\d+)?\]\s*->\s*)?\[([^\[\]]+?):(\d+)(?::(\d+))?\]:\s+\((error|warning|style|performance|portability|information)\)\s+(.+)$",
    )
    .unwrap()
});
static MARKDOWNLINT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(\S.*?):(\d+)(?::(\d+))?:?\s+(?:(error|warning)\s+)?(MD\d{3}(?:/[a-z0-9-]+)*)\s+(.+)$",
    )
    .unwrap()
});
static STYLELINT_COMPACT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(\S.*?):\s+line\s+(\d+),\s+col\s+(\d+),\s+(error|warning)\s+-\s+(.+?)(?:\s+\((@?[\w./-]+)\))?\s*$",
    )
    .unwrap()
});
static SQLFLUFF_HEADER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^== \[(.+?)\] (FAIL|WARNING|PASS|SKIP)\s*$").unwrap());
static SQLFLUFF_ROW: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^L:\s*(\d+)\s*\|\s*P:\s*(\d+)\s*\|\s*([A-Z][A-Z0-9]{1,5})\s*\|\s*(.+?)\s*$")
        .unwrap()
});
static PHPSTAN_BORDER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*-{3,}\s+-{3,}\s*$").unwrap());
static PHPSTAN_HEADER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s+Line\s{2,}(\S.*?)\s*$").unwrap());
static PHPSTAN_GENERAL_HEADER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s+Error\s*$").unwrap());
static PHPSTAN_ROW: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s+(\d+|-)\s{2,}(.+?)\s*$").unwrap());
static PHPSTAN_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*🪪\s+([A-Za-z][A-Za-z0-9_.-]*)\s*$").unwrap());
static PHPSTAN_RAW: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^([^\s:](?:[^:]|:[^\s\d])*?\.(?:php|phtml|inc|module|install|theme)):(\d+):([^\s:].*)$",
    )
    .unwrap()
});
static CREDO_ONELINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:[┃|]\s*)?\[([WDRFC])\]\s+[↑↗→↘↓]\s+([^\s:](?:[^:]|:[^\s\d])*?\.[A-Za-z0-9]+):(\d+)(?::(\d+))?\s+(.+?)\s*$",
    )
    .unwrap()
});
static CREDO_HEADER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:[┃|]\s*)?\[([WDRFC])\]\s+[↑↗→↘↓]\s+(.+?)\s*$").unwrap());
static CREDO_LOC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:[┃|]\s*|\s+)([^\s:](?:[^:]|:[^\s\d])*?\.[A-Za-z0-9]+):(\d+)(?::(\d+))?(?:\s+#\([^)]*\))?\s*$",
    )
    .unwrap()
});
static ANSIBLE_BLOCK_HEADER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([a-z][a-z0-9_-]*(?:\[[a-z0-9_.-]+\])?):\s+(.+)$").unwrap());
static ANSIBLE_LOC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^([^\s:](?:[^:]|:[^\s\d])*?\.[A-Za-z0-9]+):(\d+)(?::(\d+))?(?:$|\s+.*)$").unwrap()
});
// A path may contain spaces and a colon that is not followed by whitespace or a digit,
// such as a Windows drive, so `note: see a.rs:3: x` and `warning: …` never match.
static LOCATED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^([^\s:](?:[^:]|:[^\s\d])*?\.[A-Za-z0-9]+):(\d+)(?::(\d+))?:\s+(.+)$").unwrap()
});
static SEVERITY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?i)(fatal error|error|warning|note|info|information|style|performance|portability|hint|refactor|convention)(?:\[([A-Za-z0-9_]+)\])?:\s*(.+)$",
    )
    .unwrap()
});
static BRACKET_SEVERITY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?i)\[(error|warning)\]\s+(.+)$").unwrap());
static DASH_SEVERITY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?i)(error|warning|notice)\s+-\s+(.+)$").unwrap());
static TFLINT_HEADER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(Error|Warning|Notice):\s+(.+)$").unwrap());
static TFLINT_LOC: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s+on\s+(.+?)\s+line\s+(\d+)(?:,\s+.*)?:\s*$").unwrap());
static TFLINT_REF: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^Reference:\s+https?://\S+\s*$").unwrap());
static TFLINT_CLEAN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^0 issue\(s\) found:?\s*$").unwrap());
static BANDIT_ISSUE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^>> Issue:\s+\[([A-Z]\d{3}(?::[A-Za-z0-9_]+)?)\]\s+(.+)$").unwrap()
});
static BANDIT_SEVERITY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s+Severity:\s+(High|Medium|Low|Undefined)\s+Confidence:\s+(High|Medium|Low|Undefined)\s*$")
        .unwrap()
});
static BANDIT_LOC: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s+Location:\s+(.+?):(\d+)(?::(\d+))?\s*$").unwrap());
static BANDIT_META: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s+(?:CWE|More Info):\s+").unwrap());
static BANDIT_SNIPPET: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\d+[\t ]").unwrap());
static BANDIT_SEP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^-{10,}\s*$").unwrap());
static BANDIT_RUN_STARTED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^Run started:\d{4}-\d{2}-\d{2}").unwrap());
static BANDIT_LOG_INFO: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\[main\]\tINFO\t").unwrap());
static BANDIT_LOC_COUNT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s+Total lines of code:\s+(\d+)\s*$").unwrap());
static BANDIT_SKIPPED_META: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s+Total (?:lines skipped|potential issues skipped)\b").unwrap()
});
static BANDIT_METRIC_ROW: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s+(Undefined|Low|Medium|High):\s+(\d+)\s*$").unwrap());
static BANDIT_FILES_SKIPPED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^Files skipped \((\d+)\):\s*$").unwrap());
static SEMGREP_ARROW_RULE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*(❯{1,3}❱|❱)\s+([A-Za-z0-9_./:-]+)\s*$").unwrap());
static SEMGREP_PLAIN_RULE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(\s+)([A-Za-z0-9_-]+(?:\.[A-Za-z0-9_-]+)+)\s*$").unwrap());
static SEMGREP_FILE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(\s+)([^\s:][^:\r\n]*?\.[A-Za-z0-9]{1,8}|(?:[^\s:]*[/\\])?(?:Dockerfile|Makefile|Containerfile|Jenkinsfile))\s*$",
    )
    .unwrap()
});
static SEMGREP_SNIPPET: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*(\d+)┆(.*)$").unwrap());
static SEMGREP_SEP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*⋮┆(.*)$").unwrap());
static SEMGREP_AUTOFIX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*▶▶┆").unwrap());
static SEMGREP_BOX_BORDER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[┌└][─ ○]+[┐┘]\s*$").unwrap());
static SEMGREP_BOX_TITLE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^│\s*(.+?)\s*│\s*$").unwrap());
static SEMGREP_FINDINGS_COUNT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*(?:•\s*)?Findings:\s*(\d+)\b").unwrap());
static SEMGREP_RAN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^Ran \d+ rules? on \d+ files?:\s*(\d+) findings?\.?\s*$").unwrap()
});
static SEMGREP_STATUS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:\s*Scanning \d+ files?\b|✅ Scan completed successfully\.?$|\s*[•◦]\s+(?:Rules run|Targets scanned|Parsed lines|Scan skipped|Files skipped|\d+ files? matching)\b)",
    )
    .unwrap()
});
static HELM_HEADER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^==> Linting\s+(.+?)\s*$").unwrap());
static HELM_FINDING: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\[(ERROR|WARNING|INFO)\]\s+([^:\s][^:]*?):\s+(.+)$").unwrap());
static HELM_SUMMARY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:Error:\s+)?(\d+) chart\(s\) linted,\s+(\d+) chart\(s\) failed\s*$").unwrap()
});
static HELM_PARSE_LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"parse error at \(([^():]+):(\d+)\):\s*(.+)$").unwrap());
static HELM_TEMPLATE_LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"template:\s+([^:\s]+):(\d+)(?::(\d+))?:").unwrap());
static HELM_YAML_LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"yaml:\s+line\s+(\d+):").unwrap());
static CARGO_DENY_OUTCOME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:(?:advisories|bans|licenses|sources) (?:ok|FAILED|warnings)(?:,\s*)?)+$")
        .unwrap()
});
static RUBOCOP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^([CWEFRI]): (?:\[(?:Correctable|Corrected)\] )?([A-Z][A-Za-z0-9]*(?:/[A-Z][A-Za-z0-9_]*)+): (.+)$",
    )
    .unwrap()
});
static RUBOCOP_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^([^\s:][^:\r\n]*):(\d+):(\d+):\s+([CWEFRI]):\s+(?:\[(?:Correctable|Corrected)\]\s+)?([A-Z][A-Za-z0-9]*(?:/[A-Z][A-Za-z0-9_]*)+):\s+(.+)$",
    )
    .unwrap()
});
static RUBOCOP_SIMPLE_FILE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^== (\S.*?) ==\s*$").unwrap());
static RUBOCOP_SIMPLE_ROW: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^([CWEFRI]):\s*(\d+):\s*(\d+):\s+(?:\[(?:Correctable|Corrected)\]\s+)?([A-Z][A-Za-z0-9]*(?:/[A-Z][A-Za-z0-9_]*)+):\s+(.+)$",
    )
    .unwrap()
});
static RUBOCOP_CARET: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*\^+(?:\s*\^+)*\s*$").unwrap());
static RUBOCOP_INSPECTING: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^Inspecting \d+ files?$").unwrap());
static RUBOCOP_PROGRESS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[.CWEFRI]+$").unwrap());
static RUBOCOP_CLEAN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\d+ files? inspected, no offenses detected$").unwrap());
static CREDO_FLYCHECK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([WDRFC]):\s+(.+)$").unwrap());
static ANSIBLE_SUB_RULE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([a-z][a-z0-9_-]*\[[a-z0-9_.-]+\]):\s+(.+)$").unwrap());
static ANSIBLE_KEBAB_RULE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([a-z][a-z0-9]*-[a-z0-9-]+):\s+(.+)$").unwrap());
static ANSIBLE_YAML_RULE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([a-z][a-z0-9_-]+):\s+(.+)$").unwrap());
static LEADING_CODE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([A-Z]{1,4}[0-9]{2,5})(:?) (?:\[\*\] )?(.+)$").unwrap());
static TRAILING_BRACKET: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(.+?)\s+\[(-?[A-Za-z][\w.:/,=-]*)\]$").unwrap());
static TRAILING_PAREN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(.+?)\s+\(([a-z][a-z0-9_-]*(?::[a-z][a-z0-9_-]+)?|[A-Z]{1,4}[0-9]{2,5})\)$")
        .unwrap()
});
// ESLint, stylelint and yamllint print file headers. Absolute names may contain spaces;
// relative names stay strict so source lines such as ShellCheck's `ls $DIR/*.txt` are never headers.
static ESLINT_FILE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:(?:/|[A-Za-z]:[\\/])[^:]*?|(?:\.{0,2}/)?[^\s:]+)\.[A-Za-z0-9]+$").unwrap()
});
static YAMLLINT_ROW: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s+(\d+):(\d+)\s+(error|warning)\s+(.+?)\s{2,}\(([a-z][a-z0-9_-]+)\)\s*$")
        .unwrap()
});
static STYLELINT_ROW: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s+(\d+):(\d+)\s+(✖|×|⚠|‼|!)\s+(.+?)(?:\s{2,}(@?[\w./-]+))?\s*$").unwrap()
});
static ESLINT_ROW: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s+(\d+):(\d+)\s+(error|warning)\s+(.+?)(?:\s{2,}(@?[\w./-]+))?\s*$").unwrap()
});
static PYRIGHT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*(\S.*?):(\d+):(\d+) - (error|warning|information): (.*)$").unwrap()
});
static PYRIGHT_RULE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(.*?)\s*\((report[A-Za-z0-9_]+)\)\s*$").unwrap());
static PYRIGHT_CLEAN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^0 errors, 0 warnings, 0 (?:informations|notes)\s*$").unwrap());
static HADOLINT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(\S.*?):(\d+)(?::(\d+))? ((?:DL|SC)\d{4}) (?i:(error|warning|info|style)): (.+)$")
        .unwrap()
});
static DART_ANALYZE_START: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*(?i)(error|warning|info|hint)\s+(•|-)\s+(.+)$").unwrap());
static DART_ANALYZE_LOC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^([^\s:](?:[^:]|:[^\s\d])*?\.[A-Za-z0-9]+):(\d+)(?::(\d+))?$").unwrap()
});
static DART_ANALYZE_RULE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z][A-Za-z0-9_.-]*$").unwrap());
static DART_ANALYZE_STATUS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"^(?:Analyzing .+\.\.\.(?:\s+\d+(?:\.\d+)?s)?$|No issues found!(?: \(ran in [^)]+\))?$|Running "flutter pub get" in .+\.\.\.(?:\s+\d+(?:\.\d+)?s)?$)"#,
    )
    .unwrap()
});
static SHELLCHECK_FILE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^In (.+) line (\d+):$").unwrap());
static SHELLCHECK_ROW: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*\^-*\^?\s*(SC\d+) \((\w+)\): (.+)$").unwrap());
// A tool's own count, kept so a mismatch with the grouped header stays visible.
static TOTAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:Found \d+ (?:errors?|warnings?|infos?|problems?|issues?|diagnostics?|fixable diagnostics?)\b|Skipped \d+ suggested fix(?:es)?\b|ESLint found too many warnings\b|\d+ (?:errors?|problems?|issues?|offenses?)\b|\d+ warnings? potentially fixable\b|[1-9]\d* issue\(s\) found\b|\d+ files? inspected\b|Summary: [1-9]\d* error\(s\)|Failed: \d+ failure\(s\)|\d+ mods/funs, found [1-9]\d* |\d+ (?:warnings? and \d+ )?errors? generated\.?$)",
    )
    .unwrap()
});
static CLANG_TIDY_GENERATED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(\d+) warnings? generated\.?$").unwrap());
static CLANG_TIDY_SUPPRESSED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^Suppressed (\d+) warnings? \([^)]*\)\.?$").unwrap());
static CLANG_TIDY_HEADER_FILTER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^Use -header-filter=\S+ to display ").unwrap());
static PHPSTAN_STATUS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:Note: Using configuration file \S|\s*\d+/\d+\s+\[[▓░= >#-]+\]\s+\d+%\s*$|\s*\[OK\] No errors\s*$)",
    )
    .unwrap()
});
static CPPCHECK_STATUS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:Checking \S.* \.\.\.$|\d+/\d+ files? checked \d+% done$|nofile:0:0: information: Active checkers: .*\[checkersReport\]$)",
    )
    .unwrap()
});
static MARKDOWNLINT_STATUS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:markdownlint-cli2 v\S+|Finding: \S|Linting: \d+ file\(s\)$|Summary: 0 error\(s\)$)",
    )
    .unwrap()
});
static SQLFLUFF_CLEAN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:== \[.+?\] (?:PASS|SKIP)\s*$|All Finished\b)").unwrap());
static DENO_STATUS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:Checked \d+ files?(?: (?:in \S+|\([^)]+\)))?\.?$|Check (?:file|https?)://\S+$|Download https?://\S+$)",
    )
    .unwrap()
});
static ANSIBLE_CLEAN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:Passed(?: with [^:]+)?: 0 failure\(s\), 0 warning\(s\)(?:$|\s|\.)|WARNING\s+Listing 0 violation\(s\)(?:$|\s|\.))",
    )
    .unwrap()
});
static CREDO_CLEAN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:Checking \d+ source files? \.\.\.$|Please report incorrect results: https://github\.com/rrrene/credo/issues$|Analysis took \S+ seconds? \(.+\)$|\d+ mods/funs, found no issues\.$|Use `mix credo explain` to explain issues\b)",
    )
    .unwrap()
});
// The package and, in recent Cargo, the target, such as `(lib test)` or `(bin "x")`.
static UNCOMPILED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^error: could not compile `([^`]+)`(?: \(([^)]+)\))?").unwrap());
pub static CARGO_STATUS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^ +(?:Compiling|Checking|Finished|Building|Blocking|Fresh|Documenting|Generated|Scraping|Downloaded|Downloading|Updating|Locking|Adding|Running|Packaging|Verifying) \S",
    )
    .unwrap()
});
static CMAKE_PROGRESS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^\[\s*\d{1,3}%\] (?:Building|Linking|Built target|Generating|Scanning dependencies|Consolidate compiler generated dependencies|Automatic (?:MOC|UIC|RCC)|Creating library|Copying|Updating) \S",
    )
    .unwrap()
});
static CMAKE_DONE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^-- (?:Configuring done|Generating done|Build files have been written to:)")
        .unwrap()
});
static CMAKE_BUILT_FINAL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\[\s*100%\] Built target \S").unwrap());
static STEP_PROGRESS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\[\d+/\d+\] \S").unwrap());
static NINJA_STATUS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^ninja: (?:no work to do\.|Entering directory )").unwrap());
static MAKE_STATUS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^g?make(?:\[\d+\])?: (?:Entering directory |Leaving directory |Nothing to be done for |.+ is up to date\.$)",
    )
    .unwrap()
});
static GRADLE_STATUS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:> Task :[A-Za-z0-9_.:-]+(?: (?:UP-TO-DATE|NO-SOURCE|FROM-CACHE|SKIPPED))?|> Configure project :[A-Za-z0-9_.:-]*|BUILD SUCCESSFUL(?: in .+)?|\d+ actionable tasks?: (?:\d+ (?:executed|up-to-date|from cache)(?:, )?)+)$",
    )
    .unwrap()
});
static DOTNET_STATUS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:MSBuild version \S|\s*Determining projects to restore\.\.\.|\s*All projects are up-to-date for restore\.|\s*Nothing to do\. None of the projects specified contain packages to restore\.|\s*Restored \S|\s*Restore complete\b|  +\S+ -> \S|  +\S+ succeeded \(\S+\)(?: → \S+)?$|Build succeeded(?:\.| in \S+)$|\s*0 Warning\(s\)$|\s*0 Error\(s\)$|Time Elapsed \d{2}:\d{2}:\d{2})",
    )
    .unwrap()
});
static SWIFT_STATUS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:Building for (?:debugging|release)\.\.\.|Planning build|Build (?:of product '[^']+' )?complete!(?: \(\S+\))?)$",
    )
    .unwrap()
});
static GO_STATUS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^go: downloading \S+ \S+$").unwrap());
// Unlocated linker and compiler/project errors that must stay visible even when
// the same stream also contains located warnings or errors.
static UNLOCATED_ERROR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:(?:[^\s:]*[/\\])?(?:ld(?:\.(?:lld|gold|bfd))?|lld|collect2|clang(?:\+\+)?|gcc|g\+\+|cc|c\+\+|link(?:\.exe)?|ar|ranlib|swiftc|swift-frontend|javac|kotlinc):.*?(?:\berror\b|undefined reference|undefined symbol|multiple definition|cannot find -l|returned \d+ exit status|linker command failed)|(?i:undefined (?:reference to|symbols? for)\b)|(?i:(?:csc|vbc|fsc|msbuild)\s*:\s*error\s+[A-Z]{1,6}\d+:)|\S+\.(?:csproj|fsproj|vbproj|vcxproj|sln|props|targets)\s*:\s*error\s+[A-Z]{1,6}\d+:)",
    )
    .unwrap()
});
static BUILD_OUTCOME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:g?make(?:\[\d+\])?: \*\*\*|ninja: build stopped:|FAILED: |FAILURE: |BUILD FAILED\b|Build FAILED\.)",
    )
    .unwrap()
});

#[derive(Clone, Copy, PartialEq, Eq)]
enum StatusKind {
    Cargo,
    Build,
    Lint,
}

#[derive(Clone, Copy)]
enum Classify {
    Matched,
    Status((StatusKind, bool, bool)),
    Other,
}

/// Recognize a clean build or linter status line, whether it carries the final
/// completion notice for the one-line clean summary, and whether it requires a
/// completion notice before [`Lint::clean`] may succeed.
fn build_status(line: &str) -> Option<(StatusKind, bool, bool)> {
    let first = *line.as_bytes().first()?;
    if first == b' ' && CARGO_STATUS.is_match(line) {
        return Some((
            StatusKind::Cargo,
            line.trim_start().starts_with("Finished "),
            false,
        ));
    }
    if first == b'[' && CMAKE_PROGRESS.is_match(line) {
        return Some((StatusKind::Build, CMAKE_BUILT_FINAL.is_match(line), false));
    }
    if line.starts_with("-- ") && CMAKE_DONE.is_match(line) {
        return Some((
            StatusKind::Build,
            line.starts_with("-- Build files have been written to:"),
            false,
        ));
    }
    if first == b'['
        && STEP_PROGRESS.is_match(line)
        && !line.contains("FAILED")
        && !line.contains("error:")
        && !line.contains("warning:")
    {
        return Some((StatusKind::Build, false, false));
    }
    if line.starts_with("ninja: ") && NINJA_STATUS.is_match(line) {
        return Some((StatusKind::Build, line == "ninja: no work to do.", false));
    }
    if (line.starts_with("make") || line.starts_with("gmake")) && MAKE_STATUS.is_match(line) {
        return Some((
            StatusKind::Build,
            line.contains("Nothing to be done for ") || line.ends_with(" is up to date."),
            false,
        ));
    }
    if (matches!(first, b'>' | b'B') || first.is_ascii_digit()) && GRADLE_STATUS.is_match(line) {
        return Some((
            StatusKind::Build,
            line.starts_with("BUILD SUCCESSFUL"),
            false,
        ));
    }
    if (line == "[INFO]" || line.starts_with("[INFO] "))
        && !line.starts_with("[INFO] Tests run:")
        && !line.contains("BUILD FAILURE")
    {
        return Some((
            StatusKind::Build,
            line.trim() == "[INFO] BUILD SUCCESS",
            false,
        ));
    }
    if (matches!(first, b'M' | b'B' | b'T' | b'D' | b'A' | b'N' | b'R' | b'0')
        || line.starts_with(char::is_whitespace))
        && DOTNET_STATUS.is_match(line)
    {
        return Some((
            StatusKind::Build,
            line.starts_with("Build succeeded"),
            false,
        ));
    }
    if matches!(first, b'B' | b'P') && SWIFT_STATUS.is_match(line) {
        return Some((
            StatusKind::Build,
            line.starts_with("Build ") && line.contains("complete!"),
            false,
        ));
    }
    if line.starts_with("go: downloading ") && GO_STATUS.is_match(line) {
        return Some((StatusKind::Build, false, false));
    }
    if (matches!(first, b'N' | b'[')
        || first.is_ascii_digit()
        || line.starts_with(char::is_whitespace))
        && PHPSTAN_STATUS.is_match(line)
    {
        let finished = line.trim() == "[OK] No errors";
        return Some((StatusKind::Lint, finished, !finished));
    }
    if first.is_ascii_digit()
        && let Some(c) = CLANG_TIDY_GENERATED.captures(line)
    {
        let count: usize = c[1].parse().unwrap_or(1);
        return Some((StatusKind::Lint, count == 0, count > 0));
    }
    if line.starts_with("Suppressed ") && CLANG_TIDY_SUPPRESSED.is_match(line) {
        return Some((StatusKind::Lint, true, false));
    }
    if line.starts_with("Use -header-filter=") && CLANG_TIDY_HEADER_FILTER.is_match(line) {
        return Some((StatusKind::Lint, false, true));
    }
    if (line.starts_with("Checking ") || line.starts_with("nofile:0:0: ") || first.is_ascii_digit())
        && CPPCHECK_STATUS.is_match(line)
    {
        return Some((StatusKind::Lint, line.ends_with("100% done"), false));
    }
    if (line.starts_with("markdownlint-cli2 v")
        || line.starts_with("Finding: ")
        || line.starts_with("Linting: ")
        || line == "Summary: 0 error(s)")
        && MARKDOWNLINT_STATUS.is_match(line)
    {
        let finished = line == "Summary: 0 error(s)";
        return Some((StatusKind::Lint, finished, !finished));
    }
    if (line.starts_with("== [") || line.starts_with("All Finished"))
        && SQLFLUFF_CLEAN.is_match(line)
    {
        let finished = line.starts_with("All Finished");
        return Some((StatusKind::Lint, finished, false));
    }
    if (line.starts_with("Check") || line.starts_with("Download ")) && DENO_STATUS.is_match(line) {
        return Some((StatusKind::Lint, line.starts_with("Checked "), false));
    }
    if (line.starts_with("Passed") || line.starts_with("WARNING")) && ANSIBLE_CLEAN.is_match(line) {
        let finished = line.starts_with("Passed");
        return Some((StatusKind::Lint, finished, !finished));
    }
    if (line.starts_with("Checking ")
        || line.starts_with("Please report ")
        || line.starts_with("Analysis took ")
        || line.starts_with("Use ")
        || first.is_ascii_digit())
        && CREDO_CLEAN.is_match(line)
    {
        let finished = line.ends_with("found no issues.");
        return Some((StatusKind::Lint, finished, !finished));
    }
    if (line.starts_with("Analyzing ")
        || line.starts_with("No issues found!")
        || line.starts_with("Running \"flutter pub get\" in "))
        && DART_ANALYZE_STATUS.is_match(line)
    {
        let finished = line.starts_with("No issues found!");
        return Some((StatusKind::Lint, finished, !finished));
    }
    if line.starts_with("0 issue(s) found") && TFLINT_CLEAN.is_match(line) {
        return Some((StatusKind::Lint, true, false));
    }
    if (line.starts_with("┌") || line.starts_with("└")) && SEMGREP_BOX_BORDER.is_match(line) {
        return Some((StatusKind::Lint, false, true));
    }
    if line.starts_with("│")
        && let Some(c) = SEMGREP_BOX_TITLE.captures(line)
    {
        let title = c[1].trim();
        if matches!(title, "Scan Status" | "Scan Summary") || title.starts_with("0 Code Finding") {
            return Some((StatusKind::Lint, false, true));
        }
    }
    if SEMGREP_STATUS.is_match(line) {
        return Some((StatusKind::Lint, false, true));
    }
    if (line.starts_with("Checked ")
        || line.starts_with("Formatted ")
        || line.starts_with("Linted "))
        && BIOME_STATUS.is_match(line)
    {
        return Some((StatusKind::Lint, true, false));
    }
    if line.starts_with("Inspecting ") && RUBOCOP_INSPECTING.is_match(line) {
        return Some((StatusKind::Lint, false, true));
    }
    if first.is_ascii_digit() && RUBOCOP_CLEAN.is_match(line) {
        return Some((StatusKind::Lint, true, false));
    }
    if line.starts_with("Found 0 ") && (OXLINT_ZERO.is_match(line) || TSC_CLEAN.is_match(line)) {
        return Some((StatusKind::Lint, true, false));
    }
    if line.starts_with("0 errors, ") && PYRIGHT_CLEAN.is_match(line) {
        return Some((StatusKind::Lint, true, false));
    }
    if line.starts_with("Success: ") && MYPY_CLEAN.is_match(line) {
        return Some((StatusKind::Lint, true, false));
    }
    if line.starts_with("Finished in ") && OXLINT_FINISHED.is_match(line) {
        return Some((StatusKind::Lint, true, false));
    }
    if first.is_ascii_digit() && TRIVY_LOG.is_match(line) {
        return Some((StatusKind::Lint, false, true));
    }
    if line.starts_with("detekt finished in ") && DETEKT_CLEAN.is_match(line) {
        return Some((StatusKind::Lint, true, false));
    }
    if is_checkov_banner_line(line) {
        return Some((StatusKind::Lint, false, true));
    }
    if GITLEAKS_BANNER.is_match(line) {
        return Some((StatusKind::Lint, false, true));
    }
    if GITLEAKS_LOG_INFO.is_match(line) {
        let finished = line.trim_end().ends_with("no leaks found");
        return Some((StatusKind::Lint, finished, !finished));
    }
    None
}

fn is_checkov_banner_line(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.starts_with("By Prisma Cloud | version:")
        || trimmed.starts_with("___| |__")
        || trimmed.starts_with("/ __| '_ \\")
        || trimmed.starts_with("| (__| | | |")
        || trimmed.starts_with("\\___|_| |_|")
        || trimmed == "_               _"
}

fn is_build_outcome(text: &str) -> bool {
    if let Some(rest) = text.strip_prefix("[ERROR]") {
        let rest = rest.trim();
        return !rest.is_empty()
            && !rest.chars().all(|c| c == '-' || c == '=')
            && !rest.starts_with("-> [Help ")
            && !rest.starts_with("To see the full stack trace")
            && !rest.starts_with("Re-run Maven")
            && !rest.starts_with("For more information");
    }
    matches!(
        text.as_bytes().first(),
        Some(b'g' | b'm' | b'n' | b'F' | b'B')
    ) && BUILD_OUTCOME.is_match(text)
}
static QUOTED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"`[^`]*`|'[^']*'|"[^"]*""#).unwrap());

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum Fixability {
    #[default]
    None,
    Fixable,
    Safe,
    Unsafe,
}

#[derive(Clone)]
struct Finding {
    severity: Severity,
    /// Secondary priority rank within the same [`Severity`] (0 = highest; e.g.
    /// Trivy CRITICAL=0 ahead of HIGH=1, MEDIUM=2 ahead of LOW=3).
    priority: u8,
    fixability: Fixability,
    rule: Option<String>,
    message: String,
    file: String,
    line: usize,
    end_line: Option<usize>,
    column: Option<usize>,
    /// Optional resource/package descriptor (e.g. Checkov resource name or
    /// Trivy `pkg installed->fixed`) rendered alongside locations.
    resource: Option<String>,
    stream: Stream,
    first: usize,
    last: usize,
    excerpt: Vec<String>,
}

impl Finding {
    fn new(severity: Severity, rule: Option<String>, message: &str, stream: Stream) -> Self {
        Self {
            severity,
            priority: 0,
            fixability: Fixability::None,
            rule,
            message: short(message.trim(), 300),
            file: String::new(),
            line: 0,
            end_line: None,
            column: None,
            resource: None,
            stream,
            first: 0,
            last: 0,
            excerpt: Vec::new(),
        }
    }

    fn at(mut self, root: &str, file: &str, line: &str, column: Option<regex::Match>) -> Self {
        (self.file, self.line, self.column) = position(root, file, line, column);
        self
    }

    fn lines(mut self, n: usize, excerpt: &str) -> Self {
        self.first = n;
        self.last = n;
        self.excerpt = vec![short(excerpt, 240)];
        self
    }

    fn position(&self) -> String {
        match self.column {
            Some(column) => format!("{}:{column}", self.line),
            None => self.line.to_string(),
        }
    }

    fn place(&self) -> String {
        format!("{}:{}", self.file, self.position())
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Severity {
    Error,
    Warning,
}

impl Severity {
    fn parse(text: &str) -> Self {
        if text.eq_ignore_ascii_case("e")
            || text.eq_ignore_ascii_case("f")
            || contains_ascii_ci(text.as_bytes(), b"error")
        {
            Self::Error
        } else {
            Self::Warning
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warning",
        }
    }
}

/// Lines of one stream that no shape recognized.
#[derive(Default)]
struct Other {
    count: usize,
    first: usize,
    last: usize,
    head: String,
    tail: VecDeque<String>,
}

impl Other {
    fn note(&mut self, n: usize, line: &str) {
        let line = short(line.trim_end(), 240);
        if self.count == 0 {
            self.first = n;
            self.head = line;
        } else {
            self.tail.push_back(line);
            if self.tail.len() > 2 {
                self.tail.pop_front();
            }
        }
        self.count += 1;
        self.last = n;
    }
}

/// Pending two-line Ansible-lint finding header awaiting its `path:line` location.
struct AnsiblePending {
    rule: String,
    message: String,
    severity: Severity,
    line_no: usize,
    stream: Stream,
    raw: String,
}

/// Active Bandit `>> Issue: [BXXX:name]` finding block.
struct BanditBlock {
    finding: Finding,
    tagged_severity: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BanditFooter {
    None,
    CodeScanned,
    RunMetrics,
    BySeverity,
    ByConfidence,
}

/// Active Semgrep rule block accumulating description, details, and one or more `N┆` snippets.
struct SemgrepRule {
    file: String,
    rule: String,
    severity: Severity,
    message: String,
    header_line: usize,
    stream: Stream,
    header_excerpt: Vec<String>,
    saw_details: bool,
    pushed_any: bool,
    current: Option<Finding>,
    expect_new_snippet: bool,
}

/// Column index map for a Trivy vulnerability table.
struct TrivyColMap {
    library: usize,
    vuln_id: usize,
    severity: usize,
    installed: Option<usize>,
    fixed: Option<usize>,
    title: Option<usize>,
}

/// Buffered multi-line row inside a Trivy vulnerability table.
struct TrivyRowBuf {
    library: String,
    vuln_id: String,
    severity: String,
    installed: String,
    fixed: String,
    title: String,
    first: usize,
    last: usize,
}

/// Active Trivy vulnerability ASCII/Unicode table.
struct TrivyTable {
    stream: Stream,
    file: String,
    cols: Option<TrivyColMap>,
    row: Option<TrivyRowBuf>,
}

/// Active Trivy misconfiguration or secret block (`DS002 (HIGH): ...`).
struct TrivyBlock {
    finding: Finding,
    is_secret: bool,
}

/// Active Checkov check block (`Check: CKV_AWS_18: "..."`).
struct CheckovBlock {
    finding: Finding,
    passed_or_skipped: bool,
}

/// Active Gitleaks finding block — structurally omits `Finding:` and `Secret:`
/// values so raw secrets can never be stored or echoed in grouped output.
struct GitleaksBlock {
    stream: Stream,
    first: usize,
    last: usize,
    rule: Option<String>,
    file: Option<String>,
    line: usize,
}

pub struct Lint {
    root: String,
    tool: Option<Tool>,
    findings: Vec<Finding>,
    block: Option<Finding>,
    /// Active Credo multi-line issue block (`[W] ↗ msg` + `┃   file:line:col`).
    credo_block: Option<Finding>,
    /// Active TFLint multi-line issue block (`Warning: msg (rule)` + `  on path line N:`).
    tflint_block: Option<Finding>,
    /// Active Bandit multi-line issue block (`>> Issue: [B101:assert_used] ...`).
    bandit_block: Option<BanditBlock>,
    /// Whether any Bandit header/issue line has been observed on this run.
    bandit_seen: bool,
    bandit_footer: BanditFooter,
    bandit_scanned_line: Option<(Stream, usize)>,
    bandit_sev_line: Option<(Stream, usize)>,
    bandit_sev_counts: [usize; 4],
    bandit_sev_seen: bool,
    /// Active Semgrep file header `(path, leading_indent)`.
    semgrep_file: Option<(String, usize)>,
    /// Active Semgrep rule block.
    semgrep_rule: Option<SemgrepRule>,
    /// Active Helm chart header from `==> Linting <path>`.
    helm_chart: Option<String>,
    /// Trivy scanner state.
    trivy_seen: bool,
    trivy_pending_target: Option<(String, String, Stream)>,
    trivy_target: Option<(String, String)>,
    trivy_table: Option<TrivyTable>,
    trivy_block: Option<TrivyBlock>,
    /// Checkov scanner state.
    checkov_seen: bool,
    checkov_block: Option<CheckovBlock>,
    /// Detekt analyzer state.
    detekt_seen: bool,
    detekt_ruleset: Option<String>,
    /// Gitleaks scanner state.
    gitleaks_seen: bool,
    gitleaks_block: Option<GitleaksBlock>,
    /// The last one-line finding, which indented detail lines extend.
    open: Option<usize>,
    /// Whether `open` is a TypeScript (`tsc`) finding whose nested indented
    /// explanation lines (`Type '...' is not assignable to type '...'`) should
    /// stay attached without being split by generic build-status patterns.
    open_is_tsc: bool,
    /// Active `tsc --pretty` finding across blank-separated code frames:
    /// `(finding_index, stream, saw_blank)`.
    tsc_pretty_open: Option<(usize, Stream, bool)>,
    /// Pending RuboCop source snippet (stage 1) and caret underline (stage 2).
    rubocop_open: Option<(usize, u8)>,
    /// Active RuboCop `--format simple` file header (`== path ==`).
    rubocop_file: Option<String>,
    /// Whether `Inspecting N files` has been observed (gates progress-dot status).
    rubocop_inspecting: bool,
    /// Whether a trailing Biome summary bar (`check ━━━`) was just seen.
    biome_summary_bar: bool,
    /// Follow-up `note:` lines and their snippets extend only the preceding finding's
    /// archive span `[stream:A-B]` without adding to its excerpt or finding count.
    note_open: Option<usize>,
    last_located: Option<(usize, Stream)>,
    /// Active file header for ESLint, stylelint and yamllint standard rows.
    file_header: Option<String>,
    /// Active PHPStan file table: `(path, seen_header_separator)`.
    phpstan_file: Option<(String, bool)>,
    /// Active PHPStan general (unlocated) Error table: `0 = none, 1 = saw border, 2 = saw Error, 3 = in body`.
    phpstan_general: u8,
    /// Active SQLFluff `== [path] FAIL` file header.
    sqlfluff_file: Option<String>,
    /// Pending Ansible-lint `rule[sub]: message` header awaiting `path:line`.
    ansible_pending: Option<AnsiblePending>,
    shellcheck_line: Option<(String, String, usize, Stream)>,
    /// Whether a `# pkg/path` Go compiler header was seen on this run.
    go_package: bool,
    outcomes: Vec<(String, Vec<String>)>,
    hidden_outcomes: usize,
    /// Packages that failed to compile, each with its failed targets in order. An
    /// empty target stands for a line that named none.
    uncompiled: Vec<(String, Vec<String>)>,
    uncompiled_line: String,
    uncompiled_at: String,
    unlocated_errors: usize,
    other: [Other; 2],
    /// Recognized build/lint status lines among `other`, per stream: count, first and last line.
    status: [(usize, usize, usize); 2],
    /// Whether every recognized status line so far came from Cargo.
    cargo_status_only: bool,
    /// Whether every recognized status line so far came from a linter.
    lint_status_only: bool,
    /// Whether a seen status line requires a completion notice before [`Self::clean`] fires.
    needs_completion: bool,
    /// Counts from `clang-tidy` `N warnings generated.` and `Suppressed M warnings (...)` lines.
    clang_generated: usize,
    clang_suppressed: usize,
    /// Non-blank lines per stream, whatever shape read them.
    lines: [usize; 2],
    /// The last completion status line (such as Cargo's `Finished` or PHPStan's `[OK] No errors`).
    finished: String,
    overflow: bool,
}

impl Lint {
    pub fn new(root: &Path) -> Self {
        let mut root = root.to_string_lossy().into_owned();
        if !root.ends_with('/') {
            root.push('/');
        }
        Self {
            root,
            tool: None,
            findings: Vec::new(),
            block: None,
            credo_block: None,
            tflint_block: None,
            bandit_block: None,
            bandit_seen: false,
            bandit_footer: BanditFooter::None,
            bandit_scanned_line: None,
            bandit_sev_line: None,
            bandit_sev_counts: [0; 4],
            bandit_sev_seen: false,
            semgrep_file: None,
            semgrep_rule: None,
            helm_chart: None,
            trivy_seen: false,
            trivy_pending_target: None,
            trivy_target: None,
            trivy_table: None,
            trivy_block: None,
            checkov_seen: false,
            checkov_block: None,
            detekt_seen: false,
            detekt_ruleset: None,
            gitleaks_seen: false,
            gitleaks_block: None,
            open: None,
            open_is_tsc: false,
            tsc_pretty_open: None,
            rubocop_open: None,
            rubocop_file: None,
            rubocop_inspecting: false,
            biome_summary_bar: false,
            note_open: None,
            last_located: None,
            file_header: None,
            phpstan_file: None,
            phpstan_general: 0,
            sqlfluff_file: None,
            ansible_pending: None,
            shellcheck_line: None,
            go_package: false,
            outcomes: Vec::new(),
            hidden_outcomes: 0,
            uncompiled: Vec::new(),
            uncompiled_line: String::new(),
            uncompiled_at: String::new(),
            unlocated_errors: 0,
            other: Default::default(),
            status: [(0, 0, 0); 2],
            cargo_status_only: true,
            lint_status_only: true,
            needs_completion: false,
            clang_generated: 0,
            clang_suppressed: 0,
            lines: [0; 2],
            finished: String::new(),
            overflow: false,
        }
    }

    pub fn for_tool(root: &Path, tool: Tool) -> Self {
        let mut lint = Self::new(root);
        lint.tool = Some(tool);
        lint
    }

    pub fn observe(&mut self, text: &str, n: usize, stream: Stream) {
        if self.overflow {
            return;
        }
        if self.findings.len() >= MAX_FINDINGS || text.len() > 64 * 1024 {
            self.overflow = true;
            return;
        }
        let cleaned = strip_ansi_cow(text.trim_end_matches(['\n', '\r']));
        let line = cleaned.as_ref();
        let non_blank = !line.trim().is_empty();
        if non_blank {
            self.lines[stream as usize] += 1;
        }
        match self.classify(line, n, stream) {
            Classify::Matched => {}
            Classify::Status((kind, finished, requires_completion)) => {
                if non_blank {
                    self.other[stream as usize].note(n, line);
                    let status = &mut self.status[stream as usize];
                    *status = (status.0 + 1, if status.0 == 0 { n } else { status.1 }, n);
                    if kind != StatusKind::Cargo {
                        self.cargo_status_only = false;
                    }
                    if kind != StatusKind::Lint {
                        self.lint_status_only = false;
                    }
                    if requires_completion {
                        self.needs_completion = true;
                    }
                    if line.as_bytes().first().is_some_and(u8::is_ascii_digit)
                        && let Some(c) = CLANG_TIDY_GENERATED.captures(line)
                    {
                        self.clang_generated += c[1].parse::<usize>().unwrap_or(0);
                    } else if line.starts_with("Suppressed ")
                        && let Some(c) = CLANG_TIDY_SUPPRESSED.captures(line)
                    {
                        self.clang_suppressed += c[1].parse::<usize>().unwrap_or(0);
                    }
                    if finished {
                        self.finished = short(line.trim(), 200);
                    }
                }
            }
            Classify::Other => {
                if non_blank {
                    self.other[stream as usize].note(n, line);
                }
            }
        }
    }

    /// One line for a run that printed only recognized build or lint status lines
    /// (Cargo, CMake, Ninja, Make, Gradle, Maven, dotnet, Swift, Go, PHPStan,
    /// clang-tidy, cppcheck, markdownlint-cli2, SQLFluff, Deno, Ansible-lint or
    /// Credo), with the range of those lines on each stream and any completion
    /// line. `None` when the run printed anything else.
    pub fn clean(&self, label: &str) -> Option<String> {
        // A shape can take a line without a finding, as a warning without a
        // location, so every line counts.
        let only_status = (0..2).all(|i| self.lines[i] == self.status[i].0);
        if self.overflow
            || !only_status
            || self.block.is_some()
            || self.credo_block.is_some()
            || self.tflint_block.is_some()
            || self.bandit_block.is_some()
            || self.semgrep_rule.is_some()
            || self.trivy_table.is_some()
            || self.trivy_block.is_some()
            || self.checkov_block.is_some()
            || self.gitleaks_block.is_some()
            || self.ansible_pending.is_some()
            || !self.findings.is_empty()
            || !self.outcomes.is_empty()
            || !self.uncompiled.is_empty()
            || self.hidden_outcomes > 0
            || self.clang_generated != self.clang_suppressed
            || (self.needs_completion && self.finished.is_empty())
            || self.status.iter().all(|status| status.0 == 0)
        {
            return None;
        }
        let kind = if self.cargo_status_only {
            "cargo"
        } else if self.lint_status_only {
            "lint"
        } else {
            "build"
        };
        let mut line = String::with_capacity(label.len() + self.finished.len() + 96);
        let _ = write!(line, "{label}: 0 findings");
        for stream in [Stream::Stdout, Stream::Stderr] {
            let (count, first, last) = self.status[stream as usize];
            if count > 0 {
                let name = stream.name();
                let _ = write!(
                    line,
                    " · {count} {kind} status line(s) [{name}:{first}-{last}]"
                );
            }
        }
        if !self.finished.is_empty() {
            let _ = write!(line, " · {}", self.finished);
        }
        line.push('\n');
        Some(line)
    }

    /// Record a line and return whether it belonged to a recognized shape.
    fn classify(&mut self, line: &str, n: usize, stream: Stream) -> Classify {
        // Pending Trivy `<target> (<type>)` line promoted when followed by `====`.
        if let Some((target_file, target_kind, p_stream)) = self.trivy_pending_target.take()
            && p_stream == stream
            && TRIVY_UNDERLINE.is_match(line)
        {
            self.trivy_seen = true;
            self.trivy_target = Some((target_file, target_kind));
            self.file_header = None;
            self.last_located = None;
            return Classify::Status((StatusKind::Lint, false, true));
        }
        // Active Trivy vulnerability ASCII/Unicode table.
        if self
            .trivy_table
            .as_ref()
            .is_some_and(|t| t.stream == stream)
        {
            if let Some(res) = self.observe_trivy_table_line(line, n) {
                return res;
            }
            self.close_trivy_table();
        }
        // Active Trivy misconfiguration / secret block (`DS002 (HIGH): ...`).
        if let Some(tb) = self
            .trivy_block
            .as_mut()
            .filter(|b| b.finding.stream == stream)
        {
            let trimmed_b = line.trim();
            let ends = TRIVY_MISCONFIG_HEAD.is_match(line)
                || TRIVY_SEV_HEAD.is_match(line)
                || TRIVY_TOTAL.is_match(trimmed_b)
                || TRIVY_TESTS.is_match(trimmed_b)
                || TRIVY_TARGET.is_match(line)
                || TRIVY_LOG.is_match(line);
            if !ends {
                if trimmed_b.is_empty() {
                    return Classify::Matched;
                }
                if is_trivy_block_rule(trimmed_b) {
                    tb.finding.last = n;
                    return Classify::Matched;
                }
                if tb.finding.file.is_empty()
                    && line.starts_with(char::is_whitespace)
                    && let Some(c) = TRIVY_BLOCK_LOC.captures(line)
                {
                    let (file, row, _) = position(&self.root, &c[1], &c[2], None);
                    tb.finding.file = file;
                    tb.finding.line = row;
                    tb.finding.end_line = c.get(3).and_then(|m| m.as_str().parse().ok());
                    tb.finding.last = n;
                    return Classify::Matched;
                }
                if TRIVY_BLOCK_SNIPPET.is_match(line)
                    || trimmed_b.starts_with("See https://")
                    || trimmed_b.starts_with("See http://")
                    || tb.is_secret
                    || !tb.finding.file.is_empty()
                {
                    // Never copy snippet or secret lines into excerpt; preserve only log line range.
                    tb.finding.last = n;
                    return Classify::Matched;
                }
                // Description prose before the divider/location line.
                tb.finding.last = n;
                return Classify::Matched;
            }
            self.close_trivy_block();
        }
        // Active Checkov check block (`Check: CKV_AWS_18: "..."`).
        if let Some(cb) = self
            .checkov_block
            .as_mut()
            .filter(|b| b.finding.stream == stream)
        {
            let trimmed_c = line.trim();
            let ends = CHECKOV_CHECK.is_match(line)
                || CHECKOV_RESULTS.is_match(trimmed_c)
                || CHECKOV_FRAMEWORK.is_match(trimmed_c)
                || (!trimmed_c.is_empty() && !line.starts_with([' ', '\t']));
            if !ends {
                if trimmed_c.is_empty() {
                    return Classify::Matched;
                }
                if let Some(c) = CHECKOV_RESOURCE.captures(line) {
                    if &c[1] == "FAILED" {
                        cb.finding.resource = Some(c[2].trim().to_owned());
                    } else {
                        cb.passed_or_skipped = true;
                    }
                    cb.finding.last = n;
                    return Classify::Matched;
                }
                if let Some(c) = CHECKOV_FILE.captures(line) {
                    let raw_path = c[1].trim();
                    let cleaned_path = if raw_path.starts_with(&self.root) {
                        raw_path
                    } else {
                        raw_path.strip_prefix('/').unwrap_or(raw_path)
                    };
                    let (file, row, _) = position(&self.root, cleaned_path, &c[2], None);
                    cb.finding.file = file;
                    cb.finding.line = row;
                    cb.finding.end_line = c.get(3).and_then(|m| m.as_str().parse().ok());
                    cb.finding.last = n;
                    return Classify::Matched;
                }
                if let Some(c) = CHECKOV_SEVERITY.captures(line) {
                    let (sev, prio) = security_severity(&c[1]);
                    cb.finding.severity = sev;
                    cb.finding.priority = prio;
                    cb.finding.last = n;
                    return Classify::Matched;
                }
                // Guide, Calling File, Evaluating, or indented snippet lines extend span only.
                cb.finding.last = n;
                return Classify::Matched;
            }
            self.close_checkov();
        }
        // Active Gitleaks finding block — discards raw `Finding:`/`Secret:` payloads.
        if let Some(gl) = self.gitleaks_block.as_mut().filter(|b| b.stream == stream) {
            if let Some(c) = GITLEAKS_FIELD.captures(line) {
                let key = &c[1];
                let val = c[2].trim();
                if key == "Finding" && (gl.rule.is_some() || gl.file.is_some()) {
                    self.close_gitleaks();
                    self.gitleaks_block = Some(GitleaksBlock {
                        stream,
                        first: n,
                        last: n,
                        rule: None,
                        file: None,
                        line: 0,
                    });
                    return Classify::Matched;
                }
                gl.last = n;
                match key {
                    "RuleID" if !val.is_empty() => gl.rule = Some(val.to_owned()),
                    "File" if !val.is_empty() => gl.file = Some(val.to_owned()),
                    "Line" | "StartLine" => gl.line = val.parse().unwrap_or(0),
                    _ => {} // Deliberately discard Finding/Secret/Commit/Message/etc.
                }
                return Classify::Matched;
            }
            self.close_gitleaks();
            if line.trim().is_empty() {
                return Classify::Matched;
            }
        }
        // Two-line Ansible-lint block: a pending `rule[sub]: message` header promotes to
        // a finding only when the immediately following line on the same stream is `path:line`.
        if let Some(pending) = self.ansible_pending.take()
            && pending.stream == stream
            && line.contains(':')
            && let Some(c) = ANSIBLE_LOC.captures(line)
        {
            let mut finding = Finding::new(
                pending.severity,
                Some(pending.rule),
                &pending.message,
                stream,
            )
            .at(&self.root, &c[1], &c[2], c.get(3))
            .lines(pending.line_no, &pending.raw);
            finding.last = n;
            finding.excerpt.push(short(line.trim(), 240));
            self.push(finding, false);
            return Classify::Matched;
        }
        // Active Credo multi-line issue block (`[W] ↗ msg` + `┃   path:line:col`).
        if let Some(credo) = self.credo_block.as_mut().filter(|b| b.stream == stream) {
            let ends = line.trim().is_empty()
                || CREDO_HEADER.is_match(line)
                || CREDO_ONELINE.is_match(line)
                || TOTAL.is_match(line.trim())
                || build_status(line).is_some()
                || (!credo.file.is_empty() && !line.starts_with('┃') && !line.starts_with('|'));
            if !ends {
                if credo.file.is_empty()
                    && line.contains(':')
                    && let Some(c) = CREDO_LOC.captures(line)
                {
                    (credo.file, credo.line, credo.column) =
                        position(&self.root, &c[1], &c[2], c.get(3));
                    credo.last = n;
                    if credo.excerpt.len() < EXCERPT_LINES {
                        credo.excerpt.push(short(line.trim(), 240));
                    }
                    return Classify::Matched;
                }
                if credo.file.is_empty() && (line.starts_with('┃') || line.starts_with('|')) {
                    let body = line.trim_start_matches(['┃', '|']).trim();
                    if !body.is_empty() {
                        let combined = format!("{} {body}", credo.message);
                        credo.message = short(&combined, 300);
                        credo.last = n;
                        if credo.excerpt.len() < EXCERPT_LINES {
                            credo.excerpt.push(short(line.trim(), 240));
                        }
                        return Classify::Matched;
                    }
                }
                if !credo.file.is_empty() && (line.starts_with('┃') || line.starts_with('|')) {
                    credo.last = n;
                    if credo.excerpt.len() < EXCERPT_LINES {
                        credo.excerpt.push(short(line.trim(), 240));
                    }
                    return Classify::Matched;
                }
            }
            self.close_credo();
        }
        // Active TFLint default multi-line block (`Warning: msg (rule)` + `  on path line N:`).
        if let Some(tf) = self.tflint_block.as_mut().filter(|b| b.stream == stream) {
            if tf.file.is_empty() {
                if line.trim().is_empty() {
                    return Classify::Matched;
                }
                if let Some(c) = TFLINT_LOC.captures(line) {
                    (tf.file, tf.line, tf.column) = position(&self.root, &c[1], &c[2], None);
                    tf.last = n;
                    if tf.excerpt.len() < EXCERPT_LINES {
                        tf.excerpt.push(short(line.trim(), 240));
                    }
                    return Classify::Matched;
                }
                self.close_tflint();
            } else {
                if line.trim().is_empty() {
                    return Classify::Matched;
                }
                if TFLINT_REF.is_match(line) {
                    tf.last = n;
                    if tf.excerpt.len() < EXCERPT_LINES {
                        tf.excerpt.push(short(line.trim(), 240));
                    }
                    self.close_tflint();
                    return Classify::Matched;
                }
                if line.starts_with(char::is_whitespace) && !TFLINT_LOC.is_match(line) {
                    tf.last = n;
                    if tf.excerpt.len() < EXCERPT_LINES {
                        tf.excerpt.push(short(line, 240));
                    }
                    return Classify::Matched;
                }
                self.close_tflint();
            }
        }
        // Active Bandit multi-line finding block (`>> Issue: [BXXX:name] ...`).
        if let Some(b) = self
            .bandit_block
            .as_mut()
            .filter(|b| b.finding.stream == stream)
        {
            if BANDIT_SEP.is_match(line) {
                self.close_bandit();
                return Classify::Matched;
            }
            let ends = BANDIT_ISSUE.is_match(line)
                || line == "Code scanned:"
                || line == "Run metrics:"
                || BANDIT_FILES_SKIPPED.is_match(line);
            if !ends {
                if line.trim().is_empty() {
                    return Classify::Matched;
                }
                if let Some(c) = BANDIT_SEVERITY.captures(line) {
                    let level = &c[1];
                    if level.eq_ignore_ascii_case("high") {
                        b.finding.severity = Severity::Error;
                    } else {
                        b.finding.severity = Severity::Warning;
                    }
                    if !b.tagged_severity {
                        let tagged = format!("[{level}] {}", b.finding.message);
                        b.finding.message = short(&tagged, 300);
                        b.tagged_severity = true;
                    }
                    b.finding.last = n;
                    if b.finding.excerpt.len() < EXCERPT_LINES {
                        b.finding.excerpt.push(short(line.trim(), 240));
                    }
                    return Classify::Matched;
                }
                if let Some(c) = BANDIT_LOC.captures(line) {
                    (b.finding.file, b.finding.line, b.finding.column) =
                        position(&self.root, &c[1], &c[2], c.get(3));
                    b.finding.last = n;
                    if b.finding.excerpt.len() < EXCERPT_LINES {
                        b.finding.excerpt.push(short(line.trim(), 240));
                    }
                    return Classify::Matched;
                }
                if BANDIT_META.is_match(line) {
                    b.finding.last = n;
                    if b.finding.excerpt.len() < EXCERPT_LINES {
                        b.finding.excerpt.push(short(line.trim(), 240));
                    }
                    return Classify::Matched;
                }
                if BANDIT_SNIPPET.is_match(line) {
                    b.finding.last = n;
                    if b.finding.excerpt.len() < EXCERPT_LINES {
                        b.finding.excerpt.push(short(line, 240));
                    }
                    return Classify::Matched;
                }
                if !b.tagged_severity
                    && b.finding.file.is_empty()
                    && line.starts_with(char::is_whitespace)
                {
                    let combined = format!("{} {}", b.finding.message, line.trim());
                    b.finding.message = short(&combined, 300);
                    b.finding.last = n;
                    return Classify::Matched;
                }
            }
            self.close_bandit();
        }
        // Active Semgrep rule block (rule ID + description + `Details:` + one or more `N┆` snippets).
        if let Some(sg) = self.semgrep_rule.as_mut().filter(|r| r.stream == stream) {
            if line.trim().is_empty() {
                return Classify::Matched;
            }
            if let Some(c) = SEMGREP_SNIPPET.captures(line) {
                if sg.expect_new_snippet || sg.current.is_none() {
                    if let Some(prev) = sg.current.take() {
                        self.findings.push(prev);
                        sg.pushed_any = true;
                    }
                    let start_line = if sg.expect_new_snippet && sg.header_line == 0 {
                        n
                    } else {
                        let first = sg.header_line;
                        sg.header_line = 0;
                        first
                    };
                    let msg = if sg.message.is_empty() {
                        sg.rule.as_str()
                    } else {
                        sg.message.as_str()
                    };
                    let mut finding = Finding::new(sg.severity, Some(sg.rule.clone()), msg, stream)
                        .at(&self.root, &sg.file, &c[1], None);
                    finding.first = start_line;
                    finding.last = n;
                    finding.excerpt = sg.header_excerpt.clone();
                    if finding.excerpt.len() < EXCERPT_LINES {
                        finding.excerpt.push(short(line.trim(), 240));
                    }
                    sg.current = Some(finding);
                    sg.expect_new_snippet = false;
                } else if let Some(curr) = sg.current.as_mut() {
                    curr.last = n;
                    if curr.excerpt.len() < EXCERPT_LINES {
                        curr.excerpt.push(short(line.trim(), 240));
                    }
                }
                return Classify::Matched;
            }
            if let Some(c) = SEMGREP_SEP.captures(line) {
                if c[1].contains("---") {
                    if let Some(prev) = sg.current.take() {
                        self.findings.push(prev);
                        sg.pushed_any = true;
                    }
                    sg.expect_new_snippet = true;
                } else if let Some(curr) = sg.current.as_mut() {
                    curr.last = n;
                }
                return Classify::Matched;
            }
            if SEMGREP_AUTOFIX.is_match(line) {
                if let Some(curr) = sg.current.as_mut() {
                    curr.last = n;
                    if curr.excerpt.len() < EXCERPT_LINES {
                        curr.excerpt.push(short(line.trim(), 240));
                    }
                } else if sg.header_excerpt.len() < EXCERPT_LINES {
                    sg.header_excerpt.push(short(line.trim(), 240));
                }
                return Classify::Matched;
            }
            if sg.current.is_none()
                && line.starts_with(char::is_whitespace)
                && !SEMGREP_ARROW_RULE.is_match(line)
                && !SEMGREP_FINDINGS_COUNT.is_match(line)
                && !SEMGREP_STATUS.is_match(line)
            {
                let trimmed = line.trim();
                if trimmed.starts_with("Details:") {
                    sg.saw_details = true;
                    if sg.header_excerpt.len() < EXCERPT_LINES {
                        sg.header_excerpt.push(short(trimmed, 240));
                    }
                } else if !sg.saw_details {
                    if sg.message.is_empty() {
                        sg.message = short(trimmed, 300);
                    } else {
                        let combined = format!("{} {trimmed}", sg.message);
                        sg.message = short(&combined, 300);
                    }
                    if sg.header_excerpt.len() < EXCERPT_LINES {
                        sg.header_excerpt.push(short(trimmed, 240));
                    }
                }
                return Classify::Matched;
            }
            self.close_semgrep();
        }
        if let Some(block) = self.block.as_mut().filter(|b| b.stream == stream) {
            let ends = RUST_HEADER.is_match(line)
                || DENO_CHECK_HEADER.is_match(line)
                || CODE_HEADER.is_match(line)
                || OXLINT_HEADER.is_match(line)
                || BIOME_HEADER.is_match(line)
                || BIOME_SUMMARY_BAR.is_match(line)
                || MAVEN.is_match(line)
                || KOTLIN.is_match(line)
                || MSBUILD.is_match(line)
                || CARGO_DENY_OUTCOME.is_match(line.trim())
                || TOTAL.is_match(line.trim())
                || build_status(line).is_some();
            if line.is_empty() && !ends {
                return Classify::Matched;
            }
            if !ends {
                block.last = n;
                if block.file.is_empty() {
                    if let Some(c) = ARROW.captures(line) {
                        let (file, row, col) = match (c.get(1), c.get(2)) {
                            (Some(f), Some(r)) => (f.as_str(), r.as_str(), c.get(3)),
                            _ => (&c[4], &c[5], c.get(6)),
                        };
                        (block.file, block.line, block.column) =
                            position(&self.root, file, row, col);
                    } else if line.contains(':')
                        && let Some(c) = AT_LOC.captures(line)
                    {
                        (block.file, block.line, block.column) =
                            position(&self.root, &c[1], &c[2], c.get(3));
                    }
                }
                if let Some(c) = BIOME_FIX_NOTE.captures(line) {
                    block.fixability = if c[1].eq_ignore_ascii_case("safe") {
                        Fixability::Safe
                    } else {
                        Fixability::Unsafe
                    };
                }
                if block.message.is_empty()
                    && let Some(c) = BIOME_MSG.captures(line)
                {
                    let (sev, prio) = match &c[1] {
                        "×" | "✖" => (Severity::Error, 0),
                        "ℹ" => (Severity::Warning, 1),
                        _ => (Severity::Warning, 0),
                    };
                    block.severity = sev;
                    block.priority = prio;
                    block.message = short(c[2].trim(), 240);
                }
                if let Some(rule) = attribute(line) {
                    block.rule.get_or_insert(rule);
                }
                if block.excerpt.len() == EXCERPT_LINES && block.file.is_empty() {
                    // Without a location, the cause of a failure usually comes last.
                    block.excerpt.remove(1);
                }
                if block.excerpt.len() < EXCERPT_LINES {
                    block.excerpt.push(short(line, 240));
                }
                return Classify::Matched;
            }
        }
        if let Some((index, stage)) = self.rubocop_open.take()
            && self.findings[index].stream == stream
        {
            let trimmed_rc = line.trim();
            let stops = trimmed_rc.is_empty()
                || RUBOCOP_LINE.is_match(line)
                || RUBOCOP_SIMPLE_FILE.is_match(line)
                || (self.rubocop_file.is_some() && RUBOCOP_SIMPLE_ROW.is_match(line))
                || LOCATED.is_match(line)
                || TOTAL.is_match(trimmed_rc)
                || build_status(line).is_some()
                || UNLOCATED_ERROR.is_match(trimmed_rc)
                || matches!(trimmed_rc, "Offenses:")
                || starts_with_ignore_ascii_case(trimmed_rc, "error:")
                || starts_with_ignore_ascii_case(trimmed_rc, "fatal:")
                || trimmed_rc.starts_with("An error occurred");
            if !stops {
                if stage == 2 {
                    if RUBOCOP_CARET.is_match(line) {
                        let finding = &mut self.findings[index];
                        finding.last = n;
                        if finding.excerpt.len() < EXCERPT_LINES {
                            finding.excerpt.push(short(line, 240));
                        }
                        self.open = None;
                        return Classify::Matched;
                    }
                } else {
                    let finding = &mut self.findings[index];
                    finding.last = n;
                    if finding.excerpt.len() < EXCERPT_LINES {
                        finding.excerpt.push(short(line, 240));
                    }
                    self.rubocop_open = Some((index, 2));
                    self.open = None;
                    return Classify::Matched;
                }
            }
        }
        if let Some((index, prev_stream, saw_blank)) = self.tsc_pretty_open.take()
            && prev_stream == stream
        {
            let trimmed_ts = line.trim();
            if trimmed_ts.is_empty() {
                // Allow blank separator between the indented TS explanation and code frame.
                self.open = None;
                self.open_is_tsc = false;
                self.tsc_pretty_open = Some((index, stream, true));
                return Classify::Matched;
            }
            if saw_blank
                && !TSC_PRETTY.is_match(line)
                && !TSC.is_match(line)
                && !TOTAL.is_match(trimmed_ts)
                && (TSC_PRETTY_FRAME.is_match(line) || line.starts_with(char::is_whitespace))
            {
                self.findings[index].last = n;
                self.tsc_pretty_open = Some((index, stream, true));
                return Classify::Matched;
            }
            if !saw_blank {
                // Re-arm until a blank line or non-indented diagnostic closes the block.
                self.tsc_pretty_open = Some((index, stream, false));
            }
        }
        let is_continuation = |line: &str| {
            let trimmed = line.trim();
            (line.starts_with(char::is_whitespace) || SNIPPET.is_match(line))
                && !trimmed.is_empty()
                && !ESLINT_ROW.is_match(line)
                && !STYLELINT_ROW.is_match(line)
                && !YAMLLINT_ROW.is_match(line)
                && !PYRIGHT.is_match(line)
                && !SHELLCHECK_ROW.is_match(line)
                && !OXLINT_HEADER.is_match(line)
                && !MSBUILD.is_match(line)
                && !CREDO_HEADER.is_match(line)
                && !CREDO_ONELINE.is_match(line)
                && !PHPSTAN_HEADER.is_match(line)
                && !PHPSTAN_BORDER.is_match(line)
                && !DART_ANALYZE_START.is_match(line)
                && !DETEKT_FINDING.is_match(line)
                && !is_build_outcome(trimmed)
                && !TOTAL.is_match(trimmed)
                && build_status(line).is_none()
        };
        if let Some(index) = self.note_open.take()
            && self.findings[index].stream == stream
            && is_continuation(line)
        {
            self.findings[index].last = n;
            self.note_open = Some(index);
            return Classify::Matched;
        }
        if let Some(index) = self.open.take() {
            let open_is_tsc = self.open_is_tsc;
            self.open_is_tsc = false;
            let tsc_cont = open_is_tsc
                && line.starts_with(char::is_whitespace)
                && !line.trim().is_empty()
                && !TSC.is_match(line)
                && !TSC_PRETTY.is_match(line)
                && !TOTAL.is_match(line.trim());
            if self.findings[index].stream == stream
                && (tsc_cont || is_continuation(line))
                && !(self.phpstan_file.is_some() && PHPSTAN_ROW.is_match(line))
            {
                let finding = &mut self.findings[index];
                finding.last = n;
                if self.phpstan_file.is_some() {
                    if let Some(c) = PHPSTAN_ID.captures(line) {
                        finding.rule = Some(c[1].to_owned());
                    } else {
                        let trimmed = line.trim();
                        let is_meta = trimmed.starts_with(['💡', '✏', '⏰']);
                        let has_meta = finding
                            .excerpt
                            .iter()
                            .skip(1)
                            .any(|l| l.trim_start().starts_with(['💡', '✏', '⏰']));
                        if !is_meta && !has_meta && finding.rule.is_none() {
                            let combined = format!("{} {trimmed}", finding.message);
                            finding.message = short(&combined, 300);
                        } else if finding.excerpt.len() < EXCERPT_LINES {
                            finding.excerpt.push(short(trimmed, 240));
                        }
                    }
                } else {
                    if finding.rule.is_none()
                        && line.contains("(report")
                        && let Some(c) = PYRIGHT_RULE.captures(line)
                    {
                        finding.rule = Some(c[2].to_owned());
                    }
                    if finding.excerpt.len() < EXCERPT_LINES {
                        finding.excerpt.push(short(line, 240));
                    }
                }
                self.open = Some(index);
                self.open_is_tsc = open_is_tsc;
                return Classify::Matched;
            }
        }
        self.tsc_pretty_open = None;
        self.close();
        let trimmed = line.trim();
        // Gitleaks findings & zerolog summary lines (never echoes raw secrets).
        if GITLEAKS_BANNER.is_match(line) {
            if line.contains("gitleaks") {
                self.gitleaks_seen = true;
            }
            return Classify::Status((StatusKind::Lint, false, true));
        }
        if GITLEAKS_LOG_INFO.is_match(trimmed) {
            self.gitleaks_seen = true;
            let finished = trimmed.ends_with("no leaks found");
            return Classify::Status((StatusKind::Lint, finished, !finished));
        }
        if GITLEAKS_LOG_LEAKS.is_match(trimmed) {
            self.gitleaks_seen = true;
            self.outcome(trimmed, &[], stream, n);
            return Classify::Matched;
        }
        if let Some(c) = GITLEAKS_FIELD.captures(line) {
            let key = &c[1];
            let padded_gitleaks = line.starts_with("Finding:  ")
                || line.starts_with("Secret:  ")
                || line.starts_with("RuleID:  ");
            if padded_gitleaks
                || ((self.gitleaks_seen || self.tool == Some(Tool::Gitleaks))
                    && matches!(key, "Finding" | "Secret" | "RuleID"))
            {
                self.gitleaks_seen = true;
                self.last_located = None;
                self.file_header = None;
                let mut block = GitleaksBlock {
                    stream,
                    first: n,
                    last: n,
                    rule: None,
                    file: None,
                    line: 0,
                };
                if key == "RuleID" && !c[2].trim().is_empty() {
                    block.rule = Some(c[2].trim().to_owned());
                }
                self.gitleaks_block = Some(block);
                return Classify::Matched;
            }
        }
        // Checkov framework headers, check count summary, and check blocks.
        if CHECKOV_FRAMEWORK.is_match(trimmed) {
            self.checkov_seen = true;
            self.file_header = None;
            self.last_located = None;
            return Classify::Status((StatusKind::Lint, false, true));
        }
        if let Some(c) = CHECKOV_RESULTS.captures(trimmed) {
            self.checkov_seen = true;
            let failed: usize = c[2].parse().unwrap_or(1);
            if failed == 0 && self.findings.is_empty() {
                return Classify::Status((StatusKind::Lint, true, false));
            }
            self.outcome(trimmed, &[], stream, n);
            return Classify::Matched;
        }
        if line.starts_with("Check:")
            && let Some(c) = CHECKOV_CHECK.captures(line)
        {
            self.checkov_seen = true;
            self.last_located = None;
            self.file_header = None;
            let msg = c[2].trim().trim_end_matches('"');
            let mut finding = Finding::new(Severity::Error, Some(c[1].to_owned()), msg, stream);
            finding.first = n;
            finding.last = n;
            finding.excerpt = vec![short(&format!("{}: {msg}", &c[1]), 240)];
            self.checkov_block = Some(CheckovBlock {
                finding,
                passed_or_skipped: false,
            });
            return Classify::Matched;
        }
        // Trivy log lines, target headers, tables, totals, and misconfig/secret blocks.
        if TRIVY_LOG.is_match(line) {
            self.trivy_seen = true;
            return Classify::Status((StatusKind::Lint, false, true));
        }
        if (self.trivy_seen || self.trivy_target.is_some() || self.tool == Some(Tool::Trivy))
            && is_trivy_table_top_border(trimmed)
        {
            let file = self
                .trivy_target
                .as_ref()
                .map_or_else(String::new, |(f, _)| f.clone());
            self.trivy_table = Some(TrivyTable {
                stream,
                file,
                cols: None,
                row: None,
            });
            self.last_located = None;
            return Classify::Matched;
        }
        if let Some(c) = TRIVY_TOTAL.captures(trimmed) {
            self.trivy_seen = true;
            let count: usize = c[2].parse().unwrap_or(1);
            if count == 0 {
                return if self.findings.is_empty() {
                    Classify::Status((StatusKind::Lint, true, false))
                } else {
                    Classify::Matched
                };
            }
            self.outcome(trimmed, &[], stream, n);
            return Classify::Matched;
        }
        if let Some(c) = TRIVY_TESTS.captures(trimmed) {
            self.trivy_seen = true;
            let failed: usize = c[2].parse().unwrap_or(1);
            if failed == 0 {
                return if self.findings.is_empty() {
                    Classify::Status((StatusKind::Lint, true, false))
                } else {
                    Classify::Matched
                };
            }
            self.outcome(trimmed, &[], stream, n);
            return Classify::Matched;
        }
        if (self.trivy_seen || self.trivy_target.is_some() || self.tool == Some(Tool::Trivy))
            && let Some(c) = TRIVY_MISCONFIG_HEAD.captures(line)
        {
            self.trivy_seen = true;
            self.last_located = None;
            let (sev, prio) = security_severity(&c[2]);
            let msg = format!("[{}] {}", &c[2], c[3].trim());
            let mut finding = Finding::new(sev, Some(c[1].to_owned()), &msg, stream);
            finding.priority = prio;
            finding.first = n;
            finding.last = n;
            finding.excerpt = vec![short(&msg, 240)];
            let is_secret = self
                .trivy_target
                .as_ref()
                .is_some_and(|(_, k)| k == "secrets");
            self.trivy_block = Some(TrivyBlock { finding, is_secret });
            return Classify::Matched;
        }
        if (self.trivy_seen || self.trivy_target.is_some() || self.tool == Some(Tool::Trivy))
            && let Some(c) = TRIVY_SEV_HEAD.captures(line)
        {
            self.trivy_seen = true;
            self.last_located = None;
            let (sev, prio) = security_severity(&c[1]);
            let msg = format!("[{}] {}", &c[1], c[2].trim());
            let mut finding = Finding::new(sev, Some(c[3].to_owned()), &msg, stream);
            finding.priority = prio;
            finding.first = n;
            finding.last = n;
            finding.excerpt = vec![short(&msg, 240)];
            let is_secret = self
                .trivy_target
                .as_ref()
                .is_some_and(|(_, k)| k == "secrets");
            self.trivy_block = Some(TrivyBlock { finding, is_secret });
            return Classify::Matched;
        }
        if !line.starts_with(char::is_whitespace)
            && line.ends_with(')')
            && let Some(c) = TRIVY_TARGET.captures(line)
        {
            self.trivy_pending_target = Some((c[1].trim().to_owned(), c[2].to_owned(), stream));
            return Classify::Status((StatusKind::Lint, false, true));
        }
        // Detekt ruleset headers, indented console findings, and summary lines.
        if !line.starts_with(char::is_whitespace)
            && line.ends_with(" debt")
            && let Some(c) = DETEKT_RULESET.captures(line)
        {
            self.detekt_seen = true;
            self.detekt_ruleset = Some(c[1].to_owned());
            self.file_header = None;
            self.last_located = None;
            return Classify::Matched;
        }
        if line.starts_with(char::is_whitespace)
            && line.contains(" at ")
            && let Some(c) = DETEKT_FINDING.captures(line)
        {
            self.detekt_seen = true;
            let raw_rule = &c[1];
            let (rule, sev) = match self.detekt_ruleset.as_deref() {
                Some(rs) => {
                    let sev = if matches!(rs, "potential-bugs" | "exceptions" | "coroutines") {
                        Severity::Error
                    } else {
                        Severity::Warning
                    };
                    (format!("{rs}/{raw_rule}"), sev)
                }
                None => (raw_rule.to_owned(), Severity::Warning),
            };
            let detail = c[2]
                .trim()
                .strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
                .unwrap_or(c[2].trim());
            let finding = Finding::new(sev, Some(rule), detail, stream)
                .at(&self.root, &c[3], &c[4], c.get(5))
                .lines(n, trimmed);
            self.push(finding, false);
            return Classify::Matched;
        }
        if (self.detekt_seen || self.tool == Some(Tool::Detekt))
            && let Some(c) = DETEKT_OVERALL_DEBT.captures(trimmed)
        {
            if self.findings.is_empty() && &c[1] == "0min" {
                return Classify::Status((StatusKind::Lint, true, false));
            }
            self.outcome(trimmed, &[], stream, n);
            return Classify::Matched;
        }
        if self.detekt_seen && DETEKT_RULESET_COUNT.is_match(trimmed) {
            return Classify::Matched;
        }
        if DETEKT_FAILED.is_match(trimmed) {
            self.detekt_seen = true;
            self.outcome(trimmed, &[], stream, n);
            return Classify::Matched;
        }
        // Helm lint chart header, findings, and chart summary (must precede generic
        // Maven `[INFO]` / `[ERROR]` handling in `build_status` and `is_build_outcome`).
        if line.starts_with("==> Linting ")
            && let Some(c) = HELM_HEADER.captures(line)
        {
            self.helm_chart = Some(c[1].trim().to_owned());
            self.file_header = None;
            self.sqlfluff_file = None;
            self.last_located = None;
            return Classify::Status((StatusKind::Lint, false, true));
        }
        if (self.helm_chart.is_some() || self.tool == Some(Tool::HelmLint))
            && (line.starts_with("[ERROR] ")
                || line.starts_with("[WARNING] ")
                || line.starts_with("[INFO] "))
            && let Some(c) = HELM_FINDING.captures(line)
        {
            let finding = parse_helm_finding(
                &self.root,
                self.helm_chart.as_deref(),
                &c[1],
                &c[2],
                &c[3],
                line,
                n,
                stream,
            );
            self.push(finding, false);
            return Classify::Matched;
        }
        if trimmed.contains("chart(s) linted,")
            && let Some(c) = HELM_SUMMARY.captures(trimmed)
        {
            self.helm_chart = None;
            let failed: usize = c[2].parse().unwrap_or(1);
            if failed == 0 && self.findings.is_empty() {
                return Classify::Status((StatusKind::Lint, true, false));
            }
            self.outcome(trimmed, &[], stream, n);
            return Classify::Matched;
        }
        // `cargo deny check` outcome line (`advisories ok, bans FAILED, ...`).
        if (trimmed.starts_with("advisories ")
            || trimmed.starts_with("bans ")
            || trimmed.starts_with("licenses ")
            || trimmed.starts_with("sources "))
            && CARGO_DENY_OUTCOME.is_match(trimmed)
        {
            let all_ok = !trimmed.contains("FAILED") && !trimmed.contains("warnings");
            if all_ok && self.findings.is_empty() {
                return Classify::Status((StatusKind::Lint, true, false));
            }
            self.outcome(trimmed, &[], stream, n);
            return Classify::Matched;
        }
        // Bandit header / clean marker / footer metrics.
        if BANDIT_RUN_STARTED.is_match(line) || BANDIT_LOG_INFO.is_match(line) {
            self.bandit_seen = true;
            return Classify::Status((StatusKind::Lint, false, true));
        }
        if line == "Test results:" && (self.bandit_seen || self.tool == Some(Tool::Bandit)) {
            return Classify::Status((StatusKind::Lint, false, true));
        }
        if trimmed == "No issues identified."
            && line.starts_with(char::is_whitespace)
            && (self.bandit_seen || self.tool == Some(Tool::Bandit))
        {
            return Classify::Status((StatusKind::Lint, true, false));
        }
        if line == "Code scanned:" && (self.bandit_seen || self.tool == Some(Tool::Bandit)) {
            self.flush_bandit_severity();
            self.bandit_footer = BanditFooter::CodeScanned;
            self.bandit_scanned_line = Some((stream, n));
            return if self.findings.is_empty() {
                Classify::Status((StatusKind::Lint, false, true))
            } else {
                Classify::Matched
            };
        }
        if line == "Run metrics:" && (self.bandit_seen || self.tool == Some(Tool::Bandit)) {
            self.flush_bandit_severity();
            self.bandit_footer = BanditFooter::RunMetrics;
            return if self.findings.is_empty() {
                Classify::Status((StatusKind::Lint, false, true))
            } else {
                Classify::Matched
            };
        }
        if let Some(c) = BANDIT_FILES_SKIPPED.captures(line)
            && (self.bandit_seen || self.tool == Some(Tool::Bandit))
        {
            self.flush_bandit_severity();
            self.bandit_footer = BanditFooter::None;
            let skipped: usize = c[1].parse().unwrap_or(0);
            if skipped > 0 {
                self.outcome(trimmed, &[], stream, n);
                return Classify::Matched;
            }
            return if self.findings.is_empty() {
                Classify::Status((StatusKind::Lint, false, true))
            } else {
                Classify::Matched
            };
        }
        if self.bandit_footer != BanditFooter::None {
            if trimmed.is_empty() {
                if self.bandit_footer == BanditFooter::BySeverity {
                    self.flush_bandit_severity();
                }
                return Classify::Other;
            }
            match self.bandit_footer {
                BanditFooter::CodeScanned => {
                    if let Some(c) = BANDIT_LOC_COUNT.captures(line) {
                        if !self.findings.is_empty() {
                            let (s, ln) = self.bandit_scanned_line.unwrap_or((stream, n));
                            self.outcome(
                                &format!("Code scanned: Total lines of code: {}", &c[1]),
                                &[],
                                s,
                                ln,
                            );
                            return Classify::Matched;
                        }
                        return Classify::Status((StatusKind::Lint, false, true));
                    }
                    if BANDIT_SKIPPED_META.is_match(line) {
                        return if self.findings.is_empty() {
                            Classify::Status((StatusKind::Lint, false, true))
                        } else {
                            Classify::Matched
                        };
                    }
                    self.bandit_footer = BanditFooter::None;
                }
                BanditFooter::RunMetrics => {
                    if trimmed == "Total issues (by severity):" {
                        self.bandit_footer = BanditFooter::BySeverity;
                        self.bandit_sev_line = Some((stream, n));
                        self.bandit_sev_counts = [0; 4];
                        self.bandit_sev_seen = false;
                        return if self.findings.is_empty() {
                            Classify::Status((StatusKind::Lint, false, true))
                        } else {
                            Classify::Matched
                        };
                    }
                    if trimmed == "Total issues (by confidence):" {
                        self.bandit_footer = BanditFooter::ByConfidence;
                        return if self.findings.is_empty() {
                            Classify::Status((StatusKind::Lint, false, true))
                        } else {
                            Classify::Matched
                        };
                    }
                    self.bandit_footer = BanditFooter::None;
                }
                BanditFooter::BySeverity => {
                    if trimmed == "Total issues (by confidence):" {
                        self.flush_bandit_severity();
                        self.bandit_footer = BanditFooter::ByConfidence;
                        return if self.findings.is_empty() {
                            Classify::Status((StatusKind::Lint, false, true))
                        } else {
                            Classify::Matched
                        };
                    }
                    if let Some(c) = BANDIT_METRIC_ROW.captures(line) {
                        let count: usize = c[2].parse().unwrap_or(0);
                        let slot = match &c[1] {
                            "Undefined" => 0,
                            "Low" => 1,
                            "Medium" => 2,
                            _ => 3,
                        };
                        self.bandit_sev_counts[slot] = count;
                        self.bandit_sev_seen = true;
                        if !self.findings.is_empty() {
                            return Classify::Matched;
                        }
                        if count == 0 {
                            return Classify::Status((StatusKind::Lint, false, true));
                        }
                        return Classify::Other;
                    }
                    self.flush_bandit_severity();
                    self.bandit_footer = BanditFooter::None;
                }
                BanditFooter::ByConfidence => {
                    if let Some(c) = BANDIT_METRIC_ROW.captures(line) {
                        let count: usize = c[2].parse().unwrap_or(0);
                        if !self.findings.is_empty() {
                            return Classify::Matched;
                        }
                        if count == 0 {
                            return Classify::Status((StatusKind::Lint, false, true));
                        }
                        return Classify::Other;
                    }
                    self.bandit_footer = BanditFooter::None;
                }
                BanditFooter::None => {}
            }
        }
        // Semgrep summary count lines (`• Findings: K (...)` and `Ran N rules on M files: K findings.`).
        if let Some(c) = SEMGREP_RAN.captures(trimmed) {
            self.semgrep_file = None;
            let count: usize = c[1].parse().unwrap_or(1);
            if count == 0 && self.findings.is_empty() {
                return Classify::Status((StatusKind::Lint, true, false));
            }
            self.outcome(trimmed, &[], stream, n);
            return Classify::Matched;
        }
        if let Some(c) = SEMGREP_FINDINGS_COUNT.captures(line) {
            self.semgrep_file = None;
            let count: usize = c[1].parse().unwrap_or(1);
            if count == 0 && self.findings.is_empty() {
                return Classify::Status((StatusKind::Lint, true, false));
            }
            self.outcome(trimmed, &[], stream, n);
            return Classify::Matched;
        }
        if self.biome_summary_bar {
            if trimmed.is_empty() {
                return Classify::Matched;
            }
            self.biome_summary_bar = false;
            if BIOME_SUMMARY_MSG.is_match(line) && !self.findings.is_empty() {
                return Classify::Matched;
            }
        }
        if !line.starts_with(char::is_whitespace)
            && line.contains('━')
            && BIOME_SUMMARY_BAR.is_match(line)
        {
            self.biome_summary_bar = true;
            return if !self.findings.is_empty() {
                Classify::Matched
            } else {
                Classify::Other
            };
        }
        if self.rubocop_inspecting && RUBOCOP_PROGRESS.is_match(trimmed) {
            return Classify::Status((StatusKind::Lint, false, true));
        }
        if let Some(status) = build_status(line) {
            if line.starts_with("Inspecting ") && RUBOCOP_INSPECTING.is_match(line) {
                self.rubocop_inspecting = true;
            }
            self.file_header = None;
            self.rubocop_file = None;
            self.sqlfluff_file = None;
            self.last_located = None;
            if SEMGREP_BOX_BORDER.is_match(line) || SEMGREP_BOX_TITLE.is_match(line) {
                self.semgrep_file = None;
            }
            return Classify::Status(status);
        }
        let starts_ws = line.starts_with(char::is_whitespace);
        let first_byte = line.as_bytes().first().copied();
        if trimmed.starts_with("---") && PHPSTAN_BORDER.is_match(line) {
            self.last_located = None;
            if let Some((_, seen_sep)) = &mut self.phpstan_file {
                if *seen_sep {
                    self.phpstan_file = None;
                } else {
                    *seen_sep = true;
                }
                return Classify::Matched;
            }
            match self.phpstan_general {
                0 => {
                    self.phpstan_general = 1;
                }
                2 => {
                    self.phpstan_general = 3;
                    return Classify::Matched;
                }
                3 => {
                    self.phpstan_general = 0;
                    return Classify::Matched;
                }
                _ => {
                    self.phpstan_general = 1;
                }
            }
            return Classify::Other;
        }
        if starts_ws
            && trimmed.starts_with("Line")
            && let Some(c) = PHPSTAN_HEADER.captures(line)
        {
            let raw = c[1].trim();
            let file = raw.split(" (in context of ").next().unwrap_or(raw).trim();
            self.phpstan_file = Some((file.to_owned(), false));
            self.phpstan_general = 0;
            self.file_header = None;
            self.last_located = None;
            return Classify::Matched;
        }
        if self.phpstan_general == 1 && trimmed == "Error" && PHPSTAN_GENERAL_HEADER.is_match(line)
        {
            self.phpstan_general = 2;
            self.last_located = None;
            return Classify::Matched;
        }
        if self.phpstan_general == 3 {
            if !trimmed.is_empty() {
                self.unlocated_errors += 1;
                self.outcome(trimmed, &[], stream, n);
                return Classify::Matched;
            }
            self.phpstan_general = 0;
        } else if self.phpstan_general > 0 {
            self.phpstan_general = 0;
        }
        if let Some((file, _)) = &self.phpstan_file
            && starts_ws
            && let Some(c) = PHPSTAN_ROW.captures(line)
        {
            let row = if &c[1] == "-" { "0" } else { &c[1] };
            let (message, rule) = match TRAILING_BRACKET.captures(c[2].trim()) {
                Some(t) => (t[1].trim().to_owned(), Some(t[2].to_owned())),
                None => (c[2].trim().to_owned(), None),
            };
            let finding = Finding::new(Severity::Error, rule, &message, stream)
                .at(&self.root, file, row, None)
                .lines(n, trimmed);
            self.push(finding, true);
            return Classify::Matched;
        }
        if line.starts_with("== [")
            && let Some(c) = SQLFLUFF_HEADER.captures(line)
        {
            self.file_header = None;
            self.last_located = None;
            return match &c[2] {
                "FAIL" | "WARNING" => {
                    self.sqlfluff_file = Some(c[1].to_owned());
                    Classify::Matched
                }
                _ => {
                    self.sqlfluff_file = None;
                    Classify::Other
                }
            };
        }
        if let Some(file) = &self.sqlfluff_file
            && line.starts_with("L:")
            && let Some(c) = SQLFLUFF_ROW.captures(line)
        {
            let code = &c[3];
            let severity = if matches!(code, "PRS" | "TMP" | "LXR") {
                Severity::Error
            } else {
                Severity::Warning
            };
            let finding = Finding::new(severity, Some(code.to_owned()), &c[4], stream)
                .at(&self.root, file, &c[1], c.get(2))
                .lines(n, trimmed);
            self.push(finding, true);
            return Classify::Matched;
        }
        if (matches!(first_byte, Some(b'[' | b'|')) || line.starts_with('┃'))
            && let Some(c) = CREDO_ONELINE.captures(line)
        {
            let finding = Finding::new(Severity::Warning, None, &c[5], stream)
                .at(&self.root, &c[2], &c[3], c.get(4))
                .lines(n, trimmed);
            self.push(finding, false);
            return Classify::Matched;
        }
        if (matches!(first_byte, Some(b'[' | b'|')) || line.starts_with('┃'))
            && let Some(c) = CREDO_HEADER.captures(line)
        {
            self.last_located = None;
            self.credo_block =
                Some(Finding::new(Severity::Warning, None, &c[2], stream).lines(n, trimmed));
            return Classify::Matched;
        }
        if line.starts_with("# ") && GO_PACKAGE.is_match(line) {
            self.go_package = true;
            self.file_header = None;
            self.last_located = None;
            return Classify::Matched;
        }
        if line.starts_with(">> Issue:")
            && let Some(c) = BANDIT_ISSUE.captures(line)
        {
            self.bandit_seen = true;
            self.last_located = None;
            self.file_header = None;
            self.bandit_block = Some(BanditBlock {
                finding: Finding::new(Severity::Warning, Some(c[1].to_owned()), &c[2], stream)
                    .lines(n, line),
                tagged_severity: false,
            });
            return Classify::Matched;
        }
        if (line.starts_with("Error:")
            || line.starts_with("Warning:")
            || line.starts_with("Notice:"))
            && let Some(c) = TFLINT_HEADER.captures(line)
        {
            self.last_located = None;
            self.file_header = None;
            let sev = Severity::parse(&c[1]);
            let raw_msg = c[2].trim();
            let (msg, rule) = match TRAILING_PAREN.captures(raw_msg) {
                Some(t) => (t[1].trim().to_owned(), Some(t[2].to_owned())),
                None => (raw_msg.to_owned(), None),
            };
            self.tflint_block = Some(Finding::new(sev, rule, &msg, stream).lines(n, line));
            return Classify::Matched;
        }
        if (line.contains('❱') || (starts_ws && self.semgrep_file.is_some()))
            && let Some(c) = SEMGREP_ARROW_RULE.captures(line)
            && let Some(file) = self
                .semgrep_file
                .as_ref()
                .map(|(f, _)| f.as_str())
                .or(self.file_header.as_deref())
        {
            self.last_located = None;
            let severity = if c[1].starts_with("❯❯") {
                Severity::Error
            } else {
                Severity::Warning
            };
            self.semgrep_rule = Some(SemgrepRule {
                file: file.to_owned(),
                rule: c[2].to_owned(),
                severity,
                message: String::new(),
                header_line: n,
                stream,
                header_excerpt: vec![short(trimmed, 240)],
                saw_details: false,
                pushed_any: false,
                current: None,
                expect_new_snippet: true,
            });
            return Classify::Matched;
        }
        if starts_ws
            && let Some((file, file_indent)) = &self.semgrep_file
            && let Some(c) = SEMGREP_PLAIN_RULE.captures(line)
            && c[1].len() > *file_indent
        {
            self.last_located = None;
            self.semgrep_rule = Some(SemgrepRule {
                file: file.clone(),
                rule: c[2].to_owned(),
                severity: Severity::Warning,
                message: String::new(),
                header_line: n,
                stream,
                header_excerpt: vec![short(trimmed, 240)],
                saw_details: false,
                pushed_any: false,
                current: None,
                expect_new_snippet: true,
            });
            return Classify::Matched;
        }
        if (line.starts_with("error") || line.starts_with("warning"))
            && let Some(c) = RUST_HEADER.captures(line)
        {
            self.last_located = None;
            let rule = c.get(2).map(|m| m.as_str().to_owned());
            self.block =
                Some(Finding::new(Severity::parse(&c[1]), rule, &c[3], stream).lines(n, line));
            return Classify::Matched;
        }
        if line.starts_with("TS")
            && let Some(c) = DENO_CHECK_HEADER.captures(line)
        {
            self.last_located = None;
            self.block = Some(
                Finding::new(Severity::parse(&c[2]), Some(c[1].to_owned()), &c[3], stream)
                    .lines(n, line),
            );
            return Classify::Matched;
        }
        if first_byte.is_some_and(|b| b.is_ascii_uppercase())
            && let Some(c) = CODE_HEADER.captures(line)
        {
            self.last_located = None;
            let rule = Some(c[1].to_owned());
            self.block = Some(Finding::new(Severity::Warning, rule, &c[2], stream).lines(n, line));
            return Classify::Matched;
        }
        if trimmed.starts_with(['×', '✖', '!', '⚠', 'x'])
            && let Some(c) = OXLINT_HEADER.captures(line)
        {
            self.last_located = None;
            let severity = match &c[1] {
                "×" | "✖" | "x" => Severity::Error,
                _ => Severity::Warning,
            };
            self.block = Some(
                Finding::new(severity, Some(c[2].to_owned()), &c[3], stream).lines(n, trimmed),
            );
            return Classify::Matched;
        }
        if !starts_ws
            && line.contains('━')
            && let Some(c) = BIOME_HEADER.captures(line)
        {
            let file = &c[1];
            let has_loc = c.get(2).is_some();
            if has_loc || file.contains(['.', '/', '\\']) {
                self.last_located = None;
                let row = c.get(2).map_or("0", |m| m.as_str());
                let mut finding = Finding::new(Severity::Error, Some(c[4].to_owned()), "", stream)
                    .at(&self.root, file, row, c.get(3))
                    .lines(n, line);
                if c.get(5).is_some() {
                    finding.fixability = Fixability::Fixable;
                }
                self.block = Some(finding);
                return Classify::Matched;
            }
        }
        if line.starts_with("== ")
            && line.ends_with(" ==")
            && let Some(c) = RUBOCOP_SIMPLE_FILE.captures(line)
        {
            self.rubocop_file = Some(c[1].trim().to_owned());
            self.file_header = None;
            self.last_located = None;
            return Classify::Matched;
        }
        if let Some(file) = &self.rubocop_file
            && let Some(c) = RUBOCOP_SIMPLE_ROW.captures(line)
        {
            let (sev, prio) = rubocop_severity(&c[1]);
            let mut finding = Finding::new(sev, Some(c[4].to_owned()), &c[5], stream)
                .at(&self.root, file, &c[2], c.get(3))
                .lines(n, line);
            finding.priority = prio;
            self.push(finding, false);
            return Classify::Matched;
        }
        if !starts_ws
            && line.contains(':')
            && let Some(c) = RUBOCOP_LINE.captures(line)
        {
            let (sev, prio) = rubocop_severity(&c[4]);
            let mut finding = Finding::new(sev, Some(c[5].to_owned()), &c[6], stream)
                .at(&self.root, &c[1], &c[2], c.get(3))
                .lines(n, line);
            finding.priority = prio;
            self.push(finding, false);
            let idx = self.findings.len() - 1;
            self.rubocop_open = Some((idx, 1));
            self.last_located = Some((idx, stream));
            return Classify::Matched;
        }
        if (line.starts_with("[ERROR] ") || line.starts_with("[WARNING] "))
            && let Some(c) = MAVEN.captures(line)
        {
            let (rule, message) = match JAVAC_LINT.captures(c[5].trim()) {
                Some(j) => (Some(j[1].to_owned()), j.get(2).unwrap().as_str()),
                None => (None, c[5].trim()),
            };
            let finding = Finding::new(Severity::parse(&c[1]), rule, message, stream)
                .at(&self.root, &c[2], &c[3], c.get(4))
                .lines(n, line);
            self.push(finding, true);
            return Classify::Matched;
        }
        if (line.starts_with("e: ") || line.starts_with("w: "))
            && let Some(c) = KOTLIN.captures(line)
        {
            let finding = Finding::new(Severity::parse(&c[1]), None, &c[5], stream)
                .at(&self.root, &c[2], &c[3], c.get(4))
                .lines(n, line);
            self.push(finding, true);
            return Classify::Matched;
        }
        if !starts_ws
            && line.contains("): ")
            && let Some(c) = TSC.captures(line)
        {
            let finding =
                Finding::new(Severity::parse(&c[4]), Some(c[5].to_owned()), &c[6], stream)
                    .at(&self.root, &c[1], &c[2], c.get(3))
                    .lines(n, line);
            self.push(finding, true);
            self.open_is_tsc = true;
            return Classify::Matched;
        }
        if !starts_ws
            && line.contains(" - ")
            && line.contains(" TS")
            && let Some(c) = TSC_PRETTY.captures(line)
        {
            let finding =
                Finding::new(Severity::parse(&c[4]), Some(c[5].to_owned()), &c[6], stream)
                    .at(&self.root, &c[1], &c[2], c.get(3))
                    .lines(n, line);
            self.push(finding, true);
            self.open_is_tsc = true;
            self.tsc_pretty_open = Some((self.findings.len() - 1, stream, false));
            return Classify::Matched;
        }
        if line.contains("): ")
            && let Some(c) = MSBUILD.captures(line)
        {
            let finding =
                Finding::new(Severity::parse(&c[4]), Some(c[5].to_owned()), &c[6], stream)
                    .at(&self.root, &c[1], &c[2], c.get(3))
                    .lines(n, trimmed);
            self.push(finding, false);
            return Classify::Matched;
        }
        if first_byte == Some(b'[')
            && let Some(c) = CPPCHECK_BRACKET.captures(line)
        {
            let (message, rule) = match TRAILING_BRACKET.captures(c[5].trim()) {
                Some(t) => (t[1].trim().to_owned(), Some(t[2].to_owned())),
                None => (c[5].trim().to_owned(), None),
            };
            let finding = Finding::new(Severity::parse(&c[4]), rule, &message, stream)
                .at(&self.root, &c[1], &c[2], c.get(3))
                .lines(n, line);
            self.push(finding, true);
            return Classify::Matched;
        }
        if !starts_ws
            && line.contains("MD")
            && let Some(c) = MARKDOWNLINT.captures(line)
        {
            let severity = c
                .get(4)
                .map_or(Severity::Error, |m| Severity::parse(m.as_str()));
            let finding = Finding::new(severity, Some(c[5].to_owned()), &c[6], stream)
                .at(&self.root, &c[1], &c[2], c.get(3))
                .lines(n, line);
            self.push(finding, false);
            return Classify::Matched;
        }
        if !starts_ws
            && line.contains(':')
            && line.contains("line")
            && let Some(c) = STYLELINT_COMPACT.captures(line)
        {
            let rule = c.get(6).map(|m| m.as_str().to_owned());
            let finding = Finding::new(Severity::parse(&c[4]), rule, &c[5], stream)
                .at(&self.root, &c[1], &c[2], c.get(3))
                .lines(n, line);
            self.push(finding, false);
            return Classify::Matched;
        }
        if (line.contains(" • ") || line.contains(" - "))
            && let Some(finding) = parse_dart_analyze(line, &self.root, n, stream)
        {
            self.push(finding, false);
            return Classify::Matched;
        }
        if !starts_ws
            && line.contains(':')
            && let Some(c) = LOCATED.captures(line)
        {
            if let Some(mut finding) = located(&c[1], &c[4], stream, self.tool) {
                if self.go_package
                    && c[1].ends_with(".go")
                    && finding.rule.is_none()
                    && !SEVERITY.is_match(c[4].trim())
                {
                    finding.severity = Severity::Error;
                }
                let finding = finding
                    .at(&self.root, &c[1], &c[2], c.get(3))
                    .lines(n, line);
                self.push(finding, true);
                self.last_located = Some((self.findings.len() - 1, stream));
            } else if let Some((idx, prev_stream)) = self.last_located
                && prev_stream == stream
            {
                // Preserve follow-up `note:` lines via the preceding finding's archive
                // span `[stream:A-B]` without counting them as separate findings.
                self.findings[idx].last = n;
                self.note_open = Some(idx);
            }
            return Classify::Matched;
        }
        if !starts_ws
            && line.contains(':')
            && line.contains('.')
            && let Some(c) = PHPSTAN_RAW.captures(line)
        {
            let rest = c[3].trim();
            let looks_like_col = rest.chars().all(|ch| ch.is_ascii_digit())
                || rest.split_once(':').is_some_and(|(head, _)| {
                    !head.is_empty() && head.chars().all(|ch| ch.is_ascii_digit())
                });
            if !looks_like_col {
                let (severity, text) = if let Some(s) = SEVERITY.captures(rest) {
                    (Severity::parse(&s[1]), s.get(3).unwrap().as_str())
                } else {
                    (Severity::Error, rest)
                };
                let (message, rule) = match TRAILING_BRACKET.captures(text) {
                    Some(t) => (t.get(1).unwrap().as_str().trim(), Some(t[2].to_owned())),
                    None => (text, None),
                };
                let finding = Finding::new(severity, rule, message, stream)
                    .at(&self.root, &c[1], &c[2], None)
                    .lines(n, line);
                self.push(finding, false);
                return Classify::Matched;
            }
        }
        if !starts_ws
            && let Some((idx, prev_stream)) = self.last_located
            && prev_stream == stream
            && (line.starts_with("note: ") || MYPY_FILE_NOTE.is_match(line))
        {
            self.findings[idx].last = n;
            self.note_open = Some(idx);
            return Classify::Matched;
        }
        if line.contains(" - ")
            && let Some(c) = PYRIGHT.captures(line)
        {
            let (message, rule) = match PYRIGHT_RULE.captures(&c[5]) {
                Some(r) => (r[1].to_owned(), Some(r[2].to_owned())),
                None => (c[5].to_owned(), None),
            };
            let (sev, prio) = pyright_severity(&c[4]);
            let mut finding = Finding::new(sev, rule, &message, stream)
                .at(&self.root, &c[1], &c[2], c.get(3))
                .lines(n, trimmed);
            finding.priority = prio;
            self.push(finding, true);
            return Classify::Matched;
        }
        if !starts_ws
            && (line.contains(" DL") || line.contains(" SC"))
            && let Some(c) = HADOLINT.captures(line)
        {
            let (sev, prio) = hadolint_severity(&c[5]);
            let mut finding = Finding::new(sev, Some(c[4].to_owned()), &c[6], stream)
                .at(&self.root, &c[1], &c[2], c.get(3))
                .lines(n, line);
            finding.priority = prio;
            self.push(finding, false);
            return Classify::Matched;
        }
        if line.starts_with("In ")
            && line.ends_with(':')
            && let Some(c) = SHELLCHECK_FILE.captures(line)
        {
            self.last_located = None;
            self.shellcheck_line = Some((c[1].to_owned(), c[2].to_owned(), n, stream));
            return Classify::Matched;
        }
        if trimmed == "Did you mean:" || trimmed == "For more information:" {
            self.shellcheck_line = None;
        }
        if let Some((file, row, hdr_line, hdr_stream)) = &self.shellcheck_line
            && trimmed.starts_with('^')
            && let Some(c) = SHELLCHECK_ROW.captures(line)
        {
            let (sev, prio) = shellcheck_severity(&c[2]);
            let mut finding = Finding::new(sev, Some(c[1].to_owned()), &c[3], stream)
                .at(&self.root, file, row, None)
                .lines(n, trimmed);
            finding.priority = prio;
            if *hdr_stream == stream {
                finding.first = *hdr_line;
            }
            self.push(finding, false);
            return Classify::Matched;
        }
        if let Some(file) = &self.file_header
            && starts_ws
        {
            if let Some(c) = YAMLLINT_ROW.captures(line) {
                let finding =
                    Finding::new(Severity::parse(&c[3]), Some(c[5].to_owned()), &c[4], stream)
                        .at(&self.root, file, &c[1], c.get(2))
                        .lines(n, trimmed);
                self.push(finding, false);
                return Classify::Matched;
            }
            if let Some(c) = STYLELINT_ROW.captures(line) {
                let severity = match &c[3] {
                    "✖" | "×" => Severity::Error,
                    _ => Severity::Warning,
                };
                let rule = c.get(5).map(|m| m.as_str().to_owned());
                let finding = Finding::new(severity, rule, &c[4], stream)
                    .at(&self.root, file, &c[1], c.get(2))
                    .lines(n, trimmed);
                self.push(finding, false);
                return Classify::Matched;
            }
            if let Some(c) = ESLINT_ROW.captures(line) {
                let rule = c.get(5).map(|m| m.as_str().to_owned());
                let finding = Finding::new(Severity::parse(&c[3]), rule, &c[4], stream)
                    .at(&self.root, file, &c[1], c.get(2))
                    .lines(n, trimmed);
                self.push(finding, false);
                return Classify::Matched;
            }
        }
        // ESLint, stylelint and yamllint rows belong to the file named since the last blank or other line.
        if trimmed.is_empty() {
            self.file_header = None;
            self.rubocop_file = None;
            self.sqlfluff_file = None;
            self.last_located = None;
            return Classify::Other;
        }
        self.last_located = None;
        if !starts_ws {
            let trimmed_end = line.trim_end();
            if trimmed_end.contains('.') && ESLINT_FILE.is_match(trimmed_end) {
                self.file_header = Some(trimmed_end.to_owned());
                self.semgrep_file = Some((trimmed_end.to_owned(), 0));
                return Classify::Matched;
            }
            self.file_header = None;
            self.semgrep_file = None;
        } else if let Some(c) = SEMGREP_FILE.captures(line) {
            let candidate = &c[2];
            let plausible_file = candidate.contains(['/', '\\'])
                || candidate.bytes().filter(|&b| b == b'.').count() <= 2;
            if plausible_file {
                self.semgrep_file = Some((candidate.to_owned(), c[1].len()));
                return Classify::Other;
            }
        }
        let text = trimmed;
        if (text.contains(':')
            || text
                .as_bytes()
                .first()
                .is_some_and(|b| b.eq_ignore_ascii_case(&b'u')))
            && UNLOCATED_ERROR.is_match(text)
        {
            self.unlocated_errors += 1;
            self.outcome(text, &[], stream, n);
            return Classify::Matched;
        }
        if starts_with_ignore_ascii_case(text, "error")
            || starts_with_ignore_ascii_case(text, "fatal")
            || text.starts_with('✖')
            || text.strip_prefix('×').is_some_and(|rest| {
                rest.trim_start()
                    .as_bytes()
                    .first()
                    .is_some_and(u8::is_ascii_digit)
            })
            || TOTAL.is_match(text)
            || is_build_outcome(text)
        {
            self.outcome(text, &[], stream, n);
            return Classify::Matched;
        }
        // Hold a candidate Ansible-lint `rule[sub]: message` line until the next line
        // confirms it with `path:line`; return `Classify::Other` so unrecognized lines stay in `other`.
        if first_byte.is_some_and(|b| b.is_ascii_lowercase())
            && line.contains(':')
            && let Some(c) = ANSIBLE_BLOCK_HEADER.captures(line)
        {
            let rule = &c[1];
            let is_severity_word = matches!(
                rule,
                "error"
                    | "warning"
                    | "note"
                    | "info"
                    | "information"
                    | "hint"
                    | "help"
                    | "fatal"
                    | "style"
                    | "performance"
                    | "portability"
                    | "refactor"
                    | "convention"
            );
            if !is_severity_word {
                let raw_msg = c[2].trim();
                let (severity, message) = match raw_msg.strip_suffix(" (warning)") {
                    Some(msg) => (Severity::Warning, msg.trim()),
                    None => (Severity::Error, raw_msg),
                };
                self.ansible_pending = Some(AnsiblePending {
                    rule: rule.to_owned(),
                    message: message.to_owned(),
                    severity,
                    line_no: n,
                    stream,
                    raw: line.to_owned(),
                });
            }
        }
        Classify::Other
    }

    fn push(&mut self, finding: Finding, extends: bool) {
        self.findings.push(finding);
        self.open = extends.then(|| self.findings.len() - 1);
    }

    /// Keep a general outcome line, such as an error without a source location or a
    /// tool's total. `could not compile` lines collapse into one that names each
    /// failed package and target.
    fn outcome(&mut self, text: &str, detail: &[String], stream: Stream, n: usize) {
        let head = short(text, 240);
        let at = format!(" [{}:{n}]", stream.name());
        if let Some(c) = UNCOMPILED.captures(&head) {
            if self.uncompiled.is_empty() {
                self.uncompiled_line = format!("{head}{at}");
                self.uncompiled_at = at;
            }
            let target = c.get(2).map_or("", |m| m.as_str());
            match self.uncompiled.iter_mut().find(|(p, _)| p == &c[1]) {
                Some((_, targets)) if !targets.iter().any(|t| t == target) => {
                    targets.push(target.to_owned());
                }
                Some(_) => {}
                None => self
                    .uncompiled
                    .push((c[1].to_owned(), vec![target.to_owned()])),
            }
            return;
        }
        if self
            .outcomes
            .iter()
            .any(|(o, _)| o.strip_prefix(&head).is_some_and(|r| r.starts_with(" [")))
        {
            return;
        }
        if self.outcomes.len() >= SHOWN_OUTCOMES {
            self.hidden_outcomes += 1;
            return;
        }
        self.outcomes.push((format!("{head}{at}"), detail.to_vec()));
    }

    fn close_credo(&mut self) {
        let Some(block) = self.credo_block.take() else {
            return;
        };
        if !block.file.is_empty() {
            self.findings.push(block);
        }
    }

    fn close_tflint(&mut self) {
        let Some(block) = self.tflint_block.take() else {
            return;
        };
        if !block.file.is_empty() {
            self.findings.push(block);
        } else if block.severity == Severity::Error {
            self.outcome(&block.excerpt[0], &[], block.stream, block.first);
        } else if let Some(raw) = block.excerpt.first() {
            self.other[block.stream as usize].note(block.first, raw);
        }
    }

    fn close_bandit(&mut self) {
        let Some(block) = self.bandit_block.take() else {
            return;
        };
        if !block.finding.file.is_empty() {
            self.findings.push(block.finding);
        }
    }

    fn flush_bandit_severity(&mut self) {
        if !self.bandit_sev_seen {
            return;
        }
        self.bandit_sev_seen = false;
        if self.findings.is_empty() {
            return;
        }
        let [undef, low, med, high] = self.bandit_sev_counts;
        let mut text =
            format!("Total issues (by severity): High: {high}, Medium: {med}, Low: {low}");
        if undef > 0 {
            let _ = write!(text, ", Undefined: {undef}");
        }
        if let Some((stream, line_no)) = self.bandit_sev_line.take() {
            self.outcome(&text, &[], stream, line_no);
        }
    }

    fn close_semgrep(&mut self) {
        let Some(mut sg) = self.semgrep_rule.take() else {
            return;
        };
        if let Some(curr) = sg.current.take() {
            self.findings.push(curr);
        } else if !sg.pushed_any
            && let Some(raw) = sg.header_excerpt.first()
        {
            self.other[sg.stream as usize].note(sg.header_line, raw);
        }
    }

    fn observe_trivy_table_line(&mut self, line: &str, n: usize) -> Option<Classify> {
        let trimmed = line.trim();
        if is_trivy_table_bottom_border(trimmed) {
            self.close_trivy_table();
            return Some(Classify::Matched);
        }
        if is_trivy_table_mid_border(trimmed) {
            if let Some(tbl) = self.trivy_table.as_mut()
                && let Some(row) = tbl.row.take()
            {
                let file = tbl.file.clone();
                let stream = tbl.stream;
                self.push_trivy_row(row, &file, stream);
            }
            return Some(Classify::Matched);
        }
        let cells = split_trivy_table_row(trimmed)?;
        let tbl = self.trivy_table.as_mut()?;
        if tbl.cols.is_none() {
            let mut library = None;
            let mut vuln_id = None;
            let mut severity = None;
            let mut installed = None;
            let mut fixed = None;
            let mut title = None;
            for (idx, cell) in cells.iter().enumerate() {
                let lower = cell.trim().to_ascii_lowercase();
                if lower == "library" || lower == "package" {
                    library = Some(idx);
                } else if lower.starts_with("vulnerability") || lower == "id" {
                    vuln_id = Some(idx);
                } else if lower == "severity" {
                    severity = Some(idx);
                } else if lower.starts_with("installed") {
                    installed = Some(idx);
                } else if lower.starts_with("fixed") {
                    fixed = Some(idx);
                } else if lower == "title" {
                    title = Some(idx);
                }
            }
            if let (Some(library), Some(vuln_id), Some(severity)) = (library, vuln_id, severity) {
                tbl.cols = Some(TrivyColMap {
                    library,
                    vuln_id,
                    severity,
                    installed,
                    fixed,
                    title,
                });
                return Some(Classify::Matched);
            }
            return None;
        }
        let cols = tbl.cols.as_ref()?;
        let get = |idx: usize| cells.get(idx).copied().unwrap_or("").trim();
        let get_opt = |opt: Option<usize>| opt.map_or("", get);
        let id = get(cols.vuln_id);
        let lib = get(cols.library);
        let sev = get(cols.severity);
        let inst = get_opt(cols.installed);
        let fix = get_opt(cols.fixed);
        let raw_title = get_opt(cols.title);
        let title_part = if raw_title.starts_with("https://") || raw_title.starts_with("http://") {
            ""
        } else {
            raw_title
        };

        if !id.is_empty() {
            let prev = tbl.row.replace(TrivyRowBuf {
                library: lib.to_owned(),
                vuln_id: id.to_owned(),
                severity: sev.to_owned(),
                installed: inst.to_owned(),
                fixed: fix.to_owned(),
                title: title_part.to_owned(),
                first: n,
                last: n,
            });
            if let Some(prev_row) = prev {
                let file = tbl.file.clone();
                let stream = tbl.stream;
                self.push_trivy_row(prev_row, &file, stream);
            }
        } else if let Some(row) = tbl.row.as_mut() {
            row.last = n;
            append_wrapped(&mut row.library, lib, false);
            append_wrapped(&mut row.installed, inst, false);
            append_wrapped(&mut row.fixed, fix, true);
            append_wrapped(&mut row.title, title_part, true);
        }
        Some(Classify::Matched)
    }

    fn push_trivy_row(&mut self, row: TrivyRowBuf, target_file: &str, stream: Stream) {
        if row.vuln_id.is_empty() {
            return;
        }
        let sev_upper = row.severity.to_ascii_uppercase();
        let (sev, prio) = security_severity(&sev_upper);
        let sev_tag = if sev_upper.is_empty() {
            "UNKNOWN"
        } else {
            sev_upper.as_str()
        };
        let pkg_ver = match (
            row.library.is_empty(),
            row.installed.is_empty(),
            row.fixed.is_empty(),
        ) {
            (false, false, false) => {
                format!("{} {}->{}", row.library, row.installed, row.fixed)
            }
            (false, false, true) => format!("{} {} (no fix)", row.library, row.installed),
            (false, true, _) => row.library.clone(),
            _ => String::new(),
        };
        let msg = match (pkg_ver.is_empty(), row.title.is_empty()) {
            (false, false) => format!("[{sev_tag}] {pkg_ver}: {}", row.title),
            (false, true) => format!("[{sev_tag}] {pkg_ver}"),
            (true, false) => format!("[{sev_tag}] {}", row.title),
            (true, true) => format!("[{sev_tag}] {}", row.vuln_id),
        };
        let file = if target_file.is_empty() {
            row.library.clone()
        } else {
            position(&self.root, target_file, "0", None).0
        };
        let mut finding = Finding::new(sev, Some(row.vuln_id), &msg, stream);
        finding.priority = prio;
        finding.file = file;
        finding.resource = (!pkg_ver.is_empty()).then_some(pkg_ver);
        finding.first = row.first;
        finding.last = row.last;
        finding.excerpt = vec![short(&msg, 240)];
        self.findings.push(finding);
    }

    fn close_trivy_table(&mut self) {
        let Some(mut tbl) = self.trivy_table.take() else {
            return;
        };
        if let Some(row) = tbl.row.take() {
            self.push_trivy_row(row, &tbl.file, tbl.stream);
        }
    }

    fn close_trivy_block(&mut self) {
        let Some(mut tb) = self.trivy_block.take() else {
            return;
        };
        if tb.finding.file.is_empty()
            && let Some((target_file, _)) = &self.trivy_target
        {
            tb.finding.file = position(&self.root, target_file, "0", None).0;
        }
        if !tb.finding.file.is_empty() {
            self.findings.push(tb.finding);
        }
    }

    fn close_checkov(&mut self) {
        let Some(cb) = self.checkov_block.take() else {
            return;
        };
        if !cb.passed_or_skipped && (!cb.finding.file.is_empty() || cb.finding.resource.is_some()) {
            self.findings.push(cb.finding);
        }
    }

    fn close_gitleaks(&mut self) {
        let Some(gl) = self.gitleaks_block.take() else {
            return;
        };
        if let (Some(rule), Some(file)) = (gl.rule, gl.file) {
            let mut finding = Finding::new(
                Severity::Error,
                Some(rule),
                "secret leak detected",
                gl.stream,
            )
            .at(&self.root, &file, &gl.line.to_string(), None);
            finding.first = gl.first;
            finding.last = gl.last;
            // Deliberately keep excerpt empty so no raw secret line is ever echoed.
            self.findings.push(finding);
        }
    }

    fn close_all(&mut self) {
        self.close();
        self.close_tflint();
        self.close_bandit();
        self.close_semgrep();
        self.close_trivy_table();
        self.close_trivy_block();
        self.close_checkov();
        self.close_gitleaks();
        self.flush_bandit_severity();
    }

    fn close(&mut self) {
        self.close_credo();
        let Some(block) = self.block.take() else {
            return;
        };
        if !block.file.is_empty() {
            self.findings.push(block);
        } else if block.severity == Severity::Error {
            // An error without a source location, such as a failed build script or link
            // step, stays visible as a general outcome with its detail lines.
            if !UNCOMPILED.is_match(&block.excerpt[0])
                && !block.excerpt[0].starts_with("error: aborting due to")
                && block.excerpt[0] != "error: Type checking failed."
            {
                self.unlocated_errors += 1;
            }
            self.outcome(
                &block.excerpt[0],
                &block.excerpt[1..],
                block.stream,
                block.first,
            );
        }
    }

    /// Return the grouped report, fitted to `max_bytes`, and the comparison record,
    /// or `None` when no finding was recognized or the stream was too large to group.
    pub fn finish(
        mut self,
        label: &str,
        max_bytes: usize,
        previous: Option<(&str, &Summary)>,
    ) -> Option<(String, Summary)> {
        self.close_all();
        if self.overflow || self.findings.is_empty() {
            return None;
        }
        // Clippy and rustc name a lint only on its first occurrence. Learn the rule
        // for a normalized message and apply it to the remaining occurrences.
        let mut learned = BTreeMap::new();
        for finding in &self.findings {
            if let Some(rule) = &finding.rule {
                learned
                    .entry(normalize(&finding.message))
                    .or_insert_with(|| rule.clone());
            }
        }
        let mut streams = [false; 2];
        let mut safe_fixes = 0usize;
        let mut unsafe_fixes = 0usize;
        let mut plain_fixes = 0usize;
        let mut groups: BTreeMap<(Severity, String), Vec<Finding>> = BTreeMap::new();
        for finding in self.findings {
            streams[finding.stream as usize] = true;
            match finding.fixability {
                Fixability::Safe => safe_fixes += 1,
                Fixability::Unsafe => unsafe_fixes += 1,
                Fixability::Fixable => plain_fixes += 1,
                Fixability::None => {}
            }
            let normalized = normalize(&finding.message);
            let key = finding
                .rule
                .clone()
                .or_else(|| learned.get(&normalized).cloned())
                .or_else(|| rustc_lint(&finding).map(str::to_owned))
                .unwrap_or(normalized);
            groups
                .entry((finding.severity, key))
                .or_default()
                .push(finding);
        }
        let errors: usize = groups
            .iter()
            .filter(|((s, _), _)| *s == Severity::Error)
            .map(|(_, f)| f.len())
            .sum();
        let total: usize = groups.values().map(Vec::len).sum();
        let files = groups
            .values()
            .flatten()
            .map(|f| f.file.as_str())
            .collect::<BTreeSet<_>>()
            .len();
        let mut ordered: Vec<_> = groups.into_iter().collect();
        let group_priority = |fs: &[Finding]| fs.iter().map(|f| f.priority).min().unwrap_or(0);
        ordered.sort_by(|((a, ak), af), ((b, bk), bf)| {
            a.cmp(b)
                .then(group_priority(af).cmp(&group_priority(bf)))
                .then(bf.len().cmp(&af.len()))
                .then(ak.cmp(bk))
        });

        let mut summary = Summary {
            kind: "lint".into(),
            ..Summary::default()
        };
        let mut header = format!(
            "{label}: {total} finding(s), {errors} error(s), {} warning(s) · {} rule(s) · {} file(s)",
            total - errors,
            ordered.len(),
            files
        );
        let fixable = safe_fixes + unsafe_fixes + plain_fixes;
        if fixable > 0 {
            let _ = write!(header, " · {fixable} fixable");
            match (safe_fixes > 0, unsafe_fixes > 0) {
                (true, true) => {
                    let _ = write!(header, " ({safe_fixes} safe, {unsafe_fixes} unsafe)");
                }
                (true, false) => {
                    let _ = write!(header, " ({safe_fixes} safe)");
                }
                (false, true) => {
                    let _ = write!(header, " ({unsafe_fixes} unsafe)");
                }
                (false, false) => {}
            }
        }
        if self.unlocated_errors > 0 {
            header.push_str(&format!(
                " · {} error(s) without a location",
                self.unlocated_errors
            ));
        }
        header.push('\n');
        let mut sections = Vec::new();
        for ((severity, rule), findings) in &ordered {
            let first = &findings[0];
            let mut item = Item::new(rule, &first.message, first.first);
            item.digest = findings.len().to_string();
            item.last = first.last;
            summary.items.push(item);
            // The comparison record for each item: severity, rule, count and digests of
            // the reported messages per file and of the exact locations.
            let (messages, places) = fingerprints(findings);
            summary.outcomes.push(format!(
                "{} {rule} ×{} {messages}/{places}",
                severity.label(),
                findings.len()
            ));
            // Errors show the detail lines of their first occurrence that has any,
            // introduced by its original line when that is not the group's first.
            let mut detail = String::new();
            if *severity == Severity::Error
                && let Some(example) = findings.iter().find(|f| f.excerpt.len() > 1)
            {
                let skip = usize::from(std::ptr::eq(example, first));
                for line in example.excerpt.iter().skip(skip) {
                    detail.push_str(&format!("    {line}\n"));
                }
            }
            sections.push((
                format!(
                    "{} {rule} ×{}  {}\n",
                    severity.label(),
                    findings.len(),
                    first.message
                ),
                detail,
                format!("  {}\n", locations(findings)),
                findings.len(),
            ));
        }

        let mut tail = String::new();
        if let Some((id, old)) = previous.filter(|(_, s)| s.kind == "lint") {
            tail.push_str(&compare(id, old, &summary));
        }
        // Without a located error, an error without a location, such as a failed build
        // script, explains the failure, so the outcomes come right after the header.
        let mut lead = String::new();
        let outcomes = if errors == 0 && self.unlocated_errors > 0 {
            &mut lead
        } else {
            &mut tail
        };
        let mut detail_room = max_bytes / 2;
        for (head, detail) in &self.outcomes {
            outcomes.push_str(head);
            outcomes.push('\n');
            for line in detail {
                if line.len() + 5 > detail_room {
                    break;
                }
                detail_room -= line.len() + 5;
                outcomes.push_str(&format!("    {line}\n"));
            }
        }
        // One failed target keeps its original line. Several name each package with
        // its failed targets, such as `rt` (lib, lib test).
        match self.uncompiled.as_slice() {
            [] => {}
            [(_, targets)] if targets.len() == 1 => {
                tail.push_str(&self.uncompiled_line);
                tail.push('\n');
            }
            packages => {
                let names: Vec<_> = packages
                    .iter()
                    .take(SHOWN_PACKAGES)
                    .map(|(package, targets)| {
                        let named: Vec<_> = targets.iter().filter(|t| !t.is_empty()).collect();
                        let mut list = named
                            .iter()
                            .take(SHOWN_TARGETS)
                            .map(|t| t.as_str())
                            .collect::<Vec<_>>()
                            .join(", ");
                        if named.len() > SHOWN_TARGETS {
                            list.push_str(&format!(" +{} more", named.len() - SHOWN_TARGETS));
                        }
                        if list.is_empty() {
                            format!("`{package}`")
                        } else {
                            format!("`{package}` ({list})")
                        }
                    })
                    .collect();
                let more = match packages.len().saturating_sub(SHOWN_PACKAGES) {
                    0 => String::new(),
                    more => format!(" +{more} more"),
                };
                let count = match packages.len() {
                    1 => String::new(),
                    count => format!("{count} packages: "),
                };
                tail.push_str(&format!(
                    "error: could not compile {count}{}{more}{}\n",
                    names.join(", "),
                    self.uncompiled_at
                ));
            }
        }
        if self.hidden_outcomes > 0 {
            tail.push_str(&format!(
                "+{} more outcome line(s) in full log\n",
                self.hidden_outcomes
            ));
        }
        for stream in [Stream::Stdout, Stream::Stderr] {
            let other = &self.other[stream as usize];
            if streams[stream as usize] || other.count == 0 {
                continue;
            }
            let name = stream.name();
            tail.push_str(&format!(
                "{name}: {} other line(s) [{name}:{}-{}]\n  {}\n",
                other.count, other.first, other.last, other.head
            ));
            if other.count > 1 + other.tail.len() {
                tail.push_str("  …\n");
            }
            for line in &other.tail {
                tail.push_str(&format!("  {line}\n"));
            }
        }

        // Every group's rule line and locations come before any excerpt, so a long
        // report drops detail lines first and then whole groups with a count.
        let room = max_bytes.saturating_sub(header.len() + lead.len() + tail.len());
        let compact: usize = sections.iter().map(|(h, _, p, _)| h.len() + p.len()).sum();
        let (shown, mut spare) = if compact <= room {
            (sections.len(), room - compact)
        } else {
            let room = room.saturating_sub(64);
            let mut used = 0;
            let shown = sections
                .iter()
                .take_while(|(h, _, p, _)| {
                    used += h.len() + p.len();
                    used <= room
                })
                .count();
            let used: usize = sections[..shown]
                .iter()
                .map(|(h, _, p, _)| h.len() + p.len())
                .sum();
            (shown, room - used)
        };
        let mut report =
            String::with_capacity(header.len() + lead.len() + tail.len() + compact + 64);
        report.push_str(&header);
        report.push_str(&lead);
        for (head, detail, places, _) in &sections[..shown] {
            report.push_str(head);
            if detail.len() <= spare {
                report.push_str(detail);
                spare -= detail.len();
            }
            report.push_str(places);
        }
        if shown < sections.len() {
            let hidden = &sections[shown..];
            let _ = writeln!(
                report,
                "+{} more rule(s) with {} finding(s) in full log",
                hidden.len(),
                hidden.iter().map(|s| s.3).sum::<usize>()
            );
        }
        report.push_str(&tail);
        Some((report, summary))
    }
}

/// Counts and digests per severity and rule. Records written before severities were
/// stored have no keys, so both sides then compare by rule alone.
type Tally = BTreeMap<(String, String), (usize, String, String)>;

fn tally(summary: &Summary, keyed: bool) -> Tally {
    let mut tally = Tally::new();
    for (i, item) in summary.items.iter().enumerate() {
        let record = summary
            .outcomes
            .get(i)
            .filter(|_| keyed)
            .map_or("", String::as_str);
        let severity = record.split(' ').next().unwrap_or("");
        let (messages, places) = record
            .rsplit_once(' ')
            .and_then(|(_, digests)| digests.split_once('/'))
            .unwrap_or(("", ""));
        let entry = tally
            .entry((severity.to_owned(), item.name.clone()))
            .or_insert_with(|| (0, messages.to_owned(), places.to_owned()));
        entry.0 += item.digest.parse::<usize>().unwrap_or(0);
    }
    tally
}

fn compare(id: &str, old: &Summary, current: &Summary) -> String {
    let keyed = !old.items.is_empty() && old.outcomes.len() == old.items.len();
    let (before, now) = (tally(old, keyed), tally(current, keyed));
    let name = |(severity, rule): &(String, String)| {
        if severity.is_empty() {
            rule.clone()
        } else {
            format!("{severity} {rule}")
        }
    };
    let mut changes = Vec::new();
    let mut moved = false;
    for (key, (count, messages, places)) in &now {
        match before.get(key) {
            None => changes.push(format!("+ {} ×{count} (new)", name(key))),
            Some((old, ..)) if old != count => {
                changes.push(format!("~ {} ×{old} → ×{count}", name(key)))
            }
            Some((_, old, _)) if old != messages => {
                changes.push(format!("~ {} ×{count} with different findings", name(key)))
            }
            Some((_, _, old)) => moved |= old != places,
        }
    }
    for (key, (count, ..)) in &before {
        if !now.contains_key(key) {
            changes.push(format!("- {} ×{count} (no longer reported)", name(key)));
        }
    }
    if changes.is_empty() {
        return if !keyed {
            format!("Same rule counts as {id}.\n")
        } else if moved {
            format!("Same findings as {id}, some on other lines.\n")
        } else {
            format!("Same findings as {id}.\n")
        };
    }
    let mut out = format!("Compared with {id}:\n");
    let more = changes.len().saturating_sub(SHOWN_CHANGES);
    for change in changes.into_iter().take(SHOWN_CHANGES) {
        out.push_str(&change);
        out.push('\n');
    }
    if more > 0 {
        out.push_str(&format!("+{more} more change(s)\n"));
    }
    out
}

/// Short digests of the messages reported per file, which line shifts leave unchanged,
/// and of the exact locations.
fn fingerprints(findings: &[Finding]) -> (String, String) {
    let digest = |parts: BTreeSet<String>| {
        let mut hash = Sha256::new();
        for part in parts {
            hash.update(part.as_bytes());
            hash.update(b"\n");
        }
        format!("{:x}", hash.finalize())[..12].to_owned()
    };
    let messages = findings
        .iter()
        .map(|f| format!("{}\t{}", f.file, f.message))
        .collect();
    let places = findings.iter().map(Finding::place).collect();
    (digest(messages), digest(places))
}

fn attribute(line: &str) -> Option<String> {
    if SNIPPET.is_match(line) {
        return None;
    }
    let c = ATTRIBUTE.captures(line)?;
    if let Some(name) = c.get(1) {
        return Some(name.as_str().to_owned());
    }
    if let Some(name) = c.get(2) {
        return Some(name.as_str().replace('-', "_"));
    }
    Some(format!("clippy::{}", &c[3]))
}

fn located(file: &str, message: &str, stream: Stream, tool: Option<Tool>) -> Option<Finding> {
    let default_severity = match tool {
        Some(Tool::Phpstan) => Severity::Error,
        _ => Severity::Warning,
    };
    let (mut severity, mut text) = (default_severity, message.trim());
    let mut priority = 0u8;
    let mut explicit = None;
    let mut rule = None;
    if let Some(c) = SEVERITY.captures(text) {
        let level = c.get(1).unwrap().as_str().to_ascii_lowercase();
        severity = Severity::parse(&level);
        rule = c.get(2).map(|m| m.as_str().to_owned());
        text = c.get(3).unwrap().as_str();
        explicit = Some(level);
    } else if let Some(c) = BRACKET_SEVERITY.captures(text) {
        let level = c.get(1).unwrap().as_str().to_ascii_lowercase();
        severity = Severity::parse(&level);
        text = c.get(2).unwrap().as_str();
        explicit = Some(level);
    } else if let Some(c) = DASH_SEVERITY.captures(text) {
        let level = c.get(1).unwrap().as_str().to_ascii_lowercase();
        severity = Severity::parse(&level);
        text = c.get(2).unwrap().as_str();
        explicit = Some(level);
    }
    if rule.is_some() {
        // rustc's short format names the error code in the level: `error[E0308]:`.
    } else if let Some(c) = RUBOCOP.captures(text) {
        (severity, priority) = rubocop_severity(&c[1]);
        rule = Some(c[2].to_owned());
        text = c.get(3).unwrap().as_str();
    } else if let Some(c) = CREDO_FLYCHECK.captures(text) {
        severity = Severity::Warning;
        text = c.get(2).unwrap().as_str();
    } else if let Some(c) = LEADING_CODE.captures(text) {
        // pylint's `E0602:` and `F0001:` are errors. flake8's `E302` and Ruff's `F401`
        // have no colon and stay warnings.
        let code = &c[1];
        if !c[2].is_empty() && code.len() == 5 && (code.starts_with('E') || code.starts_with('F')) {
            severity = Severity::Error;
        }
        rule = Some(code.to_owned());
        text = c.get(3).unwrap().as_str();
    } else if explicit.is_none() {
        let is_yaml = file.ends_with(".yml") || file.ends_with(".yaml");
        let has_trailing_rule = TRAILING_BRACKET.is_match(text) || TRAILING_PAREN.is_match(text);
        let ansible = ANSIBLE_SUB_RULE.captures(text).or_else(|| {
            (!has_trailing_rule)
                .then(|| {
                    ANSIBLE_KEBAB_RULE.captures(text).or_else(|| {
                        (is_yaml || tool == Some(Tool::AnsibleLint))
                            .then(|| ANSIBLE_YAML_RULE.captures(text))
                            .flatten()
                    })
                })
                .flatten()
        });
        if let Some(c) = ansible {
            rule = Some(c[1].to_owned());
            let rest = c.get(2).unwrap().as_str().trim();
            if let Some(msg) = rest.strip_suffix(" (warning)") {
                severity = Severity::Warning;
                text = msg.trim();
            } else {
                severity = Severity::Error;
                text = rest;
            }
        }
    }
    // rustc's short format appends its help and notes to the message.
    if let Some(end) = text.find(": help: ").or_else(|| text.find(": note: "))
        && end > 0
    {
        text = &text[..end];
    }
    // It also appends the primary label, which can repeat the message:
    // `unreachable statement: unreachable statement`.
    if let Some(head) = text.get(..text.len().saturating_sub(2) / 2)
        && !head.is_empty()
        && text[head.len()..].strip_prefix(": ") == Some(head)
    {
        text = head;
    }
    if rule.is_none() {
        if let Some(c) = TRAILING_BRACKET.captures(text) {
            let raw_rule = &c[2];
            let cleaned = raw_rule
                .strip_suffix(",-warnings-as-errors")
                .unwrap_or(raw_rule);
            rule = Some(cleaned.to_owned());
            text = c.get(1).unwrap().as_str();
        } else if let Some(c) = TRAILING_PAREN.captures(text) {
            rule = Some(c[2].to_owned());
            text = c.get(1).unwrap().as_str();
        }
    }
    // mypy, clang-tidy, cppcheck and compilers print follow-up notes at the same
    // location. Count a note only when it names a ShellCheck rule (`SC\d+`),
    // so mypy notes ending in `(optional)` or `[int]` stay attached to their parent.
    if explicit.as_deref() == Some("note") {
        if !rule.as_deref().is_some_and(is_shellcheck_code) {
            return None;
        }
        if priority == 0 {
            priority = 1;
        }
    } else if priority == 0 {
        match explicit.as_deref() {
            Some("info" | "information") => priority = 1,
            Some("style") => priority = 2,
            _ => {}
        }
    }
    let mut finding = Finding::new(severity, rule, text, stream);
    finding.priority = priority;
    Some(finding)
}

fn is_shellcheck_code(code: &str) -> bool {
    code.len() >= 3 && code.starts_with("SC") && code[2..].bytes().all(|b| b.is_ascii_digit())
}

fn pyright_severity(level: &str) -> (Severity, u8) {
    if level.eq_ignore_ascii_case("error") {
        (Severity::Error, 0)
    } else if level.eq_ignore_ascii_case("warning") {
        (Severity::Warning, 0)
    } else {
        (Severity::Warning, 1)
    }
}

fn shellcheck_severity(level: &str) -> (Severity, u8) {
    if level.eq_ignore_ascii_case("error") {
        (Severity::Error, 0)
    } else if level.eq_ignore_ascii_case("warning") {
        (Severity::Warning, 0)
    } else if level.eq_ignore_ascii_case("info") || level.eq_ignore_ascii_case("note") {
        (Severity::Warning, 1)
    } else {
        (Severity::Warning, 2)
    }
}

fn rubocop_severity(code: &str) -> (Severity, u8) {
    match code {
        "F" => (Severity::Error, 0),
        "E" => (Severity::Error, 1),
        "W" => (Severity::Warning, 0),
        "R" => (Severity::Warning, 1),
        "C" => (Severity::Warning, 2),
        "I" => (Severity::Warning, 3),
        _ => (Severity::Warning, 2),
    }
}

fn hadolint_severity(level: &str) -> (Severity, u8) {
    if level.eq_ignore_ascii_case("error") {
        (Severity::Error, 0)
    } else if level.eq_ignore_ascii_case("warning") {
        (Severity::Warning, 0)
    } else if level.eq_ignore_ascii_case("info") {
        (Severity::Warning, 1)
    } else {
        (Severity::Warning, 2)
    }
}

/// Parse Dart and Flutter analyzer lines in both modern bullet (`•`) and
/// classic/Windows dash (`-`) formats, supporting both `message • loc • rule`
/// and `loc - message - rule` field orders.
fn parse_dart_analyze(line: &str, root: &str, n: usize, stream: Stream) -> Option<Finding> {
    let c = DART_ANALYZE_START.captures(line)?;
    let sep = if &c[2] == "•" { " • " } else { " - " };
    let rest = c[3].trim();
    let (mid, raw_rule) = rest.rsplit_once(sep)?;
    let rule = raw_rule.trim();
    if !DART_ANALYZE_RULE.is_match(rule) {
        return None;
    }
    let (loc, message) = if let Some((left, right)) = mid.split_once(sep)
        && let Some(loc) = DART_ANALYZE_LOC.captures(left.trim())
    {
        (loc, right.trim())
    } else if let Some((left, right)) = mid.rsplit_once(sep)
        && let Some(loc) = DART_ANALYZE_LOC.captures(right.trim())
    {
        (loc, left.trim())
    } else {
        return None;
    };
    if message.is_empty() {
        return None;
    }
    Some(
        Finding::new(
            Severity::parse(&c[1]),
            Some(rule.to_owned()),
            message,
            stream,
        )
        .at(root, &loc[1], &loc[2], loc.get(3))
        .lines(n, line.trim()),
    )
}

/// Parse a `helm lint` finding line (`[ERROR]`/`[WARNING]`/`[INFO] target: message`)
/// into a [`Finding`] grouped cleanly by severity/kind with chart-qualified file paths
/// and any embedded template/YAML line number extracted.
#[allow(clippy::too_many_arguments)]
fn parse_helm_finding(
    root: &str,
    chart: Option<&str>,
    level: &str,
    target: &str,
    message: &str,
    raw_line: &str,
    n: usize,
    stream: Stream,
) -> Finding {
    let severity = if level == "ERROR" {
        Severity::Error
    } else {
        Severity::Warning
    };
    let msg = message.trim();
    let mut rel_target = target.trim().to_owned();
    let mut line_str = "0".to_owned();
    let mut col_num: Option<usize> = None;

    if let Some(c) = HELM_PARSE_LINE.captures(msg) {
        line_str = c[2].to_owned();
    } else if let Some(c) = HELM_TEMPLATE_LINE.captures(msg) {
        if rel_target.ends_with('/') || rel_target.is_empty() {
            let tpl_path = &c[1];
            rel_target = tpl_path
                .split_once('/')
                .map_or_else(|| tpl_path.to_owned(), |(_, rest)| rest.to_owned());
        }
        line_str = c[2].to_owned();
        col_num = c.get(3).and_then(|m| m.as_str().parse().ok());
    } else if let Some(c) = HELM_YAML_LINE.captures(msg) {
        line_str = c[1].to_owned();
    }

    let qualified = match chart {
        Some(ch) => {
            let ch = ch.trim_start_matches("./").trim_end_matches('/');
            if ch.is_empty() || ch == "." || rel_target.starts_with(&format!("{ch}/")) {
                rel_target
            } else {
                format!("{ch}/{rel_target}")
            }
        }
        None => rel_target,
    };

    let rule = helm_rule_key(level, msg);
    let mut finding = Finding::new(severity, Some(rule), msg, stream)
        .at(root, &qualified, &line_str, None)
        .lines(n, raw_line.trim());
    finding.column = col_num;
    finding
}

fn helm_rule_key(level: &str, msg: &str) -> String {
    if level == "ERROR" {
        if msg.starts_with("parse error") {
            return "[ERROR] parse-error".into();
        }
        if msg.starts_with("template:") {
            return "[ERROR] template-error".into();
        }
        if msg.starts_with("unable to parse YAML") {
            return "[ERROR] yaml-error".into();
        }
    } else if level == "WARNING" {
        if msg.contains("does not conform to Kubernetes naming") {
            return "[WARNING] k8s-naming".into();
        }
        if msg.contains("is deprecated") {
            return "[WARNING] deprecated".into();
        }
    } else if level == "INFO" && msg == "icon is recommended" {
        return "[INFO] icon-recommended".into();
    }
    let normalized = normalize(msg);
    let slug = short(&normalized, 48);
    format!("[{level}] {slug}")
}

/// The rustc lint a Rust finding's wording implies. Other languages' compilers, such
/// as javac's `unreachable statement`, keep their message.
fn rustc_lint(finding: &Finding) -> Option<&'static str> {
    if !finding.file.ends_with(".rs") {
        return None;
    }
    justless_core::view_util::rustc_lint(&finding.message, false)
}

fn position(
    root: &str,
    file: &str,
    line: &str,
    column: Option<regex::Match>,
) -> (String, usize, Option<usize>) {
    let file = file.trim();
    let file = match file.strip_prefix("file://") {
        Some(rest)
            if rest.len() >= 3
                && rest.as_bytes()[0] == b'/'
                && rest.as_bytes()[1].is_ascii_alphabetic()
                && rest.as_bytes()[2] == b':' =>
        {
            &rest[1..]
        }
        Some(rest) => rest,
        None => file,
    };
    let file = file.strip_prefix(root).unwrap_or(file);
    let file = file.strip_prefix("./").unwrap_or(file).to_owned();
    let column = column.and_then(|c| c.as_str().parse().ok());
    (file, line.parse().unwrap_or(0), column)
}

fn normalize(message: &str) -> String {
    if message.contains(['`', '\'', '"']) {
        QUOTED.replace_all(message, "…").into_owned()
    } else {
        message.to_owned()
    }
}

fn security_severity(level: &str) -> (Severity, u8) {
    match level.to_ascii_uppercase().as_str() {
        "CRITICAL" => (Severity::Error, 0),
        "HIGH" => (Severity::Error, 1),
        "MEDIUM" => (Severity::Warning, 2),
        "LOW" => (Severity::Warning, 3),
        _ => (Severity::Warning, 4),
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

fn append_wrapped(dst: &mut String, part: &str, with_space: bool) {
    if part.is_empty() {
        return;
    }
    if !dst.is_empty() && with_space {
        dst.push(' ');
    }
    dst.push_str(part);
}

fn locations(findings: &[Finding]) -> String {
    // Order by file and numeric position and drop repeats so same-file runs collapse.
    let mut places: Vec<&Finding> = findings.iter().collect();
    places.sort_by(|a, b| {
        (&a.file, a.line, a.end_line, a.column, &a.resource).cmp(&(
            &b.file,
            b.line,
            b.end_line,
            b.column,
            &b.resource,
        ))
    });
    places.dedup_by(|a, b| {
        (&a.file, a.line, a.end_line, a.column, &a.resource)
            == (&b.file, b.line, b.end_line, b.column, &b.resource)
    });
    let distinct = places.len();
    let mut out = String::with_capacity(96);
    let mut previous_file = None;
    for finding in places.into_iter().take(SHOWN_LOCATIONS) {
        if !out.is_empty() {
            out.push_str(", ");
        }
        if let Some(res) = &finding.resource {
            let loc = match (finding.file.is_empty(), finding.line, finding.end_line) {
                (true, _, _) => String::new(),
                (false, 0, _) => finding.file.clone(),
                (false, line, Some(end)) if end > line => format!("{}:{line}-{end}", finding.file),
                (false, line, _) => format!("{}:{line}", finding.file),
            };
            if loc.is_empty() {
                out.push_str(res);
            } else {
                let _ = write!(out, "{res} ({loc})");
            }
            previous_file = None;
            continue;
        }
        if previous_file == Some(finding.file.as_str()) {
            match (finding.column, finding.end_line) {
                (Some(column), _) => {
                    let _ = write!(out, "{}:{column}", finding.line);
                }
                (None, Some(end)) if finding.line > 0 && end > finding.line => {
                    let _ = write!(out, "{}-{end}", finding.line);
                }
                (None, _) if finding.line > 0 => {
                    let _ = write!(out, "{}", finding.line);
                }
                (None, _) => {}
            }
        } else {
            match (finding.column, finding.end_line) {
                (Some(column), _) => {
                    let _ = write!(out, "{}:{}:{column}", finding.file, finding.line);
                }
                (None, Some(end)) if finding.line > 0 && end > finding.line => {
                    let _ = write!(out, "{}:{}-{end}", finding.file, finding.line);
                }
                (None, _) if finding.line > 0 => {
                    let _ = write!(out, "{}:{}", finding.file, finding.line);
                }
                (None, _) => {
                    out.push_str(&finding.file);
                }
            }
        }
        previous_file =
            (finding.line > 0 || finding.column.is_some()).then_some(finding.file.as_str());
    }
    if distinct > SHOWN_LOCATIONS {
        let _ = write!(out, " +{} more", distinct - SHOWN_LOCATIONS);
    }
    let first = &findings[0];
    let _ = write!(
        out,
        " [{}:{}-{}]",
        first.stream.name(),
        first.first,
        first.last
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn biome_oxlint_and_ty_check_group_findings_by_rule() {
        let biome_out = "\
src/app.ts:12:5 lint/style/useConst ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━

  × This let declares a variable that is only assigned once.

src/util.ts:4:3 lint/style/useConst ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━

  × This let declares a variable that is only assigned once.

src/api.ts:9:1 lint/suspicious/noExplicitAny ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━

  ! Unexpected any. Specify a different type.

Checked 12 files in 8ms.
Found 2 errors.
";
        let mut biome = Lint::new(Path::new("/repo"));
        for (i, line) in biome_out.split_inclusive('\n').enumerate() {
            biome.observe(line, i + 1, Stream::Stderr);
        }
        let (report, _) = biome.finish("biome check", 4096, None).unwrap();
        assert!(report.contains("lint/style/useConst ×2"), "{report}");
        assert!(
            report.contains("lint/suspicious/noExplicitAny ×1"),
            "{report}"
        );
        assert!(report.contains("src/app.ts:12:5"), "{report}");

        let oxlint_out = "\
  × eslint(no-unused-vars): Variable 'x' is declared but never used.
   ╭─[src/app.ts:10:7]
  × eslint(no-unused-vars): Variable 'y' is declared but never used.
   ╭─[src/app.ts:14:7]
  ! eslint(no-console): Unexpected console statement.
   ╭─[src/log.ts:3:1]
Found 1 warning and 2 errors.
";
        let mut oxlint = Lint::new(Path::new("/repo"));
        for (i, line) in oxlint_out.split_inclusive('\n').enumerate() {
            oxlint.observe(line, i + 1, Stream::Stdout);
        }
        let (report, _) = oxlint.finish("oxlint", 4096, None).unwrap();
        assert!(report.contains("eslint(no-unused-vars) ×2"), "{report}");
        assert!(report.contains("eslint(no-console) ×1"), "{report}");
        assert!(report.contains("src/app.ts:10:7"), "{report}");

        let ty_out = "\
error[invalid-assignment]: Object of type `str` is not assignable to `int`
 --> src/models.py:22:9
  |
22 | x: int = \"bad\"
  |          ^^^^^
Found 1 diagnostic
";
        let mut ty = Lint::new(Path::new("/repo"));
        for (i, line) in ty_out.split_inclusive('\n').enumerate() {
            ty.observe(line, i + 1, Stream::Stderr);
        }
        let (report, _) = ty.finish("ty check", 4096, None).unwrap();
        assert!(report.contains("invalid-assignment ×1"), "{report}");
        assert!(report.contains("src/models.py:22:9"), "{report}");
    }

    fn feed(out: &str, err: &str) -> Lint {
        let mut lint = Lint::new(Path::new("/repo"));
        for (i, line) in out.split_inclusive('\n').enumerate() {
            lint.observe(line, i + 1, Stream::Stdout);
        }
        for (i, line) in err.split_inclusive('\n').enumerate() {
            lint.observe(line, i + 1, Stream::Stderr);
        }
        lint
    }

    #[test]
    fn maven_kotlin_msbuild_gcc_and_go_build_diagnostics_group_cleanly() {
        // Maven errors (with indented elaboration), deprecation warnings, and outcomes.
        let mvn_out = "\
[INFO] --- compiler:3.11.0:compile (default-compile) @ demo ---
[INFO] Compiling 4 source files with javac
[ERROR] /repo/src/main/java/App.java:[14,23] cannot find symbol
  symbol:   variable foo
  location: class App
[ERROR] /repo/src/main/java/App.java:[28,11] cannot find symbol
  symbol:   variable bar
  location: class App
[WARNING] /repo/src/main/java/Util.java:[8,12] [deprecation] oldCall() in Legacy has been deprecated
[WARNING] /repo/src/main/java/Util.java:[19,5] [deprecation] otherCall() in Legacy has been deprecated
[INFO] 2 errors
[ERROR] Failed to execute goal org.apache.maven.plugins:maven-compiler-plugin:3.11.0:compile (default-compile) on project demo: Compilation failure
[ERROR] -> [Help 1]
[ERROR] To see the full stack trace of the errors, re-run Maven with the -e switch.
";
        let (report, _) = feed(mvn_out, "").finish("mvn compile", 4096, None).unwrap();
        assert!(
            report.contains(
                "mvn compile: 4 finding(s), 2 error(s), 2 warning(s) · 2 rule(s) · 2 file(s)"
            ),
            "{report}"
        );
        assert!(report.contains("error cannot find symbol ×2"), "{report}");
        assert!(report.contains("    symbol:   variable foo"), "{report}");
        assert!(
            report.contains("src/main/java/App.java:14:23, 28:11 [stdout:3-5]"),
            "{report}"
        );
        assert!(report.contains("warning deprecation ×2"), "{report}");
        assert!(
            report.contains("src/main/java/Util.java:8:12, 19:5 [stdout:9-9]"),
            "{report}"
        );
        assert!(
            report.contains("[ERROR] Failed to execute goal"),
            "{report}"
        );
        assert!(!report.contains("-> [Help 1]"), "{report}");

        // Kotlin / Gradle with file:// URIs and plain paths.
        let kotlin_err = "\
> Task :app:compileKotlin FAILED
e: file:///repo/src/main/kotlin/App.kt:12:5 Unresolved reference: foo
e: file:///repo/src/main/kotlin/App.kt:20:9 Unresolved reference: foo
w: /repo/src/main/kotlin/Util.kt:4:10 Parameter 'x' is never used
w: /repo/src/main/kotlin/Util.kt:8:10 Parameter 'y' is never used
FAILURE: Build failed with an exception.
";
        let (report, _) = feed("", kotlin_err)
            .finish("gradlew build", 4096, None)
            .unwrap();
        assert!(
            report.contains(
                "gradlew build: 4 finding(s), 2 error(s), 2 warning(s) · 2 rule(s) · 2 file(s)"
            ),
            "{report}"
        );
        assert!(
            report.contains("error Unresolved reference: foo ×2"),
            "{report}"
        );
        assert!(
            report.contains("src/main/kotlin/App.kt:12:5, 20:9 [stderr:2-2]"),
            "{report}"
        );
        assert!(
            report.contains("warning Parameter … is never used ×2"),
            "{report}"
        );
        assert!(
            report.contains("FAILURE: Build failed with an exception."),
            "{report}"
        );

        // MSBuild / dotnet (both flush and 2-space indented lines, plus unlocated error).
        let dotnet_out = "\
  Determining projects to restore...
  All projects are up-to-date for restore.
/repo/src/Program.cs(12,5): error CS0103: The name 'foo' does not exist in the current context [/repo/src/App.csproj]
  /repo/src/Program.cs(18,9): error CS0103: The name 'bar' does not exist in the current context [/repo/src/App.csproj]
  src/Helper.cs(4,1): warning CS0168: The variable 'x' is declared but never used [/repo/src/App.csproj]
  src/Helper.cs(9,1): warning CS0168: The variable 'y' is declared but never used [/repo/src/App.csproj]
CSC : error CS5001: Program does not contain a static 'Main' method suitable for an entry point
Build FAILED.
";
        let (report, _) = feed(dotnet_out, "")
            .finish("dotnet build", 4096, None)
            .unwrap();
        assert!(
            report.contains("dotnet build: 4 finding(s), 2 error(s), 2 warning(s) · 2 rule(s) · 2 file(s) · 1 error(s) without a location"),
            "{report}"
        );
        assert!(report.contains("error CS0103 ×2"), "{report}");
        assert!(
            report.contains("src/Program.cs:12:5, 18:9 [stdout:3-3]"),
            "{report}"
        );
        assert!(report.contains("warning CS0168 ×2"), "{report}");
        assert!(
            report.contains("src/Helper.cs:4:1, 9:1 [stdout:5-5]"),
            "{report}"
        );
        assert!(report.contains("CSC : error CS5001:"), "{report}");
        assert!(report.contains("Build FAILED."), "{report}");

        // gcc/clang warnings + unlocated linker failure hoisted above warnings.
        let gcc_err = "\
src/main.c: In function 'main':
src/main.c:12:9: warning: unused variable 'a' [-Wunused-variable]
   12 |     int a = 1;
      |         ^
src/main.c:15:9: warning: unused variable 'b' [-Wunused-variable]
src/main.c:20:5: note: in expansion of macro 'FOO'
/usr/bin/ld: main.o: undefined reference to 'missing_symbol'
collect2: error: ld returned 1 exit status
make: *** [Makefile:12: app] Error 1
";
        let (report, _) = feed("", gcc_err).finish("make", 4096, None).unwrap();
        assert!(
            report.contains(
                "make: 2 finding(s), 0 error(s), 2 warning(s) · 1 rule(s) · 1 file(s) · 2 error(s) without a location\n"
            ),
            "{report}"
        );
        // Unlocated linker errors come right after the header when there are 0 located errors.
        let ld_pos = report
            .find("/usr/bin/ld: main.o: undefined reference")
            .unwrap();
        let warn_pos = report.find("warning -Wunused-variable ×2").unwrap();
        assert!(ld_pos < warn_pos, "{report}");
        assert!(
            report.contains("collect2: error: ld returned 1 exit status"),
            "{report}"
        );
        assert!(
            report.contains("make: *** [Makefile:12: app] Error 1"),
            "{report}"
        );

        // gcc `-Werror=...` extracts the full bracketed rule name.
        let werror = "src/net.c:8:5: error: unused variable 'x' [-Werror=unused-variable]\n\
                      src/net.c:9:5: error: unused variable 'y' [-Werror=unused-variable]\n";
        let (report, _) = feed("", werror).finish("make", 4096, None).unwrap();
        assert!(
            report.contains("error -Werror=unused-variable ×2"),
            "{report}"
        );

        // Go build with `# pkg/path` headers, error severity, and indented detail lines.
        let go_err = "\
# example.com/app/internal/auth
internal/auth/token.go:14:9: imported and not used: \"fmt\"
internal/auth/token.go:15:9: imported and not used: \"os\"
internal/auth/token.go:22:15: cannot use x (variable of type int) as string value in assignment
\thave (int)
\twant (string)
# example.com/app/cmd/server
cmd/server/main.go:8:2: undefined: secretKey
";
        let (report, _) = feed("", go_err).finish("go build", 4096, None).unwrap();
        assert!(
            report.contains(
                "go build: 4 finding(s), 4 error(s), 0 warning(s) · 3 rule(s) · 2 file(s)"
            ),
            "{report}"
        );
        assert!(
            report.contains("error imported and not used: … ×2"),
            "{report}"
        );
        assert!(
            report.contains("internal/auth/token.go:14:9, 15:9 [stderr:2-2]"),
            "{report}"
        );
        assert!(report.contains("    \thave (int)"), "{report}");
        assert!(
            report.contains("cmd/server/main.go:8:2 [stderr:8-8]"),
            "{report}"
        );
    }

    #[test]
    fn clean_build_summaries_cover_each_ecosystem_and_abort_on_unrecognized_lines() {
        // Cargo preserves exact `cargo status line(s)` wording.
        let cargo = feed(
            "",
            "   Compiling demo v0.1.0 (/repo)\n    Finished `dev` profile in 0.42s\n",
        );
        assert_eq!(
            cargo.clean("cargo build").as_deref(),
            Some(
                "cargo build: 0 findings · 2 cargo status line(s) [stderr:1-2] · Finished `dev` profile in 0.42s\n"
            )
        );

        let cases: [(&str, &str, &str, &str); 8] = [
            (
                "cmake",
                "-- Configuring done (0.2s)\n\
                 -- Generating done (0.1s)\n\
                 -- Build files have been written to: /repo/build\n\
                 [ 50%] Building CXX object CMakeFiles/app.dir/src/main.cpp.o\n\
                 [100%] Linking CXX executable app\n\
                 [100%] Built target app\n",
                "",
                "cmake: 0 findings · 6 build status line(s) [stdout:1-6] · [100%] Built target app\n",
            ),
            (
                "ninja",
                "[1/3] Building C object src/error_handler.c.o\n\
                 [2/3] Building C object src/main.c.o\n\
                 [3/3] Linking C executable app\n",
                "",
                "ninja: 0 findings · 3 build status line(s) [stdout:1-3]\n",
            ),
            (
                "make",
                "make[1]: Entering directory '/repo/sub'\n\
                 make[1]: Nothing to be done for 'all'.\n\
                 make[1]: Leaving directory '/repo/sub'\n",
                "",
                "make: 0 findings · 3 build status line(s) [stdout:1-3] · make[1]: Nothing to be done for 'all'.\n",
            ),
            (
                "gradlew build",
                "> Task :compileJava UP-TO-DATE\n\
                 > Task :processResources NO-SOURCE\n\
                 > Task :classes FROM-CACHE\n\
                 \n\
                 BUILD SUCCESSFUL in 1s\n\
                 3 actionable tasks: 3 up-to-date\n",
                "",
                "gradlew build: 0 findings · 5 build status line(s) [stdout:1-6] · BUILD SUCCESSFUL in 1s\n",
            ),
            (
                "mvn compile",
                "[INFO] Scanning for projects...\n\
                 [INFO]\n\
                 [INFO] Building demo 1.0.0\n\
                 [INFO] Nothing to compile - all classes are up to date\n\
                 [INFO] BUILD SUCCESS\n",
                "",
                "mvn compile: 0 findings · 5 build status line(s) [stdout:1-5] · [INFO] BUILD SUCCESS\n",
            ),
            (
                "dotnet build",
                concat!(
                    "  Determining projects to restore...\n",
                    "  Restored /repo/App.csproj (in 120 ms).\n",
                    "  App -> /repo/bin/Debug/net8.0/App.dll\n",
                    "\n",
                    "Build succeeded.\n",
                    "    0 Warning(s)\n",
                    "    0 Error(s)\n",
                    "\n",
                    "Time Elapsed 00:00:01.42\n",
                ),
                "",
                "dotnet build: 0 findings · 7 build status line(s) [stdout:1-9] · Build succeeded.\n",
            ),
            (
                "swift build",
                "Building for debugging...\n\
                 [1/3] Compiling MyLib Helper.swift\n\
                 [2/3] Compiling MyApp main.swift\n\
                 [3/3] Linking MyApp\n\
                 Build complete! (1.42s)\n",
                "",
                "swift build: 0 findings · 5 build status line(s) [stdout:1-5] · Build complete! (1.42s)\n",
            ),
            (
                "go build",
                "",
                "go: downloading github.com/pkg/errors v0.9.1\n\
                 go: downloading golang.org/x/sys v0.20.0\n",
                "go build: 0 findings · 2 build status line(s) [stderr:1-2]\n",
            ),
        ];
        for (label, out, err, expected) in cases {
            assert_eq!(
                feed(out, err).clean(label).as_deref(),
                Some(expected),
                "{label}"
            );
        }

        // Any unrecognized line, warning, test summary, or failed task MUST abort `clean()`.
        for (label, out, err) in [
            (
                "cmake",
                "[ 50%] Building CXX object a.o\ncustom notice\n",
                "",
            ),
            ("ninja", "[1/2] Compiling a.c\n[2/2] FAILED: a.o\n", ""),
            ("gradlew", "> Task :compileJava FAILED\n", ""),
            (
                "mvn",
                "[INFO] Building demo\n[WARNING] deprecated plugin\n[INFO] BUILD SUCCESS\n",
                "",
            ),
            (
                "mvn",
                "[INFO] Tests run: 5, Failures: 0, Errors: 0\n[INFO] BUILD SUCCESS\n",
                "",
            ),
            (
                "dotnet",
                "Build succeeded.\n    1 Warning(s)\n    0 Error(s)\n",
                "",
            ),
            ("go", "", "# example.com/app\ngo: downloading foo v1.0.0\n"),
            ("empty", "", ""),
        ] {
            assert_eq!(feed(out, err).clean(label), None, "{label}: {out}{err}");
        }
    }

    #[test]
    fn tool_dispatch_names_round_trip() {
        assert_eq!(Tool::ALL.len(), 23);
        let expected = [
            ("phpstan", Tool::Phpstan),
            ("clang-tidy", Tool::ClangTidy),
            ("cppcheck", Tool::Cppcheck),
            ("yamllint", Tool::Yamllint),
            ("markdownlint", Tool::Markdownlint),
            ("sqlfluff", Tool::Sqlfluff),
            ("ktlint", Tool::Ktlint),
            ("stylelint", Tool::Stylelint),
            ("deno", Tool::Deno),
            ("ansible-lint", Tool::AnsibleLint),
            ("actionlint", Tool::Actionlint),
            ("credo", Tool::Credo),
            ("dart-analyze", Tool::DartAnalyze),
            ("tflint", Tool::Tflint),
            ("bandit", Tool::Bandit),
            ("semgrep", Tool::Semgrep),
            ("helm-lint", Tool::HelmLint),
            ("cargo-deny", Tool::CargoDeny),
            ("oxlint", Tool::Oxlint),
            ("trivy", Tool::Trivy),
            ("checkov", Tool::Checkov),
            ("detekt", Tool::Detekt),
            ("gitleaks", Tool::Gitleaks),
        ];
        for (name, tool) in expected {
            assert_eq!(Tool::from_name(name), Some(tool), "{name}");
            assert_eq!(tool.name(), name);
        }
        assert_eq!(
            Tool::from_name("markdownlint-cli2"),
            Some(Tool::Markdownlint)
        );
        assert_eq!(Tool::from_name("mix credo"), Some(Tool::Credo));
        assert_eq!(Tool::from_name("dart analyze"), Some(Tool::DartAnalyze));
        assert_eq!(Tool::from_name("flutter analyze"), Some(Tool::DartAnalyze));
        assert_eq!(Tool::from_name("helm lint"), Some(Tool::HelmLint));
        assert_eq!(Tool::from_name("cargo deny"), Some(Tool::CargoDeny));
        assert_eq!(Tool::from_name("cargo deny check"), Some(Tool::CargoDeny));
        assert_eq!(Tool::from_name("trivy fs"), Some(Tool::Trivy));
        assert_eq!(Tool::from_name("trivy config"), Some(Tool::Trivy));
        assert_eq!(Tool::from_name("trivy repo"), Some(Tool::Trivy));
        assert_eq!(Tool::from_name("gitleaks detect"), Some(Tool::Gitleaks));
        assert_eq!(Tool::from_name("gitleaks protect"), Some(Tool::Gitleaks));
        assert_eq!(Tool::from_name("unknown-tool"), None);

        // Positive & negative `known_tool_for_words` gating for Wave-27 scanners/linters.
        assert_eq!(
            known_tool_for_words(&["trivy", "fs", "."]),
            Some(Tool::Trivy)
        );
        assert_eq!(
            known_tool_for_words(&["trivy", "config", "./infra"]),
            Some(Tool::Trivy)
        );
        assert_eq!(
            known_tool_for_words(&["trivy", "repo", "https://github.com/org/repo"]),
            Some(Tool::Trivy)
        );
        assert_eq!(
            known_tool_for_words(&["trivy", "fs", "-f", "json", "."]),
            None
        );
        assert_eq!(
            known_tool_for_words(&["trivy", "fs", "--format=sarif", "."]),
            None
        );
        assert_eq!(
            known_tool_for_words(&["checkov", "-d", "."]),
            Some(Tool::Checkov)
        );
        assert_eq!(
            known_tool_for_words(&["checkov", "-f", "main.tf"]),
            Some(Tool::Checkov)
        );
        assert_eq!(
            known_tool_for_words(&["checkov", "-d", ".", "-o", "json"]),
            None
        );
        assert_eq!(
            known_tool_for_words(&["checkov", "-d", ".", "--output=sarif"]),
            None
        );
        assert_eq!(
            known_tool_for_words(&["detekt", "--input", "src/"]),
            Some(Tool::Detekt)
        );
        assert_eq!(
            known_tool_for_words(&["detekt", "--report", "sarif:out.sarif"]),
            None
        );
        assert_eq!(
            known_tool_for_words(&["gitleaks", "detect", "-v"]),
            Some(Tool::Gitleaks)
        );
        assert_eq!(
            known_tool_for_words(&["gitleaks", "protect", "--staged"]),
            Some(Tool::Gitleaks)
        );
        assert_eq!(
            known_tool_for_words(&["gitleaks", "detect", "-f", "json"]),
            None
        );
        assert_eq!(
            known_tool_for_words(&["gitleaks", "detect", "--report-format=sarif"]),
            None
        );

        let mut lint = Lint::for_tool(Path::new("/repo"), Tool::Phpstan);
        lint.observe(
            "src/Foo.php:42: Method App\\Foo::bar() should return int. [return.type]\n",
            1,
            Stream::Stdout,
        );
        let (report, _) = lint.finish("phpstan", 4096, None).unwrap();
        assert!(report.contains("error return.type ×1"), "{report}");
    }

    #[test]
    fn phpstan_table_and_raw_diagnostics_group_by_identifier() {
        let table_out = "\
Note: Using configuration file /repo/phpstan.neon.
 12/12 [▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓] 100%

 ------ --------------------------------------------------------------------- 
  Line   src/Foo.php                                                          
 ------ --------------------------------------------------------------------- 
  42     Method App\\Foo::bar() should return int but returns string.          
         🪪  return.type                                                       
  57     Method App\\Foo::baz() should return int but returns string.          
         🪪  return.type                                                       
  71     Variable $baz might not be defined.                                  
         💡 Consider initializing it before use.                              
         🪪  variable.undefined                                                
 ------ --------------------------------------------------------------------- 

 ------ --------------------------------------------------------------------- 
  Line   src/Bar.php (in context of class App\\ConcreteBar)                    
 ------ --------------------------------------------------------------------- 
  10     Method App\\Bar::qux() should return int                              
         but returns string.                                                  
         🪪  return.type                                                       
  24     Call to an undefined method App\\Bar::missing().                      
         🪪  method.notFound                                                   
 ------ --------------------------------------------------------------------- 

 ------ --------------------------------------------------------------------- 
  Error                                                                       
 ------ --------------------------------------------------------------------- 
  Ignored error pattern #^Foo$# was not matched in reported errors.           
 ------ --------------------------------------------------------------------- 

 [ERROR] Found 6 errors                                                       
";
        let (report, _) = feed(table_out, "")
            .finish("phpstan analyse", 4096, None)
            .unwrap();
        assert!(
            report.len() < table_out.len(),
            "expected byte reduction: {} >= {}",
            report.len(),
            table_out.len()
        );
        assert!(
            report.contains(
                "phpstan analyse: 5 finding(s), 5 error(s), 0 warning(s) · 3 rule(s) · 2 file(s) · 1 error(s) without a location"
            ),
            "{report}"
        );
        assert!(report.contains("error return.type ×3"), "{report}");
        assert!(
            report.contains("src/Bar.php:10, src/Foo.php:42, 57 [stdout:7-8]"),
            "{report}"
        );
        assert!(report.contains("error variable.undefined ×1"), "{report}");
        assert!(
            report.contains("💡 Consider initializing it before use."),
            "{report}"
        );
        assert!(report.contains("src/Foo.php:71 [stdout:11-13]"), "{report}");
        assert!(report.contains("error method.notFound ×1"), "{report}");
        assert!(
            report.contains("Ignored error pattern #^Foo$# was not matched"),
            "{report}"
        );
        assert!(
            report.contains("[ERROR] Found 6 errors [stdout:32]"),
            "{report}"
        );

        let raw_out = "\
/repo/src/Foo.php:42:Method App\\Foo::bar() should return int but returns string. [return.type]
/repo/src/Foo.php:57:Method App\\Foo::baz() should return int but returns string. [return.type]
/repo/src/Bar.php:10:Method App\\Bar::qux() should return int but returns string. [return.type]
/repo/src/Bar.php:24:Variable $baz might not be defined. [variable.undefined]
/repo/src/Baz.php:8:Variable $qux might not be defined. [variable.undefined]
";
        let (report, _) = feed(raw_out, "")
            .finish("phpstan analyse", 4096, None)
            .unwrap();
        assert!(
            report.len() < raw_out.len(),
            "expected raw byte reduction: {} >= {}",
            report.len(),
            raw_out.len()
        );
        assert!(
            report.contains(
                "phpstan analyse: 5 finding(s), 5 error(s), 0 warning(s) · 2 rule(s) · 3 file(s)"
            ),
            "{report}"
        );
        assert!(report.contains("error return.type ×3"), "{report}");
        assert!(
            report.contains("src/Bar.php:10, src/Foo.php:42, 57 [stdout:1-1]"),
            "{report}"
        );
        assert!(report.contains("error variable.undefined ×2"), "{report}");
        assert!(
            report.contains("src/Bar.php:24, src/Baz.php:8 [stdout:4-4]"),
            "{report}"
        );
    }

    #[test]
    fn clang_tidy_groups_by_check_and_preserves_notes_via_span_only() {
        let out = "\
/repo/src/math.cpp:42:10: warning: 42 is a magic number; consider replacing it with a named constant [readability-magic-numbers]
   42 |   return x * 42;
      |              ^
/repo/src/math.cpp:58:14: warning: 100 is a magic number; consider replacing it with a named constant [readability-magic-numbers]
   58 |   return y + 100;
      |              ^
/repo/src/math.cpp:72:14: warning: 256 is a magic number; consider replacing it with a named constant [readability-magic-numbers]
   72 |   return z + 256;
      |              ^
/repo/src/net.cpp:25:12: error: narrowing conversion from 'double' to 'int' [bugprone-narrowing-conversions,-warnings-as-errors]
   25 |   int n = d;
      |           ^
/repo/src/net.cpp:10:3: note: 'n' declared here
   10 |   int n;
      |   ^
/repo/src/net.cpp:31:12: error: narrowing conversion from 'float' to 'int' [bugprone-narrowing-conversions,-warnings-as-errors]
   31 |   int m = f;
      |           ^
/repo/src/net.cpp:44:5: warning: use auto when initializing with a cast [modernize-use-auto]
   44 |   int* p = static_cast<int*>(buf);
      |   ^~~~
";
        let err = "\
5 warnings and 2 errors generated.
Suppressed 2 warnings (2 in non-user code).
";
        let (report, _) = feed(out, err).finish("clang-tidy", 4096, None).unwrap();
        assert!(
            report.len() < out.len() + err.len(),
            "expected byte reduction: {} >= {}",
            report.len(),
            out.len() + err.len()
        );
        assert!(
            report.contains(
                "clang-tidy: 6 finding(s), 2 error(s), 4 warning(s) · 3 rule(s) · 2 file(s)"
            ),
            "{report}"
        );
        assert!(
            report.contains("error bugprone-narrowing-conversions ×2"),
            "{report}"
        );
        // Archive span covers lines 10-15 (the error, its snippet, AND the follow-up note + snippet),
        // while the note text itself is NOT duplicated into the report.
        assert!(
            report.contains("src/net.cpp:25:12, 31:12 [stdout:10-15]"),
            "{report}"
        );
        assert!(!report.contains("note: 'n' declared here"), "{report}");
        assert!(
            report.contains("warning readability-magic-numbers ×3"),
            "{report}"
        );
        assert!(
            report.contains("src/math.cpp:42:10, 58:14, 72:14 [stdout:1-3]"),
            "{report}"
        );
        assert!(report.contains("warning modernize-use-auto ×1"), "{report}");
        assert!(
            report.contains("5 warnings and 2 errors generated. [stderr:1]"),
            "{report}"
        );
    }

    #[test]
    fn cppcheck_modern_and_bracket_formats_group_by_id() {
        let modern_err = "\
/repo/src/net.c:42:10: error: Null pointer dereference: ptr [nullPointer]
 return *ptr;
         ^
/repo/src/net.c:38:15: note: Assignment 'ptr=NULL', assigned value is 0
 int *ptr = NULL;
               ^
/repo/src/net.c:64:10: error: Null pointer dereference: other [nullPointer]
 return *other;
         ^
/repo/src/util.c:19:5: style: Condition 'x==0' is always true [knownConditionTrueFalse]
 if (x == 0)
     ^
/repo/src/util.c:25:1: performance: Function parameter 's' should be passed by const reference. [passedByValue]
/repo/src/util.c:33:1: performance: Function parameter 't' should be passed by const reference. [passedByValue]
/repo/src/util.c:40:1: portability: Casting between integer* and float* has incompatible representation. [invalidPointerCast]
nofile:0:0: information: Active checkers: 113/592 (use --checkers-report=<filename> to see details) [checkersReport]
";
        let (report, _) = feed("", modern_err).finish("cppcheck", 4096, None).unwrap();
        assert!(
            report.len() < modern_err.len(),
            "expected byte reduction: {} >= {}",
            report.len(),
            modern_err.len()
        );
        assert!(
            report.contains(
                "cppcheck: 6 finding(s), 2 error(s), 4 warning(s) · 4 rule(s) · 2 file(s)"
            ),
            "{report}"
        );
        assert!(report.contains("error nullPointer ×2"), "{report}");
        assert!(
            report.contains("src/net.c:42:10, 64:10 [stderr:1-6]"),
            "{report}"
        );
        assert!(report.contains("warning passedByValue ×2"), "{report}");
        assert!(
            report.contains("warning knownConditionTrueFalse ×1"),
            "{report}"
        );
        assert!(report.contains("warning invalidPointerCast ×1"), "{report}");

        let bracket_err = "\
[src/net.c:38] -> [src/net.c:42]: (error) Possible null pointer dereference: ptr [nullPointer]
[src/net.c:64]: (error) Null pointer dereference: other [nullPointer]
[src/util.c:19]: (warning) Uninitialized variable: a [uninitvar]
[src/util.c:28]: (warning) Uninitialized variable: b [uninitvar]
[src/util.c:35:4]: (style) Unused variable: tmp [unusedVariable]
";
        let (report, _) = feed("", bracket_err)
            .finish("cppcheck", 4096, None)
            .unwrap();
        assert!(
            report.len() < bracket_err.len(),
            "expected bracket byte reduction: {} >= {}",
            report.len(),
            bracket_err.len()
        );
        assert!(
            report.contains(
                "cppcheck: 5 finding(s), 2 error(s), 3 warning(s) · 3 rule(s) · 2 file(s)"
            ),
            "{report}"
        );
        assert!(report.contains("error nullPointer ×2"), "{report}");
        assert!(report.contains("src/net.c:42, 64 [stderr:1-1]"), "{report}");
        assert!(report.contains("warning uninitvar ×2"), "{report}");
        assert!(
            report.contains("src/util.c:19, 28 [stderr:3-3]"),
            "{report}"
        );
        assert!(report.contains("warning unusedVariable ×1"), "{report}");
        assert!(report.contains("src/util.c:35:4 [stderr:5-5]"), "{report}");
    }

    #[test]
    fn yamllint_standard_and_parsable_formats_group_by_rule() {
        let standard_out = "\
.github/workflows/ci.yml
  12:1      error    too many blank lines (2 > 1)  (empty-lines)
  42:81     warning  line too long (94 > 80 characters)  (line-length)
  55:10     error    trailing spaces  (trailing-spaces)
  61:10     error    trailing spaces  (trailing-spaces)

config/app.yaml
  4:1       warning  missing document start \"---\"  (document-start)
  19:81     warning  line too long (102 > 80 characters)  (line-length)
  25:81     warning  line too long (115 > 80 characters)  (line-length)
";
        let (report, _) = feed(standard_out, "")
            .finish("yamllint", 4096, None)
            .unwrap();
        assert!(
            report.len() < standard_out.len(),
            "expected standard byte reduction: {} >= {}",
            report.len(),
            standard_out.len()
        );
        assert!(
            report.contains(
                "yamllint: 7 finding(s), 3 error(s), 4 warning(s) · 4 rule(s) · 2 file(s)"
            ),
            "{report}"
        );
        assert!(report.contains("error trailing-spaces ×2"), "{report}");
        assert!(
            report.contains(".github/workflows/ci.yml:55:10, 61:10 [stdout:4-4]"),
            "{report}"
        );
        assert!(
            report.contains("error empty-lines ×1  too many blank lines (2 > 1)"),
            "{report}"
        );
        assert!(report.contains("warning line-length ×3"), "{report}");
        assert!(
            report.contains(
                ".github/workflows/ci.yml:42:81, config/app.yaml:19:81, 25:81 [stdout:3-3]"
            ),
            "{report}"
        );
        assert!(report.contains("warning document-start ×1"), "{report}");

        let parsable_out = "\
.github/workflows/ci.yml:12:1: [error] trailing spaces (trailing-spaces)
.github/workflows/ci.yml:42:10: [error] trailing spaces (trailing-spaces)
.github/workflows/ci.yml:55:81: [warning] line too long (94 > 80 characters) (line-length)
config/app.yaml:19:81: [warning] line too long (102 > 80 characters) (line-length)
config/app.yaml:25:81: [warning] line too long (115 > 80 characters) (line-length)
";
        let (report, _) = feed(parsable_out, "")
            .finish("yamllint", 4096, None)
            .unwrap();
        assert!(
            report.len() < parsable_out.len(),
            "expected parsable byte reduction: {} >= {}",
            report.len(),
            parsable_out.len()
        );
        assert!(
            report.contains(
                "yamllint: 5 finding(s), 2 error(s), 3 warning(s) · 2 rule(s) · 2 file(s)"
            ),
            "{report}"
        );
        assert!(
            report.contains("error trailing-spaces ×2  trailing spaces"),
            "{report}"
        );
        assert!(
            report.contains(".github/workflows/ci.yml:12:1, 42:10 [stdout:1-1]"),
            "{report}"
        );
        assert!(report.contains("warning line-length ×3"), "{report}");
    }

    #[test]
    fn markdownlint_and_cli2_group_by_rule_code() {
        let cli1_err = "\
README.md:42:10 MD013/line-length Line length [Expected: 80; Actual: 112]
README.md:58:10 MD013/line-length Line length [Expected: 80; Actual: 104]
README.md:70 MD033/no-inline-html Inline HTML [Element: br]
docs/guide.md:12:1 MD013/line-length Line length [Expected: 80; Actual: 95]
docs/guide.md:18 MD033/no-inline-html Inline HTML [Element: details]
docs/guide.md:25:1 MD022/blanks-around-headings/blanks-around-headers Headings should be surrounded by blank lines [Expected: 1; Actual: 0; Below]
";
        let (report, _) = feed("", cli1_err)
            .finish("markdownlint", 4096, None)
            .unwrap();
        assert!(
            report.len() < cli1_err.len(),
            "expected byte reduction: {} >= {}",
            report.len(),
            cli1_err.len()
        );
        assert!(
            report.contains(
                "markdownlint: 6 finding(s), 6 error(s), 0 warning(s) · 3 rule(s) · 2 file(s)"
            ),
            "{report}"
        );
        assert!(report.contains("error MD013/line-length ×3"), "{report}");
        assert!(
            report.contains("README.md:42:10, 58:10, docs/guide.md:12:1 [stderr:1-1]"),
            "{report}"
        );
        assert!(report.contains("error MD033/no-inline-html ×2"), "{report}");
        assert!(
            report.contains("README.md:70, docs/guide.md:18 [stderr:3-3]"),
            "{report}"
        );
        assert!(
            report.contains("error MD022/blanks-around-headings/blanks-around-headers ×1"),
            "{report}"
        );

        let cli2_out = "\
markdownlint-cli2 v0.15.0 (markdownlint v0.35.0)
Finding: **/*.md
Linting: 12 file(s)
Summary: 3 error(s)
";
        let cli2_err = "\
README.md:42:10 error MD013/line-length Line length [Expected: 80; Actual: 112]
README.md:58 error MD013/line-length Line length [Expected: 80; Actual: 98]
docs/guide.md:12:1 warning MD009/no-trailing-spaces Trailing spaces [Expected: 0 or 2; Actual: 3]
";
        let (report, _) = feed(cli2_out, cli2_err)
            .finish("markdownlint-cli2", 4096, None)
            .unwrap();
        assert!(
            report.contains(
                "markdownlint-cli2: 3 finding(s), 2 error(s), 1 warning(s) · 2 rule(s) · 2 file(s)"
            ),
            "{report}"
        );
        assert!(report.contains("error MD013/line-length ×2"), "{report}");
        assert!(
            report.contains("warning MD009/no-trailing-spaces ×1"),
            "{report}"
        );
        assert!(
            report.contains("Summary: 3 error(s) [stdout:4]"),
            "{report}"
        );
    }

    #[test]
    fn sqlfluff_groups_by_rule_code_and_preserves_parse_errors() {
        let out = "\
== [models/orders.sql] FAIL
L:   1 | P:   1 | CP01 | Keywords must be consistently upper case. [capitalisation.keywords]
L:  14 | P:   8 | LT01 | Expected single whitespace between comma and next token. [layout.spacing]
L:  42 | P:   5 | LT01 | Unnecessary trailing whitespace. [layout.spacing]
L:  48 | P:   5 | LT01 | Unnecessary trailing whitespace. [layout.spacing]
== [models/users.sql] PASS
== [models/billing.sql] FAIL
L:   7 | P:  12 | CP01 | Keywords must be consistently upper case. [capitalisation.keywords]
L:  11 | P:   4 | CP01 | Keywords must be consistently upper case. [capitalisation.keywords]
L:  19 | P:   1 |  PRS | Line 19, Position 1: Found unparsable section: 'SELECT * FROM'
                       | unexpected end of file
All Finished 📜 🎉!
";
        let (report, _) = feed(out, "").finish("sqlfluff lint", 4096, None).unwrap();
        assert!(
            report.len() < out.len(),
            "expected byte reduction: {} >= {}",
            report.len(),
            out.len()
        );
        assert!(
            report.contains(
                "sqlfluff lint: 7 finding(s), 1 error(s), 6 warning(s) · 3 rule(s) · 2 file(s)"
            ),
            "{report}"
        );
        assert!(report.contains("error PRS ×1"), "{report}");
        assert!(
            report.contains("models/billing.sql:19:1 [stdout:10-11]"),
            "{report}"
        );
        assert!(report.contains("warning CP01 ×3"), "{report}");
        assert!(
            report.contains("models/billing.sql:7:12, 11:4, models/orders.sql:1:1 [stdout:2-2]"),
            "{report}"
        );
        assert!(report.contains("warning LT01 ×3"), "{report}");
        assert!(
            report.contains("models/orders.sql:14:8, 42:5, 48:5 [stdout:3-3]"),
            "{report}"
        );
    }

    #[test]
    fn ktlint_groups_standard_and_plain_rules() {
        let out = "\
/repo/src/main/kotlin/App.kt:42:10: Wildcard import (cannot be auto-corrected) (standard:no-wildcard-imports)
/repo/src/main/kotlin/App.kt:43:10: Wildcard import (cannot be auto-corrected) (standard:no-wildcard-imports)
/repo/src/main/kotlin/Util.kt:12:5: Unexpected indentation (2) (should be 4) (standard:indent)
/repo/src/main/kotlin/Util.kt:18:5: Unexpected indentation (6) (should be 4) (standard:indent)
/repo/src/main/kotlin/Util.kt:24:10: Wildcard import (standard:no-wildcard-imports)
src/test/kotlin/AppTest.kt:7:1: Missing newline at end of file (final-newline)
src/test/kotlin/UtilTest.kt:9:1: Missing newline at end of file (final-newline)
";
        let (report, _) = feed(out, "").finish("ktlint", 4096, None).unwrap();
        assert!(
            report.len() < out.len(),
            "expected byte reduction: {} >= {}",
            report.len(),
            out.len()
        );
        assert!(
            report
                .contains("ktlint: 7 finding(s), 0 error(s), 7 warning(s) · 3 rule(s) · 4 file(s)"),
            "{report}"
        );
        assert!(
            report.contains("warning standard:no-wildcard-imports ×3"),
            "{report}"
        );
        assert!(
            report.contains(
                "src/main/kotlin/App.kt:42:10, 43:10, src/main/kotlin/Util.kt:24:10 [stdout:1-1]"
            ),
            "{report}"
        );
        assert!(
            report.contains("warning standard:indent ×2  Unexpected indentation (2) (should be 4)"),
            "{report}"
        );
        assert!(report.contains("warning final-newline ×2"), "{report}");
    }

    #[test]
    fn stylelint_block_and_compact_formats_group_by_rule() {
        let block_out = "\
src/styles/app.css
 12:5   ✖  Expected \"#FFFFFF\" to be \"#ffffff\"         color-hex-case
 24:5   ✖  Expected \"#AABBCC\" to be \"#aabbcc\"         color-hex-case
 42:10  ✖  Unexpected duplicate selector \".btn\"       no-duplicate-selectors
 49:10  ✖  Unexpected duplicate selector \".card\"      no-duplicate-selectors
 54:10  ✖  Unexpected duplicate selector \".modal\"     no-duplicate-selectors
 58:3   ⚠  Expected empty line before comment         comment-empty-line-before

src/styles/theme.scss
  4:1   ✖  Expected \"#000000\" to be \"#000\"           color-hex-case
  9:12  ×  Unexpected unknown at-rule \"@bad\"          scss/at-rule-no-unknown
 14:3   ⚠  Expected empty line before comment         comment-empty-line-before
 22:3   ⚠  Expected empty line before comment         comment-empty-line-before

✖ 10 problems (7 errors, 3 warnings)
";
        let (report, _) = feed(block_out, "").finish("stylelint", 4096, None).unwrap();
        assert!(
            report.len() < block_out.len(),
            "expected block byte reduction: {} >= {}",
            report.len(),
            block_out.len()
        );
        assert!(
            report.contains(
                "stylelint: 10 finding(s), 7 error(s), 3 warning(s) · 4 rule(s) · 2 file(s)"
            ),
            "{report}"
        );
        assert!(report.contains("error color-hex-case ×3"), "{report}");
        assert!(
            report
                .contains("src/styles/app.css:12:5, 24:5, src/styles/theme.scss:4:1 [stdout:2-2]"),
            "{report}"
        );
        assert!(
            report.contains("error no-duplicate-selectors ×3"),
            "{report}"
        );
        assert!(
            report.contains("error scss/at-rule-no-unknown ×1"),
            "{report}"
        );
        assert!(
            report.contains("warning comment-empty-line-before ×3"),
            "{report}"
        );
        assert!(
            report.contains("✖ 10 problems (7 errors, 3 warnings) [stdout:15]"),
            "{report}"
        );

        let compact_out = "\
src/styles/app.css: line 12, col 5, error - Expected \"#FFFFFF\" to be \"#ffffff\" (color-hex-case)
src/styles/app.css: line 24, col 5, error - Expected \"#AABBCC\" to be \"#aabbcc\" (color-hex-case)
src/styles/app.css: line 42, col 10, error - Unexpected duplicate selector \".btn\" (no-duplicate-selectors)
src/styles/app.css: line 49, col 10, error - Unexpected duplicate selector \".card\" (no-duplicate-selectors)
src/styles/app.css: line 58, col 3, warning - Expected empty line before comment (comment-empty-line-before)
src/styles/theme.scss: line 4, col 1, error - Expected \"#000000\" to be \"#000\" (color-hex-case)
src/styles/theme.scss: line 9, col 12, error - Unexpected unknown at-rule \"@bad\" (scss/at-rule-no-unknown)
src/styles/theme.scss: line 14, col 3, warning - Expected empty line before comment (comment-empty-line-before)
src/styles/theme.scss: line 22, col 1, error - Expected \"#EFEFEF\" to be \"#efefef\" (color-hex-case)
";
        let (report, _) = feed(compact_out, "")
            .finish("stylelint", 4096, None)
            .unwrap();
        assert!(
            report.len() < compact_out.len(),
            "expected compact byte reduction: {} >= {}",
            report.len(),
            compact_out.len()
        );
        assert!(
            report.contains(
                "stylelint: 9 finding(s), 7 error(s), 2 warning(s) · 4 rule(s) · 2 file(s)"
            ),
            "{report}"
        );
        assert!(report.contains("error color-hex-case ×4"), "{report}");
        assert!(
            report.contains(
                "src/styles/app.css:12:5, 24:5, src/styles/theme.scss:4:1, 22:1 [stdout:1-1]"
            ),
            "{report}"
        );
        assert!(
            report.contains("warning comment-empty-line-before ×2"),
            "{report}"
        );
    }

    #[test]
    fn deno_lint_and_deno_check_group_by_rule_with_file_uris() {
        let lint_err = "\
error[no-unused-vars]: `unused` is never used
    at file:///repo/src/app.ts:42:10
  |
42 | const unused = 123;
  |       ^^^^^^
  = hint: If this is intentional, prefix it with an underscore like `_unused`
  = help: for further information visit https://docs.deno.com/lint/rules/no-unused-vars

error[no-unused-vars]: `other` is never used
    at file:///repo/src/util.ts:7:7
  |
7 | const other = 456;
  |       ^^^^^
  = hint: If this is intentional, prefix it with an underscore like `_other`

error[no-unused-vars]: `third` is never used
    at file:///repo/src/util.ts:19:7
  |
19 | const third = 789;
  |       ^^^^^

error[no-explicit-any]: `any` type is not allowed
    at file:///repo/src/api.ts:15:20
  |
15 | export function run(x: any) {}
  |                        ^^^

Found 4 problems
Checked 12 files
";
        let (report, _) = feed("", lint_err).finish("deno lint", 4096, None).unwrap();
        assert!(
            report.len() < lint_err.len(),
            "expected deno lint byte reduction: {} >= {}",
            report.len(),
            lint_err.len()
        );
        assert!(
            report.contains(
                "deno lint: 4 finding(s), 4 error(s), 0 warning(s) · 2 rule(s) · 3 file(s)"
            ),
            "{report}"
        );
        assert!(report.contains("error no-unused-vars ×3"), "{report}");
        assert!(
            report.contains("src/app.ts:42:10, src/util.ts:7:7, 19:7 [stderr:1-7]"),
            "{report}"
        );
        assert!(report.contains("error no-explicit-any ×1"), "{report}");
        assert!(
            report.contains("src/api.ts:15:20 [stderr:22-26]"),
            "{report}"
        );
        assert!(report.contains("Found 4 problems [stderr:28]"), "{report}");

        let check_err = "\
Check file:///repo/src/app.ts
TS2322 [ERROR]: Type 'string' is not assignable to type 'number'.
const count: number = \"hello\";
      ~~~~~
    at file:///repo/src/app.ts:12:7

TS2322 [ERROR]: Type 'boolean' is not assignable to type 'number'.
const total: number = true;
      ~~~~~
    at file:///repo/src/app.ts:20:7

TS2322 [ERROR]: Type 'null' is not assignable to type 'number'.
const retries: number = null;
      ~~~~~~~
    at file:///repo/src/app.ts:28:7

TS2339 [ERROR]: Property 'missing' does not exist on type 'User'.
console.log(user.missing);
                 ~~~~~~~
    at file:///repo/src/api.ts:8:18

Found 4 errors.
error: Type checking failed.
";
        let (report, _) = feed("", check_err)
            .finish("deno check", 4096, None)
            .unwrap();
        assert!(
            report.len() < check_err.len(),
            "expected deno check byte reduction: {} >= {}",
            report.len(),
            check_err.len()
        );
        assert!(
            report.contains(
                "deno check: 4 finding(s), 4 error(s), 0 warning(s) · 2 rule(s) · 2 file(s)"
            ),
            "{report}"
        );
        assert!(!report.contains("error(s) without a location"), "{report}");
        assert!(report.contains("error TS2322 ×3"), "{report}");
        assert!(
            report.contains("src/app.ts:12:7, 20:7, 28:7 [stderr:2-5]"),
            "{report}"
        );
        assert!(report.contains("error TS2339 ×1"), "{report}");
        assert!(
            report.contains("src/api.ts:8:18 [stderr:17-20]"),
            "{report}"
        );
        assert!(report.contains("Found 4 errors. [stderr:22]"), "{report}");
        assert!(
            report.contains("error: Type checking failed. [stderr:23]"),
            "{report}"
        );
    }

    #[test]
    fn ansible_lint_block_and_single_line_formats_group_by_rule() {
        let block_out = "\
WARNING  Listing 5 violation(s) that are fatal
yaml[line-length]: Line too long (185 > 160 characters)
playbooks/deploy.yml:42

fqcn[action-core]: Use FQCN for builtin module actions (copy).
playbooks/deploy.yml:18 Use `ansible.builtin.copy` or `ansible.legacy.copy` instead.

fqcn[action-core]: Use FQCN for builtin module actions (template).
roles/web/tasks/main.yml:9 Task/Handler: Render nginx config

fqcn[action-core]: Use FQCN for builtin module actions (file).
roles/web/tasks/main.yml:27 Task/Handler: Ensure directory exists

yaml[comments]: Too few spaces before comment (warning)
playbooks/deploy.yml:50

Read documentation for instructions on how to ignore specific rule violations.

Failed: 4 failure(s), 1 warning(s) on 6 files. Last profile that met the validation criteria was 'min'.
";
        let (report, _) = feed(block_out, "")
            .finish("ansible-lint", 4096, None)
            .unwrap();
        assert!(
            report.len() < block_out.len(),
            "expected block byte reduction: {} >= {}",
            report.len(),
            block_out.len()
        );
        assert!(
            report.contains(
                "ansible-lint: 5 finding(s), 4 error(s), 1 warning(s) · 3 rule(s) · 2 file(s)"
            ),
            "{report}"
        );
        assert!(report.contains("error fqcn[action-core] ×3"), "{report}");
        assert!(
            report.contains("playbooks/deploy.yml:18, roles/web/tasks/main.yml:9, 27 [stdout:5-6]"),
            "{report}"
        );
        assert!(report.contains("error yaml[line-length] ×1"), "{report}");
        assert!(
            report.contains("playbooks/deploy.yml:42 [stdout:2-3]"),
            "{report}"
        );
        assert!(report.contains("warning yaml[comments] ×1"), "{report}");
        assert!(
            report.contains("Failed: 4 failure(s), 1 warning(s) on 6 files."),
            "{report}"
        );

        let pep8_out = "\
playbooks/deploy.yml:18: fqcn[action-core]: Use FQCN for builtin module actions (copy).
roles/web/tasks/main.yml:9: fqcn[action-core]: Use FQCN for builtin module actions (template).
roles/web/tasks/main.yml:27: fqcn[action-core]: Use FQCN for builtin module actions (file).
playbooks/deploy.yml:42: risky-shell-pipe: Shells that use pipes should set the pipefail option.
roles/web/tasks/main.yml:33: risky-shell-pipe: Shells that use pipes should set the pipefail option.
playbooks/deploy.yml:50: yaml[comments]: Too few spaces before comment (warning)
";
        let (report, _) = feed(pep8_out, "")
            .finish("ansible-lint", 4096, None)
            .unwrap();
        assert!(
            report.len() < pep8_out.len(),
            "expected pep8 byte reduction: {} >= {}",
            report.len(),
            pep8_out.len()
        );
        assert!(
            report.contains(
                "ansible-lint: 6 finding(s), 5 error(s), 1 warning(s) · 3 rule(s) · 2 file(s)"
            ),
            "{report}"
        );
        assert!(report.contains("error fqcn[action-core] ×3"), "{report}");
        assert!(report.contains("error risky-shell-pipe ×2"), "{report}");
        assert!(report.contains("warning yaml[comments] ×1"), "{report}");
    }

    #[test]
    fn actionlint_groups_by_rule_and_captures_full_snippet_ranges() {
        let out = "\
.github/workflows/ci.yml:14:9: label \"ubuntu-18.04\" is unknown. available labels are \"ubuntu-latest\", \"macos-latest\" [runner-label]
   |
14 |     runs-on: ubuntu-18.04
   |         ^~~~~~~~~~~~
.github/workflows/ci.yml:28:22: property \"foo\" is not defined in object type {bar: string} [expression]
   |
28 |       if: ${{ github.foo == 'bar' }}
   |                      ^~~
.github/workflows/ci.yml:42:10: shellcheck reported issue in this script: SC2086:info:1:6: Double quote to prevent globbing and word splitting [shellcheck]
   |
42 |         run: echo $FOO
   |          ^~~~~~~~~~~~
.github/workflows/release.yml:19:9: label \"macos-11\" is unknown. available labels are \"ubuntu-latest\", \"macos-latest\" [runner-label]
   |
19 |     runs-on: macos-11
   |         ^~~~~~~~
.github/workflows/release.yml:31:5: run-step: shellcheck reported issue in this script: SC2046:warning:1:1: Quote this to prevent word splitting [shellcheck]
   |
31 |         run: rm $(ls)
   |     ^~~~~~~~~~~~~~~~~
";
        let (report, _) = feed(out, "").finish("actionlint", 4096, None).unwrap();
        assert!(
            report.len() < out.len(),
            "expected byte reduction: {} >= {}",
            report.len(),
            out.len()
        );
        assert!(
            report.contains(
                "actionlint: 5 finding(s), 0 error(s), 5 warning(s) · 3 rule(s) · 2 file(s)"
            ),
            "{report}"
        );
        assert!(report.contains("warning runner-label ×2"), "{report}");
        assert!(
            report.contains(
                ".github/workflows/ci.yml:14:9, .github/workflows/release.yml:19:9 [stdout:1-4]"
            ),
            "{report}"
        );
        assert!(report.contains("warning shellcheck ×2"), "{report}");
        assert!(
            report.contains(
                ".github/workflows/ci.yml:42:10, .github/workflows/release.yml:31:5 [stdout:9-12]"
            ),
            "{report}"
        );
        assert!(report.contains("warning expression ×1"), "{report}");
        assert!(
            report.contains(".github/workflows/ci.yml:28:22 [stdout:5-8]"),
            "{report}"
        );
    }

    #[test]
    fn credo_default_oneline_and_flycheck_formats_group_findings() {
        let default_out = "\
Checking 24 source files ...

  Software Design
┃ 
┃ [D] ↗ Modules should have a @moduledoc tag.
┃       lib/my_app/accounts.ex:1:11 #(MyApp.Accounts)
┃ [D] ↗ Modules should have a @moduledoc tag.
┃       lib/my_app/billing.ex:1:11 #(MyApp.Billing)

  Warnings - please take a look
┃ 
┃ [W] ↗ `IO.inspect/1` should not be used in production code.
┃       lib/my_app/orders.ex:42:10 #(MyApp.Orders.create)
┃ [W] ↗ `IO.inspect/2` should not be used in
┃       production code.
┃       lib/my_app/orders.ex:58:10 #(MyApp.Orders.update)
┃ [W] → Unused operation: `Enum.map/2` result is ignored.
┃       lib/my_app/worker.ex:19:5 #(MyApp.Worker.run)

Please report incorrect results: https://github.com/rrrene/credo/issues

Analysis took 0.1 seconds (0.04s to load, 0.06s running 52 checks on 24 files)
142 mods/funs, found 2 software design suggestions, 3 warnings.

Use `mix credo explain` to explain issues, `mix credo --help` for options.
";
        let (report, _) = feed(default_out, "")
            .finish("mix credo", 4096, None)
            .unwrap();
        assert!(
            report.len() < default_out.len(),
            "expected default byte reduction: {} >= {}",
            report.len(),
            default_out.len()
        );
        assert!(
            report.contains(
                "mix credo: 5 finding(s), 0 error(s), 5 warning(s) · 3 rule(s) · 4 file(s)"
            ),
            "{report}"
        );
        assert!(
            report.contains("warning Modules should have a @moduledoc tag. ×2"),
            "{report}"
        );
        assert!(
            report.contains("lib/my_app/accounts.ex:1:11, lib/my_app/billing.ex:1:11 [stdout:5-6]"),
            "{report}"
        );
        assert!(
            report.contains("warning … should not be used in production code. ×2"),
            "{report}"
        );
        assert!(
            report.contains("lib/my_app/orders.ex:42:10, 58:10 [stdout:12-13]"),
            "{report}"
        );
        assert!(
            report.contains("142 mods/funs, found 2 software design suggestions, 3 warnings."),
            "{report}"
        );

        // Plain `[W] ↗ message` without leading `┃` followed by `┃   path:line:col`.
        let plain_block = "\
[W] ↗ `IO.inspect/1` should not be used in production code.
┃   lib/app.ex:42:10
[W] ↗ `IO.inspect/2` should not be used in production code.
┃   lib/app.ex:55:10
";
        let (report, _) = feed(plain_block, "")
            .finish("mix credo", 4096, None)
            .unwrap();
        assert!(
            report.contains("warning … should not be used in production code. ×2"),
            "{report}"
        );
        assert!(
            report.contains("lib/app.ex:42:10, 55:10 [stdout:1-2]"),
            "{report}"
        );

        // `--format oneline` and `--format flycheck`.
        let oneline_out = "\
[W] ↗ lib/app.ex:42:10 `IO.inspect/1` should not be used in production code.
[W] ↗ lib/app.ex:58:10 `IO.inspect/2` should not be used in production code.
[R] → lib/util.ex:14:7 Function names should use snake_case.
";
        let (report, _) = feed(oneline_out, "")
            .finish("mix credo", 4096, None)
            .unwrap();
        assert!(
            report.contains("warning … should not be used in production code. ×2"),
            "{report}"
        );
        assert!(
            report.contains("lib/app.ex:42:10, 58:10 [stdout:1-1]"),
            "{report}"
        );

        let flycheck_out = "\
lib/app.ex:42:10: W: `IO.inspect/1` should not be used in production code.
lib/app.ex:58:10: W: `IO.inspect/2` should not be used in production code.
lib/orders.ex:14:5: W: `IO.inspect/1` should not be used in production code.
lib/orders.ex:29:5: W: `IO.inspect/1` should not be used in production code.
lib/worker.ex:88:7: W: `IO.inspect/2` should not be used in production code.
lib/accounts.ex:1: D: Modules should have a @moduledoc tag.
lib/billing.ex:1: D: Modules should have a @moduledoc tag.
lib/orders.ex:1: D: Modules should have a @moduledoc tag.
lib/shipping.ex:1: D: Modules should have a @moduledoc tag.
lib/worker.ex:1: D: Modules should have a @moduledoc tag.
lib/parser.ex:102:7: F: Function is too complex (cyclomatic complexity is 12, max is 9).
";
        let (report, _) = feed(flycheck_out, "")
            .finish("mix credo", 4096, None)
            .unwrap();
        assert!(
            report.len() < flycheck_out.len(),
            "expected flycheck byte reduction: {} >= {}",
            report.len(),
            flycheck_out.len()
        );
        assert!(
            report.contains(
                "mix credo: 11 finding(s), 0 error(s), 11 warning(s) · 3 rule(s) · 7 file(s)"
            ),
            "{report}"
        );
        assert!(
            report.contains("warning … should not be used in production code. ×5"),
            "{report}"
        );
        assert!(
            report.contains("warning Modules should have a @moduledoc tag. ×5"),
            "{report}"
        );
    }

    #[test]
    fn clean_lint_summaries_and_fail_closed_guards_cover_new_ecosystems() {
        let cases: [(&str, &str, &str, &str); 9] = [
            (
                "phpstan analyse",
                "Note: Using configuration file /repo/phpstan.neon.\n\
                 \x2012/12 [▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓] 100%\n\
                 \n\
                 \x20[OK] No errors\n",
                "",
                "phpstan analyse: 0 findings · 3 lint status line(s) [stdout:1-4] · [OK] No errors\n",
            ),
            (
                "clang-tidy",
                "",
                "5 warnings generated.\n\
                 Suppressed 5 warnings (5 in non-user code).\n\
                 Use -header-filter=.* to display errors from all non-system headers.\n",
                "clang-tidy: 0 findings · 3 lint status line(s) [stderr:1-3] · Suppressed 5 warnings (5 in non-user code).\n",
            ),
            (
                "cppcheck",
                "Checking src/a.c ...\n\
                 1/2 files checked 50% done\n\
                 Checking src/b.c ...\n\
                 2/2 files checked 100% done\n",
                "nofile:0:0: information: Active checkers: 113/592 (use --checkers-report=<filename> to see details) [checkersReport]\n",
                "cppcheck: 0 findings · 4 lint status line(s) [stdout:1-4] · 1 lint status line(s) [stderr:1-1] · 2/2 files checked 100% done\n",
            ),
            (
                "markdownlint-cli2",
                "markdownlint-cli2 v0.15.0 (markdownlint v0.35.0)\n\
                 Finding: **/*.md\n\
                 Linting: 12 file(s)\n\
                 Summary: 0 error(s)\n",
                "",
                "markdownlint-cli2: 0 findings · 4 lint status line(s) [stdout:1-4] · Summary: 0 error(s)\n",
            ),
            (
                "sqlfluff lint",
                "== [models/a.sql] PASS\n\
                 == [models/b.sql] PASS\n\
                 All Finished 📜 🎉!\n",
                "",
                "sqlfluff lint: 0 findings · 3 lint status line(s) [stdout:1-3] · All Finished 📜 🎉!\n",
            ),
            (
                "deno lint",
                "Checked 14 files\n",
                "",
                "deno lint: 0 findings · 1 lint status line(s) [stdout:1-1] · Checked 14 files\n",
            ),
            (
                "deno check",
                "",
                "Check file:///repo/src/main.ts\n\
                 Check file:///repo/src/util.ts\n",
                "deno check: 0 findings · 2 lint status line(s) [stderr:1-2]\n",
            ),
            (
                "ansible-lint",
                "Passed: 0 failure(s), 0 warning(s) on 12 files. Last profile that met the validation criteria was 'production'.\n",
                "",
                "ansible-lint: 0 findings · 1 lint status line(s) [stdout:1-1] · Passed: 0 failure(s), 0 warning(s) on 12 files. Last profile that met the validation criteria was 'production'.\n",
            ),
            (
                "mix credo",
                "Checking 24 source files ...\n\
                 \n\
                 Please report incorrect results: https://github.com/rrrene/credo/issues\n\
                 \n\
                 Analysis took 0.1 seconds (0.04s to load, 0.06s running 52 checks on 24 files)\n\
                 142 mods/funs, found no issues.\n\
                 \n\
                 Use `mix credo explain` to explain issues, `mix credo --help` for options.\n",
                "",
                "mix credo: 0 findings · 5 lint status line(s) [stdout:1-8] · 142 mods/funs, found no issues.\n",
            ),
        ];
        for (label, out, err, expected) in cases {
            assert_eq!(
                feed(out, err).clean(label).as_deref(),
                Some(expected),
                "{label}"
            );
        }

        // Fail closed: any missing completion, mismatched warning count, nonzero total,
        // or unrecognized failure with 0 parsed findings MUST abort both `clean()` and `finish()`.
        for (label, out, err) in [
            (
                "phpstan incomplete",
                "Note: Using configuration file /repo/phpstan.neon.\n",
                "",
            ),
            (
                "phpstan crash",
                "Internal error: Out of memory\n [ERROR] Found 1 error\n",
                "",
            ),
            ("clang-tidy unsuppressed", "", "5 warnings generated.\n"),
            (
                "markdownlint-cli2 nonzero",
                "markdownlint-cli2 v0.15.0\nSummary: 2 error(s)\n",
                "",
            ),
            (
                "sqlfluff fail without rows",
                "== [models/broken.sql] FAIL\nAll Finished 📜 🎉!\n",
                "",
            ),
            (
                "ansible-lint warnings",
                "Passed: 0 failure(s), 2 warning(s) on 12 files.\n",
                "",
            ),
            (
                "credo nonzero",
                "Checking 24 source files ...\n142 mods/funs, found 1 warning.\n",
                "",
            ),
            (
                "non-ansible colon line",
                "my-setting: some ordinary value\nnot a location line\n",
                "",
            ),
        ] {
            assert_eq!(feed(out, err).clean(label), None, "clean({label})");
            assert!(
                feed(out, err).finish(label, 4096, None).is_none(),
                "finish({label})"
            );
        }
    }

    #[test]
    fn measured_byte_reductions_across_all_12_linters() {
        let mut phpstan = String::from(
            "Note: Using configuration file /repo/phpstan.neon.\n 12/12 [▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓] 100%\n\n",
        );
        for f in ["src/Orders.php", "src/Billing.php", "src/Users.php"] {
            phpstan.push_str(&format!(
                " ------ ---------------------------------------------------------------------\n  Line   {f}\n ------ ---------------------------------------------------------------------\n"
            ));
            for line in [14, 28, 42, 65] {
                phpstan.push_str(&format!(
                    "  {line}     Method App\\Service::handle() should return int but returns string.\n         🪪  return.type\n"
                ));
            }
            phpstan.push_str(
                " ------ ---------------------------------------------------------------------\n\n",
            );
        }
        phpstan.push_str(" [ERROR] Found 12 errors\n");

        let mut clang_tidy = String::new();
        for (f, line) in [
            ("src/math.cpp", 12),
            ("src/math.cpp", 24),
            ("src/math.cpp", 36),
            ("src/math.cpp", 48),
            ("src/net.cpp", 15),
            ("src/net.cpp", 30),
            ("src/net.cpp", 45),
            ("src/net.cpp", 60),
        ] {
            clang_tidy.push_str(&format!(
                "/repo/{f}:{line}:10: warning: {line} is a magic number; consider replacing it with a named constant [readability-magic-numbers]\n   {line} |   return x * {line};\n      |              ^\n"
            ));
        }

        let mut cppcheck = String::new();
        for (f, line) in [
            ("src/net.c", 14),
            ("src/net.c", 28),
            ("src/net.c", 42),
            ("src/net.c", 56),
            ("src/buf.c", 10),
            ("src/buf.c", 22),
            ("src/buf.c", 34),
            ("src/buf.c", 46),
        ] {
            cppcheck.push_str(&format!(
                "/repo/{f}:{line}:10: error: Null pointer dereference: ptr [nullPointer]\n return *ptr;\n         ^\n/repo/{f}:8:15: note: Assignment 'ptr=NULL', assigned value is 0\n int *ptr = NULL;\n               ^\n"
            ));
        }

        let mut yamllint = String::new();
        for f in [
            ".github/workflows/ci.yml",
            ".github/workflows/release.yml",
            "config/app.yaml",
        ] {
            yamllint.push_str(&format!("{f}\n"));
            for line in [12, 24, 36, 48] {
                yamllint.push_str(&format!(
                    "  {line}:81     warning  line too long (104 > 80 characters)  (line-length)\n"
                ));
            }
            yamllint.push('\n');
        }

        let mut markdownlint = String::new();
        for f in ["README.md", "docs/guide.md", "docs/reference.md"] {
            for line in [10, 22, 34, 46] {
                markdownlint.push_str(&format!(
                    "{f}:{line}:81 MD013/line-length Line length [Expected: 80; Actual: 112]\n"
                ));
            }
        }

        let mut sqlfluff = String::new();
        for f in [
            "models/orders.sql",
            "models/billing.sql",
            "models/users.sql",
        ] {
            sqlfluff.push_str(&format!("== [{f}] FAIL\n"));
            for line in [5, 14, 29, 42] {
                sqlfluff.push_str(&format!(
                    "L:  {line:2} | P:   5 | LT01 | Expected single whitespace between comma and next token. [layout.spacing]\n"
                ));
            }
        }
        sqlfluff.push_str("All Finished 📜 🎉!\n");

        let mut ktlint = String::new();
        for f in [
            "/repo/src/main/kotlin/App.kt",
            "/repo/src/main/kotlin/Service.kt",
            "/repo/src/main/kotlin/Repo.kt",
        ] {
            for line in [4, 5, 6, 7] {
                ktlint.push_str(&format!(
                    "{f}:{line}:1: Wildcard import (cannot be auto-corrected) (standard:no-wildcard-imports)\n"
                ));
            }
        }

        let mut stylelint = String::new();
        for f in [
            "src/styles/app.css",
            "src/styles/theme.css",
            "src/styles/forms.css",
        ] {
            stylelint.push_str(&format!("{f}\n"));
            for line in [12, 24, 36, 48] {
                stylelint.push_str(&format!(
                    " {line}:5   ✖  Expected \"#FFFFFF\" to be \"#ffffff\"         color-hex-case\n"
                ));
            }
            stylelint.push('\n');
        }
        stylelint.push_str("✖ 12 problems (12 errors, 0 warnings)\n");

        let mut deno = String::new();
        for (f, line) in [
            ("src/app.ts", 10),
            ("src/app.ts", 22),
            ("src/util.ts", 8),
            ("src/util.ts", 19),
            ("src/api.ts", 14),
            ("src/api.ts", 28),
        ] {
            deno.push_str(&format!(
                "error[no-unused-vars]: `tmp_{line}` is never used\n    at file:///repo/{f}:{line}:7\n  |\n{line} | const tmp_{line} = 1;\n  |       ^^^^^^\n  = hint: If this is intentional, prefix it with an underscore\n\n"
            ));
        }
        deno.push_str("Found 6 problems\nChecked 12 files\n");

        let mut ansible = String::from("WARNING  Listing 8 violation(s) that are fatal\n");
        for (f, line) in [
            ("playbooks/deploy.yml", 12),
            ("playbooks/deploy.yml", 24),
            ("playbooks/deploy.yml", 36),
            ("playbooks/deploy.yml", 48),
            ("roles/web/tasks/main.yml", 9),
            ("roles/web/tasks/main.yml", 18),
            ("roles/web/tasks/main.yml", 27),
            ("roles/web/tasks/main.yml", 36),
        ] {
            ansible.push_str(&format!(
                "fqcn[action-core]: Use FQCN for builtin module actions (copy).\n{f}:{line} Use `ansible.builtin.copy` instead.\n\n"
            ));
        }
        ansible.push_str("Failed: 8 failure(s), 0 warning(s) on 6 files.\n");

        let mut actionlint = String::new();
        for (f, line) in [
            (".github/workflows/ci.yml", 14),
            (".github/workflows/ci.yml", 28),
            (".github/workflows/ci.yml", 42),
            (".github/workflows/release.yml", 19),
            (".github/workflows/release.yml", 33),
            (".github/workflows/deploy.yml", 22),
        ] {
            actionlint.push_str(&format!(
                "{f}:{line}:9: label \"ubuntu-18.04\" is unknown. available labels are \"ubuntu-latest\", \"macos-latest\" [runner-label]\n   |\n{line} |     runs-on: ubuntu-18.04\n   |         ^~~~~~~~~~~~\n"
            ));
        }

        let mut credo =
            String::from("Checking 24 source files ...\n\n  Warnings - please take a look\n┃ \n");
        for (f, line) in [
            ("lib/my_app/orders.ex", 14),
            ("lib/my_app/orders.ex", 28),
            ("lib/my_app/orders.ex", 42),
            ("lib/my_app/billing.ex", 19),
            ("lib/my_app/billing.ex", 33),
            ("lib/my_app/worker.ex", 11),
            ("lib/my_app/worker.ex", 25),
            ("lib/my_app/worker.ex", 39),
        ] {
            credo.push_str(&format!(
                "┃ [W] ↗ `IO.inspect/1` should not be used in production code.\n┃       {f}:{line}:10 #(MyApp.Worker.run)\n"
            ));
        }
        credo.push_str("\nPlease report incorrect results: https://github.com/rrrene/credo/issues\n\nAnalysis took 0.1 seconds (0.04s to load, 0.06s running 52 checks on 24 files)\n142 mods/funs, found 8 warnings.\n");

        let cases: [(&str, &str, &str); 12] = [
            ("phpstan", &phpstan, ""),
            ("clang-tidy", &clang_tidy, ""),
            ("cppcheck", "", &cppcheck),
            ("yamllint", &yamllint, ""),
            ("markdownlint", "", &markdownlint),
            ("sqlfluff", &sqlfluff, ""),
            ("ktlint", &ktlint, ""),
            ("stylelint", &stylelint, ""),
            ("deno", "", &deno),
            ("ansible-lint", &ansible, ""),
            ("actionlint", &actionlint, ""),
            ("credo", &credo, ""),
        ];
        for (name, out, err) in cases {
            let raw = out.len() + err.len();
            let (report, _) = feed(out, err).finish(name, 4096, None).unwrap();
            let saved = raw.saturating_sub(report.len());
            let pct = (saved as f64 / raw as f64) * 100.0;
            println!("{name:14} {raw:4} B -> {:4} B (-{pct:.1}%)", report.len());
            assert!(
                report.len() < raw,
                "{name}: expected byte reduction, got {} >= {raw}",
                report.len()
            );
        }
    }

    #[test]
    fn dart_and_flutter_analyze_bullet_and_dash_formats_group_by_rule() {
        // 1. Modern `flutter analyze` bullet (`•`) format with errors, warnings, and info.
        let mut bullet_out = String::from("Analyzing my_app...\n\n");
        for (file, line) in [
            ("lib/foo.dart", 12),
            ("lib/foo.dart", 14),
            ("lib/bar.dart", 5),
            ("lib/baz.dart", 9),
            ("lib/qux.dart", 3),
        ] {
            bullet_out.push_str(&format!(
                "   info • Unused import: 'dart:math' • {file}:{line}:8 • unused_import\n"
            ));
        }
        bullet_out.push_str(concat!(
            "warning • The value of the local variable 'x' isn't used • lib/bar.dart:42:9 • unused_local_variable\n",
            "warning • Dead code • lib/bar.dart:51:5 • dead_code\n",
            "  error • Target of URI doesn't exist: 'package:missing/x.dart' • lib/main.dart:3:8 • uri_does_not_exist\n",
            "  error • Target of URI doesn't exist: 'package:missing/y.dart' • lib/app.dart:7:8 • uri_does_not_exist\n",
            "\n9 issues found. (ran in 1.4s)\n",
        ));
        let (report, _) = feed(&bullet_out, "")
            .finish("flutter analyze", 4096, None)
            .unwrap();
        let saved = bullet_out.len().saturating_sub(report.len());
        let pct = (saved as f64 / bullet_out.len() as f64) * 100.0;
        println!(
            "flutter analyze: {} B -> {} B (-{pct:.1}%)",
            bullet_out.len(),
            report.len()
        );
        assert!(
            report.len() < bullet_out.len(),
            "expected byte reduction: {} >= {}",
            report.len(),
            bullet_out.len()
        );
        assert!(
            report.contains(
                "flutter analyze: 9 finding(s), 2 error(s), 7 warning(s) · 4 rule(s) · 6 file(s)"
            ),
            "{report}"
        );
        // Errors are pinned before warnings/info.
        let err_pos = report.find("error uri_does_not_exist ×2").expect(&report);
        let info_pos = report.find("warning unused_import ×5").expect(&report);
        assert!(
            err_pos < info_pos,
            "errors must precede warnings:\n{report}"
        );
        assert!(
            report.contains("lib/app.dart:7:8, lib/main.dart:3:8 [stdout:10-10]"),
            "{report}"
        );
        assert!(report.contains("[stdout:3-3]"), "{report}");
        assert!(
            report.contains("9 issues found. (ran in 1.4s) [stdout:13]"),
            "{report}"
        );

        // 2. Classic / Windows / `dart analyze` dash (`-`) format (both field orders + embedded ` - `).
        let dash_out = concat!(
            "Analyzing my_app...\n",
            "   info - lib/foo.dart:12:8 - Unused import: 'dart:math'. - unused_import\n",
            "   info - lib/bar.dart:18:8 - Unused import: 'dart:async'. - unused_import\n",
            "warning - Value 'a - b' isn't used - lib/bar.dart:42:9 - unused_local_variable\n",
            "  error - lib/main.dart:3:8 - Target of URI doesn't exist: 'package:missing/x.dart'. - uri_does_not_exist\n",
            "\n4 issues found.\n",
        );
        let (dash_report, _) = feed(dash_out, "")
            .finish("dart analyze", 4096, None)
            .unwrap();
        assert!(
            dash_report.contains(
                "dart analyze: 4 finding(s), 1 error(s), 3 warning(s) · 3 rule(s) · 3 file(s)"
            ),
            "{dash_report}"
        );
        assert!(
            dash_report.find("error uri_does_not_exist ×1").unwrap()
                < dash_report.find("warning unused_import ×2").unwrap(),
            "{dash_report}"
        );
        assert!(
            dash_report.contains("warning unused_local_variable ×1  Value 'a - b' isn't used"),
            "{dash_report}"
        );
        assert!(
            dash_report.contains("lib/main.dart:3:8 [stdout:5-5]"),
            "{dash_report}"
        );
        assert!(
            dash_report.contains("4 issues found. [stdout:7]"),
            "{dash_report}"
        );

        // 3. Clean `No issues found!` summary collapses, while incomplete progress fails closed.
        let clean_out = "Analyzing my_app...                                             1.4s\nNo issues found! (ran in 1.4s)\n";
        let clean = feed(clean_out, "").clean("flutter analyze").unwrap();
        assert!(
            clean.contains("flutter analyze: 0 findings")
                && clean.contains("No issues found! (ran in 1.4s)"),
            "{clean}"
        );
        assert_eq!(
            feed("Analyzing my_app...\n", "").clean("dart analyze"),
            None
        );
    }

    #[test]
    fn ansi_fast_path_produces_identical_grouped_lint_reports() {
        use std::borrow::Cow;
        assert!(matches!(
            strip_ansi_cow("src/lib.rs:10:5: warning: unused"),
            Cow::Borrowed(_)
        ));
        let plain = concat!(
            "   Compiling app v0.1.0 (/repo)\n",
            "warning: unused variable: `x`\n",
            " --> src/lib.rs:10:9\n",
            "  |\n",
            "10 |     let x = 1;\n",
            "   |         ^ help: if this is intentional, prefix it with an underscore: `_x`\n",
            "  |\n",
            "  = note: `#[warn(unused_variables)]` on by default\n",
            "error[E0308]: mismatched types\n",
            " --> src/lib.rs:12:5\n",
            "error: could not compile `app` (lib) due to 1 previous error; 1 warning emitted\n",
        );
        let colored = concat!(
            "   \x1b[1;32mCompiling\x1b[0m app v0.1.0 (/repo)\n",
            "\x1b[1;33mwarning\x1b[0m: unused variable: `x`\n",
            " \x1b[1;34m-->\x1b[0m src/lib.rs:10:9\n",
            "  |\n",
            "10 |     let x = 1;\n",
            "   |         ^ help: if this is intentional, prefix it with an underscore: `_x`\n",
            "  |\n",
            "  = note: `#[warn(unused_variables)]` on by default\n",
            "\x1b[1;31merror[E0308]\x1b[0m: mismatched types\n",
            " \x1b[1;34m-->\x1b[0m src/lib.rs:12:5\n",
            "\x1b[1;31merror\x1b[0m: could not compile `app` (lib) due to 1 previous error; 1 warning emitted\n",
        );
        let (r_plain, _) = feed("", plain).finish("cargo check", 4096, None).unwrap();
        let (r_colored, _) = feed("", colored).finish("cargo check", 4096, None).unwrap();
        assert_eq!(r_plain, r_colored);
    }

    #[test]
    fn dotnet_9_unindented_status_and_tab_separated_markdownlint_and_stylelint() {
        // .NET 9 Terminal Logger prints unindented `Restore complete (0.4s)` etc. at column 0.
        let dotnet_out = concat!(
            "Determining projects to restore...\n",
            "Restore complete (0.4s)\n",
            "  MyApp succeeded (1.2s) → bin/Debug/net9.0/MyApp.dll\n",
            "Build succeeded in 1.7s\n",
        );
        let clean = feed(dotnet_out, "").clean("dotnet build").unwrap();
        assert!(
            clean.contains("dotnet build: 0 findings") && clean.contains("Build succeeded in 1.7s"),
            "{clean}"
        );

        let dotnet_classic = concat!(
            "MSBuild version 17.12.0+1\n",
            "All projects are up-to-date for restore.\n",
            "0 Warning(s)\n",
            "0 Error(s)\n",
            "Build succeeded.\n",
            "Time Elapsed 00:00:01.02\n",
        );
        assert!(feed(dotnet_classic, "").clean("dotnet build").is_some());

        // Tab-separated markdownlint output groups identically to space-separated output.
        let md_out = concat!(
            "docs/guide.md:12:1\tMD013/line-length\tLine length [Expected: 80; Actual: 120]\n",
            "docs/guide.md:24:1\tMD013/line-length\tLine length [Expected: 80; Actual: 110]\n",
        );
        let (md_report, _) = feed(md_out, "").finish("markdownlint", 4096, None).unwrap();
        assert!(
            md_report.contains("error MD013/line-length ×2"),
            "{md_report}"
        );
        assert!(md_report.contains("docs/guide.md:12:1"), "{md_report}");

        // Tab-separated stylelint compact output groups identically to space-separated output.
        let css_out = concat!(
            "src/app.css:\tline\t5,\tcol\t3,\terror\t-\tUnexpected duplicate \"color\" (declaration-block-no-duplicate-properties)\n",
            "src/nav.css:\tline\t9,\tcol\t1,\terror\t-\tUnexpected duplicate \"color\" (declaration-block-no-duplicate-properties)\n",
        );
        let (css_report, _) = feed(css_out, "").finish("stylelint", 4096, None).unwrap();
        assert!(
            css_report.contains("error declaration-block-no-duplicate-properties ×2"),
            "{css_report}"
        );
        assert!(css_report.contains("src/app.css:5:3"), "{css_report}");
    }

    #[test]
    fn tflint_default_and_compact_formats_group_by_rule() {
        let default_out = "\
5 issue(s) found:

Warning: `t2.micro` is not a valid instance type (aws_instance_invalid_type)

  on main.tf line 4:
   4:   instance_type = \"t2.micro\"

Reference: https://github.com/terraform-linters/tflint-ruleset-aws/blob/v0.21.1/docs/rules/aws_instance_invalid_type.md

Warning: `m4.bad` is not a valid instance type (aws_instance_invalid_type)

  on modules/web/main.tf line 18:
  18:   instance_type = \"m4.bad\"

Reference: https://github.com/terraform-linters/tflint-ruleset-aws/blob/v0.21.1/docs/rules/aws_instance_invalid_type.md

Error: Missing version constraint for provider \"aws\" in `required_providers` (terraform_required_providers)

  on versions.tf line 1:
   1: resource \"aws_instance\" \"web\" {

Reference: https://github.com/terraform-linters/tflint-ruleset-terraform/blob/v0.5.0/docs/rules/terraform_required_providers.md

Error: Missing version constraint for provider \"random\" in `required_providers` (terraform_required_providers)

  on modules/web/versions.tf line 3:
   3: resource \"random_id\" \"suffix\" {

Reference: https://github.com/terraform-linters/tflint-ruleset-terraform/blob/v0.5.0/docs/rules/terraform_required_providers.md

Notice: Module source \"github.com/foo/bar\" uses a default branch as ref (terraform_module_pinned_source)

  on modules.tf line 12:
  12:   source = \"github.com/foo/bar\"
";
        let (report, _) = feed(default_out, "").finish("tflint", 4096, None).unwrap();
        assert!(
            report.len() < default_out.len(),
            "expected byte reduction: {} >= {}",
            report.len(),
            default_out.len()
        );
        assert!(
            report
                .contains("tflint: 5 finding(s), 2 error(s), 3 warning(s) · 3 rule(s) · 5 file(s)"),
            "{report}"
        );
        // Errors precede warnings/notices.
        let err_pos = report
            .find("error terraform_required_providers ×2")
            .expect(&report);
        let warn_pos = report
            .find("warning aws_instance_invalid_type ×2")
            .expect(&report);
        assert!(err_pos < warn_pos, "{report}");
        assert!(
            report.contains("modules/web/versions.tf:3, versions.tf:1 [stdout:17-22]"),
            "{report}"
        );
        assert!(
            report.contains("main.tf:4, modules/web/main.tf:18 [stdout:3-8]"),
            "{report}"
        );
        assert!(
            report.contains("warning terraform_module_pinned_source ×1"),
            "{report}"
        );
        assert!(report.contains("modules.tf:12 [stdout:31-34]"), "{report}");
        assert!(report.contains("5 issue(s) found: [stdout:1]"), "{report}");

        let compact_out = "\
6 issue(s) found:

main.tf:4:19: Warning - `t2.micro` is not a valid instance type (aws_instance_invalid_type)
modules/web/main.tf:18:19: Warning - `m4.bad` is not a valid instance type (aws_instance_invalid_type)
modules/worker/main.tf:24:19: Warning - `m4.bad` is not a valid instance type (aws_instance_invalid_type)
versions.tf:1:1: Error - Missing version constraint for provider \"aws\" in `required_providers` (terraform_required_providers)
modules/web/versions.tf:1:1: Error - Missing version constraint for provider \"aws\" in `required_providers` (terraform_required_providers)
modules.tf:12:12: Notice - Module source \"github.com/foo/bar\" uses a default branch as ref (terraform_module_pinned_source)
";
        let (compact_report, _) = feed(compact_out, "").finish("tflint", 4096, None).unwrap();
        assert!(
            compact_report.len() < compact_out.len(),
            "expected compact byte reduction: {} >= {}",
            compact_report.len(),
            compact_out.len()
        );
        assert!(
            compact_report
                .contains("tflint: 6 finding(s), 2 error(s), 4 warning(s) · 3 rule(s) · 6 file(s)"),
            "{compact_report}"
        );
        assert!(
            compact_report.contains("error terraform_required_providers ×2"),
            "{compact_report}"
        );
        assert!(
            compact_report.contains("warning aws_instance_invalid_type ×3"),
            "{compact_report}"
        );
        assert!(
            compact_report.contains(
                "main.tf:4:19, modules/web/main.tf:18:19, modules/worker/main.tf:24:19 [stdout:3-3]"
            ),
            "{compact_report}"
        );
        assert!(
            compact_report.contains("warning terraform_module_pinned_source ×1"),
            "{compact_report}"
        );

        // Clean `0 issue(s) found:` summary vs fail-closed on non-tflint warning prose.
        let clean = feed("0 issue(s) found:\n", "").clean("tflint").unwrap();
        assert!(clean.contains("tflint: 0 findings"), "{clean}");
        assert_eq!(
            feed("Warning: unrelated prose without location\nNext line\n", "").clean("tflint"),
            None
        );
        assert!(
            feed("Warning: unrelated prose without location\nNext line\n", "")
                .finish("tflint", 4096, None)
                .is_none()
        );
    }

    #[test]
    fn bandit_groups_by_rule_preserves_severity_and_metrics() {
        let out = "\
Run started:2026-12-27 05:00:00.123456

Test results:
>> Issue: [B101:assert_used] Use of assert detected. The enclosed code will be removed when compiling to optimised byte code.
   Severity: Low   Confidence: High
   CWE: CWE-703 (https://cwe.mitre.org/data/definitions/703.html)
   Location: src/auth.py:42:4
   More Info: https://bandit.readthedocs.io/en/1.7.9/plugins/b101_assert_used.html
41\tdef check_token(tok):
42\t    assert tok is not None
43\t    return True

--------------------------------------------------
>> Issue: [B101:assert_used] Use of assert detected. The enclosed code will be removed when compiling to optimised byte code.
   Severity: Low   Confidence: High
   CWE: CWE-703 (https://cwe.mitre.org/data/definitions/703.html)
   More Info: https://bandit.readthedocs.io/en/1.7.9/plugins/b101_assert_used.html
   Location: src/auth.py:58:4
57\tdef check_role(role):
58\t    assert role in ALLOWED

--------------------------------------------------
>> Issue: [B602:subprocess_popen_with_shell_equals_true] subprocess call with shell=True identified, security issue.
   Severity: High   Confidence: High
   CWE: CWE-78 (https://cwe.mitre.org/data/definitions/78.html)
   Location: src/runner.py:18:4
   More Info: https://bandit.readthedocs.io/en/1.7.9/plugins/b602_subprocess_popen_with_shell_equals_true.html
17\tdef exec_cmd(cmd):
18\t    return subprocess.Popen(cmd, shell=True)

--------------------------------------------------
>> Issue: [B602:subprocess_popen_with_shell_equals_true] subprocess call with shell=True identified, security issue.
   Severity: High   Confidence: High
   CWE: CWE-78 (https://cwe.mitre.org/data/definitions/78.html)
   Location: src/deploy.py:91:8
   More Info: https://bandit.readthedocs.io/en/1.7.9/plugins/b602_subprocess_popen_with_shell_equals_true.html
90\tdef run_hook(script):
91\t    subprocess.Popen(script, shell=True)

--------------------------------------------------
>> Issue: [B105:hardcoded_password_string] Possible hardcoded password: 'dev-secret'
   Severity: Medium   Confidence: Medium
   CWE: CWE-259 (https://cwe.mitre.org/data/definitions/259.html)
   Location: src/config.py:12:15
   More Info: https://bandit.readthedocs.io/en/1.7.9/plugins/b105_hardcoded_password_string.html
12\tAPI_SECRET = 'dev-secret'

--------------------------------------------------

Code scanned:
\tTotal lines of code: 482
\tTotal lines skipped (#nosec): 2
\tTotal potential issues skipped due to specifically being disabled (e.g., #nosec BXXX): 0

Run metrics:
\tTotal issues (by severity):
\t\tUndefined: 0
\t\tLow: 2
\t\tMedium: 1
\t\tHigh: 2
\tTotal issues (by confidence):
\t\tUndefined: 0
\t\tLow: 0
\t\tMedium: 1
\t\tHigh: 4
Files skipped (0):
";
        let (report, _) = feed(out, "").finish("bandit", 4096, None).unwrap();
        assert!(
            report.len() < out.len(),
            "expected byte reduction: {} >= {}",
            report.len(),
            out.len()
        );
        assert!(
            report
                .contains("bandit: 5 finding(s), 2 error(s), 3 warning(s) · 3 rule(s) · 4 file(s)"),
            "{report}"
        );
        // High severity findings sort first as errors and preserve High/Medium/Low labels.
        let high_pos = report
            .find("error B602:subprocess_popen_with_shell_equals_true ×2  [High]")
            .expect(&report);
        let low_pos = report
            .find("warning B101:assert_used ×2  [Low]")
            .expect(&report);
        let med_pos = report
            .find("warning B105:hardcoded_password_string ×1  [Medium]")
            .expect(&report);
        assert!(high_pos < low_pos && high_pos < med_pos, "{report}");
        assert!(
            report.contains("src/deploy.py:91:8, src/runner.py:18:4 [stdout:23-29]"),
            "{report}"
        );
        assert!(
            report.contains("src/auth.py:42:4, 58:4 [stdout:4-11]"),
            "{report}"
        );
        assert!(
            report.contains("Code scanned: Total lines of code: 482"),
            "{report}"
        );
        assert!(
            report.contains("Total issues (by severity): High: 2, Medium: 1, Low: 2"),
            "{report}"
        );
        assert!(
            !report.contains("other line(s)"),
            "unexpected other summary:\n{report}"
        );

        // Clean Bandit run collapses cleanly; nonzero severity without findings fails closed.
        let clean_out = "\
Run started:2026-12-27 05:00:00.123456

Test results:
\tNo issues identified.

Code scanned:
\tTotal lines of code: 482
\tTotal lines skipped (#nosec): 0
\tTotal potential issues skipped due to specifically being disabled (e.g., #nosec BXXX): 0

Run metrics:
\tTotal issues (by severity):
\t\tUndefined: 0
\t\tLow: 0
\t\tMedium: 0
\t\tHigh: 0
\tTotal issues (by confidence):
\t\tUndefined: 0
\t\tLow: 0
\t\tMedium: 0
\t\tHigh: 0
Files skipped (0):
";
        let clean = feed(clean_out, "[main]\tINFO\tprofile include tests: None\n")
            .clean("bandit")
            .unwrap();
        assert!(
            clean.contains("bandit: 0 findings") && clean.contains("No issues identified."),
            "{clean}"
        );
        assert_eq!(
            feed("Run started:2026-12-27 05:00:00.123456\n", "").clean("bandit"),
            None
        );
    }

    #[test]
    fn semgrep_arrow_and_plain_formats_group_by_rule_and_split_snippets() {
        let arrow_out = "\
┌──── ○○○ ────┐
│ Scan Status │
└─────────────┘
  Scanning 42 files tracked by git with 128 Code rules:

┌─────────────────┐
│ 5 Code Findings │
└─────────────────┘

    src/api/auth.py
   ❯❯❱ python.lang.security.audit.hardcoded-jwt-secret
        Hardcoded JWT secret detected.
        Details: https://sg.run/1234

         14┆ SECRET = \"hardcoded\"
          ⋮┆----------------------------------------
         28┆ BACKUP_SECRET = \"also-hardcoded\"

    ❯❱ python.lang.security.audit.eval-detected
        Detected the use of eval(). eval() can be dangerous if used to evaluate dynamic content.
        Details: https://sg.run/abcd

         42┆ result = eval(user_input)

    src/web/views.py
     ❱ python.flask.security.audit.xss.template-string
        Unescaped template string in Flask response.
        Details: https://sg.run/wxyz

         19┆ return render_template_string(user_html)

    src/api/tokens.py
   ❯❯❱ python.lang.security.audit.hardcoded-jwt-secret
        Hardcoded JWT secret detected.
        Details: https://sg.run/1234

          7┆ SIGNING_KEY = \"dev-key\"

┌──────────────┐
│ Scan Summary │
└──────────────┘
✅ Scan completed successfully.
 • Findings: 5 (3 blocking)
 • Rules run: 128
 • Targets scanned: 42
 • Parsed lines: ~100.0%
Ran 128 rules on 42 files: 5 findings.
";
        let (report, _) = feed(arrow_out, "")
            .finish("semgrep scan", 4096, None)
            .unwrap();
        assert!(
            report.len() < arrow_out.len(),
            "expected byte reduction: {} >= {}",
            report.len(),
            arrow_out.len()
        );
        assert!(
            report.contains(
                "semgrep scan: 5 finding(s), 3 error(s), 2 warning(s) · 3 rule(s) · 3 file(s)"
            ),
            "{report}"
        );
        assert!(
            report.contains("error python.lang.security.audit.hardcoded-jwt-secret ×3"),
            "{report}"
        );
        assert!(
            report.contains("src/api/auth.py:14, 28, src/api/tokens.py:7 [stdout:11-15]"),
            "{report}"
        );
        assert!(
            report.contains("warning python.lang.security.audit.eval-detected ×1"),
            "{report}"
        );
        assert!(
            report.contains("src/api/auth.py:42 [stdout:19-23]"),
            "{report}"
        );
        assert!(
            report.contains("warning python.flask.security.audit.xss.template-string ×1"),
            "{report}"
        );
        assert!(
            report.contains("src/web/views.py:19 [stdout:26-30]"),
            "{report}"
        );
        assert!(report.contains("• Findings: 5 (3 blocking)"), "{report}");
        assert!(
            report.contains("Ran 128 rules on 42 files: 5 findings."),
            "{report}"
        );

        // Plain indented rule ID without arrow prefixes.
        let plain_out = "\
  src/api/auth.py
    python.lang.security.audit.hardcoded-jwt-secret
      Hardcoded JWT secret detected.
      Details: https://sg.run/1234

       14┆ SECRET = \"hardcoded\"

  src/api/tokens.py
    python.lang.security.audit.hardcoded-jwt-secret
      Hardcoded JWT secret detected.
      Details: https://sg.run/1234

       22┆ TOKEN_SECRET = \"hardcoded\"
";
        let (plain_report, _) = feed(plain_out, "").finish("semgrep", 4096, None).unwrap();
        assert!(
            plain_report.len() < plain_out.len(),
            "expected plain byte reduction: {} >= {}",
            plain_report.len(),
            plain_out.len()
        );
        assert!(
            plain_report.contains("warning python.lang.security.audit.hardcoded-jwt-secret ×2"),
            "{plain_report}"
        );
        assert!(
            plain_report.contains("src/api/auth.py:14, src/api/tokens.py:22 [stdout:2-6]"),
            "{plain_report}"
        );

        // Clean Semgrep output collapses; nonzero findings box without parsed snippets fails closed.
        let clean_out = "\
┌──── ○○○ ────┐
│ Scan Status │
└─────────────┘
  Scanning 42 files tracked by git with 128 Code rules:

┌──────────────┐
│ Scan Summary │
└──────────────┘
✅ Scan completed successfully.
 • Findings: 0 (0 blocking)
 • Rules run: 128
 • Targets scanned: 42
 • Parsed lines: ~100.0%
Ran 128 rules on 42 files: 0 findings.
";
        let clean = feed(clean_out, "").clean("semgrep scan").unwrap();
        assert!(
            clean.contains("semgrep scan: 0 findings")
                && clean.contains("Ran 128 rules on 42 files: 0 findings."),
            "{clean}"
        );
        let unparsed_findings = "\
┌─────────────────┐
│ 2 Code Findings │
└─────────────────┘
Ran 128 rules on 42 files: 2 findings.
";
        assert_eq!(feed(unparsed_findings, "").clean("semgrep scan"), None);
        assert!(
            feed(unparsed_findings, "")
                .finish("semgrep scan", 4096, None)
                .is_none()
        );
    }

    #[test]
    fn helm_lint_groups_by_severity_kind_and_preserves_chart_locations() {
        let out = "\
==> Linting ./charts/api
[INFO] Chart.yaml: icon is recommended
[WARNING] templates/deployment.yaml: object name does not conform to Kubernetes naming requirements
[WARNING] templates/cronjob.yaml: object name does not conform to Kubernetes naming requirements
[ERROR] templates/service.yaml: parse error at (api/templates/service.yaml:12): unclosed action
[ERROR] templates/: template: api/templates/configmap.yaml:24:15: executing \"api/templates/configmap.yaml\" at <.Values.db.host>: nil pointer evaluating interface {}.host

==> Linting ./charts/worker
[INFO] Chart.yaml: icon is recommended
[WARNING] templates/deployment.yaml: object name does not conform to Kubernetes naming requirements
[WARNING] templates/job.yaml: object name does not conform to Kubernetes naming requirements
[ERROR] templates/ingress.yaml: parse error at (worker/templates/ingress.yaml:8): unclosed action

==> Linting ./charts/billing
[INFO] Chart.yaml: icon is recommended
[WARNING] templates/deployment.yaml: object name does not conform to Kubernetes naming requirements
[WARNING] templates/hpa.yaml: object name does not conform to Kubernetes naming requirements
[ERROR] templates/service.yaml: parse error at (billing/templates/service.yaml:19): unclosed action

3 chart(s) linted, 3 chart(s) failed
";
        let (report, _) = feed(out, "").finish("helm lint", 4096, None).unwrap();
        assert!(
            report.len() < out.len(),
            "expected byte reduction: {} >= {}",
            report.len(),
            out.len()
        );
        assert!(
            report.contains(
                "helm lint: 13 finding(s), 4 error(s), 9 warning(s) · 4 rule(s) · 13 file(s)"
            ),
            "{report}"
        );
        assert!(report.contains("error [ERROR] parse-error ×3"), "{report}");
        assert!(
            report.contains(
                "charts/api/templates/service.yaml:12, charts/billing/templates/service.yaml:19, charts/worker/templates/ingress.yaml:8 [stdout:5-5]"
            ),
            "{report}"
        );
        assert!(
            report.contains("error [ERROR] template-error ×1"),
            "{report}"
        );
        assert!(
            report.contains("charts/api/templates/configmap.yaml:24:15 [stdout:6-6]"),
            "{report}"
        );
        assert!(
            report.contains("warning [WARNING] k8s-naming ×6"),
            "{report}"
        );
        assert!(report.contains("+2 more [stdout:3-3]"), "{report}");
        assert!(
            report.contains("warning [INFO] icon-recommended ×3"),
            "{report}"
        );
        assert!(
            report.contains(
                "charts/api/Chart.yaml, charts/billing/Chart.yaml, charts/worker/Chart.yaml [stdout:2-2]"
            ),
            "{report}"
        );
        assert!(
            report.contains("3 chart(s) linted, 3 chart(s) failed [stdout:20]"),
            "{report}"
        );

        // Clean `helm lint` summary vs fail-closed when charts failed without findings.
        let clean_out = "==> Linting ./charts/api\n\n1 chart(s) linted, 0 chart(s) failed\n";
        let clean = feed(clean_out, "").clean("helm lint").unwrap();
        assert!(
            clean.contains("helm lint: 0 findings")
                && clean.contains("1 chart(s) linted, 0 chart(s) failed"),
            "{clean}"
        );
        assert_eq!(
            feed(
                "==> Linting ./charts/api\n1 chart(s) linted, 1 chart(s) failed\n",
                ""
            )
            .clean("helm lint"),
            None
        );
    }

    #[test]
    fn cargo_deny_check_groups_codespan_blocks_and_preserves_summary() {
        let err = "\
error[unlicensed]: failed to satisfy license requirements
   ┌─ Cargo.toml:14:1
   │
14 │ foo = \"1.0\"
   │ ─── license expression was not encountered
   │
   = foo v1.0.0
     └── app v0.1.0

error[unlicensed]: failed to satisfy license requirements
   ┌─ Cargo.toml:22:1
   │
22 │ bar = \"2.0\"
   │ ─── license expression was not encountered
   │
   = bar v2.0.0
     └── app v0.1.0

error[RUSTSEC-2023-0071]: Marvin Attack: potential key recovery through timing sidechannels
   ┌─ /repo/Cargo.lock:812:1
   │
812 │ rsa 0.9.2 registry+https://github.com/rust-lang/crates.io-index
    │ ━━━━━━━━━ security vulnerability detected
    │
    ├ ID: RUSTSEC-2023-0071
    ├ Advisory: https://rustsec.org/advisories/RUSTSEC-2023-0071

warning[duplicate]: found 2 duplicate entries for crate 'syn'
   ┌─ /repo/Cargo.lock:412:1
   │
412 │ syn 1.0.109 registry+https://github.com/rust-lang/crates.io-index
    │ ━━━ lock entries

warning[duplicate]: found 2 duplicate entries for crate 'hashbrown'
   ┌─ /repo/Cargo.lock:520:1
   │
520 │ hashbrown 0.14.5 registry+https://github.com/rust-lang/crates.io-index
    │ ━━━ lock entries

advisories FAILED, bans ok, licenses FAILED, sources ok
";
        let (report, _) = feed("", err).finish("cargo deny", 4096, None).unwrap();
        assert!(
            report.len() < err.len(),
            "expected byte reduction: {} >= {}",
            report.len(),
            err.len()
        );
        assert!(
            report.contains(
                "cargo deny: 5 finding(s), 3 error(s), 2 warning(s) · 3 rule(s) · 2 file(s)"
            ),
            "{report}"
        );
        assert!(report.contains("error unlicensed ×2"), "{report}");
        assert!(
            report.contains("Cargo.toml:14:1, 22:1 [stderr:1-8]"),
            "{report}"
        );
        assert!(report.contains("error RUSTSEC-2023-0071 ×1"), "{report}");
        assert!(
            report.contains("Cargo.lock:812:1 [stderr:19-26]"),
            "{report}"
        );
        assert!(report.contains("warning duplicate ×2"), "{report}");
        assert!(
            report.contains("Cargo.lock:412:1, 520:1 [stderr:28-32]"),
            "{report}"
        );
        assert!(
            report.contains("advisories FAILED, bans ok, licenses FAILED, sources ok [stderr:40]"),
            "{report}"
        );

        // Clean `cargo deny check` collapses; `FAILED` without findings fails closed.
        let clean = feed("", "advisories ok, bans ok, licenses ok, sources ok\n")
            .clean("cargo deny")
            .unwrap();
        assert!(
            clean.contains("cargo deny: 0 findings")
                && clean.contains("advisories ok, bans ok, licenses ok, sources ok"),
            "{clean}"
        );
        assert_eq!(
            feed("", "advisories FAILED, bans ok, licenses ok, sources ok\n").clean("cargo deny"),
            None
        );
        assert!(
            feed("", "advisories FAILED, bans ok, licenses ok, sources ok\n")
                .finish("cargo deny", 4096, None)
                .is_none()
        );
    }

    #[test]
    fn oxlint_modern_graphical_ascii_and_clean_runs() {
        let out = "\
  × typescript-eslint(no-explicit-any): Unexpected `any`. Specify a different type.
   ╭─[src/api.ts:14:20]
 13 │ export function parse(
 14 │   payload: any,
    ·            ───
 15 │ ): void {}
    ╰────
  help: Use `unknown` instead.

  × typescript-eslint(no-explicit-any): Unexpected `any`. Specify a different type.
   ╭─[src/client.ts:28:12]
 27 │ export function send(
 28 │   body: any,
    ·         ───
 29 │ ): void {}
    ╰────

  ⚠ eslint(no-unused-vars): Variable 'unused' is declared but never used.
   ╭─[src/app.ts:9:7]
  8 │ const ok = 1;
  9 │ const unused = 2;
    ·       ──────
 10 │ export default ok;
    ╰────

  ⚠ eslint(no-unused-vars): Variable 'tmp' is declared but never used.
   ╭─[src/util.ts:4:7]
  3 │ export function f() {
  4 │   const tmp = 1;
    ·         ───
  5 │ }
    ╰────

  x react-hooks(exhaustive-deps): React Hook useEffect has a missing dependency.
   ,-[src/App.tsx:22:6]
 22 |   }, []);
    `----

Found 2 warnings and 3 errors.
Finished in 11ms on 84 files with 92 rules using 8 threads.
";
        let (report, _) = feed(out, "").finish("oxlint", 4096, None).unwrap();
        eprintln!(
            "metric: oxlint: {} -> {} bytes ({:.1}% cut)",
            out.len(),
            report.len(),
            100.0 * (1.0 - report.len() as f64 / out.len() as f64)
        );
        assert!(
            report.len() < out.len(),
            "expected byte reduction: {} >= {}",
            report.len(),
            out.len()
        );
        assert!(
            report
                .contains("oxlint: 5 finding(s), 3 error(s), 2 warning(s) · 3 rule(s) · 5 file(s)"),
            "{report}"
        );
        assert!(
            report.contains("error typescript-eslint(no-explicit-any) ×2"),
            "{report}"
        );
        assert!(
            report.contains("src/api.ts:14:20, src/client.ts:28:12 [stdout:1-8]"),
            "{report}"
        );
        assert!(
            report.contains("error react-hooks(exhaustive-deps) ×1"),
            "{report}"
        );
        assert!(
            report.contains("src/App.tsx:22:6 [stdout:34-37]"),
            "{report}"
        );
        assert!(
            report.contains("warning eslint(no-unused-vars) ×2"),
            "{report}"
        );
        assert!(
            report.contains("src/app.ts:9:7, src/util.ts:4:7 [stdout:18-24]"),
            "{report}"
        );
        assert!(
            report.contains("Found 2 warnings and 3 errors. [stdout:39]"),
            "{report}"
        );
        // `Finished in ...` must not be swallowed into the last finding's excerpt.
        assert!(!report.contains("Finished in 11ms"), "{report}");

        // Clean `oxlint` run collapses into a one-line summary.
        let clean_out = "\
Found 0 warnings and 0 errors.
Finished in 8ms on 120 files with 95 rules using 8 threads.
";
        let clean = feed(clean_out, "").clean("oxlint").unwrap();
        assert!(
            clean.contains("oxlint: 0 findings") && clean.contains("Finished in 8ms on 120 files"),
            "{clean}"
        );
    }

    #[test]
    fn trivy_fs_table_and_config_blocks_pin_critical_high_and_strip_borders() {
        let vuln_out = "\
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
        let (report, _) = feed(vuln_out, "").finish("trivy fs", 4096, None).unwrap();
        eprintln!(
            "metric: trivy fs: {} -> {} bytes ({:.1}% cut)",
            vuln_out.len(),
            report.len(),
            100.0 * (1.0 - report.len() as f64 / vuln_out.len() as f64)
        );
        assert!(
            report.len() * 3 < vuln_out.len(),
            "expected >65% byte cut: raw={} compact={}\n{report}",
            vuln_out.len(),
            report.len()
        );
        // Box borders and AVD URLs are stripped completely.
        assert!(!report.contains('┌') && !report.contains('│'), "{report}");
        assert!(!report.contains("https://avd.aquasec.com"), "{report}");
        assert!(
            report.contains(
                "trivy fs: 6 finding(s), 4 error(s), 2 warning(s) · 5 rule(s) · 2 file(s)"
            ),
            "{report}"
        );
        // CRITICAL MUST be pinned strictly ahead of HIGH (even though CVE-2021-23337 has ×2!),
        // and HIGH strictly ahead of MEDIUM and LOW!
        let crit_pos = report
            .find("error CVE-2023-45857 ×1  [CRITICAL]")
            .expect(&report);
        let high_pos = report
            .find("error CVE-2021-23337 ×2  [HIGH]")
            .expect(&report);
        let med_pos = report
            .find("warning CVE-2024-29041 ×1  [MEDIUM]")
            .expect(&report);
        let low_pos = report
            .find("warning CVE-2021-44906 ×1  [LOW]")
            .expect(&report);
        assert!(
            crit_pos < high_pos && high_pos < med_pos && med_pos < low_pos,
            "wrong severity ordering:\n{report}"
        );
        // Wrapped version & title merged cleanly; exact row line links preserved.
        assert!(
            report.contains(
                "axios 0.27.2->1.6.0, 0.28.0: axios: CSRF vulnerability exposing XSRF-TOKEN header"
            ),
            "{report}"
        );
        assert!(report.contains("[stdout:21-23]"), "{report}");
        assert!(
            report.contains(
                "lodash 4.17.15->4.17.21 (api/package-lock.json), lodash 4.17.15->4.17.21 (web/package-lock.json) [stdout:12-13]"
            ),
            "{report}"
        );

        // `trivy config` + secret block (NEVER leaks secret snippet line!).
        let fake_secret = ["AWS_ACCESS_", "KEY_ID=AKIA", "FAKE1234567890"].concat();
        let config_out = format!(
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
   4 [ {fake_secret}
─────────────────────────────
"
        );
        let (cfg_report, _) = feed(&config_out, "")
            .finish("trivy config", 4096, None)
            .unwrap();
        eprintln!(
            "metric: trivy config: {} -> {} bytes ({:.1}% cut)",
            config_out.len(),
            cfg_report.len(),
            100.0 * (1.0 - cfg_report.len() as f64 / config_out.len() as f64)
        );
        assert!(
            cfg_report.len() * 3 < config_out.len(),
            "expected >65% byte cut: raw={} compact={}\n{cfg_report}",
            config_out.len(),
            cfg_report.len()
        );
        let c_pos = cfg_report
            .find("error AVD-AWS-0086 ×1  [CRITICAL]")
            .expect(&cfg_report);
        let h_pos = cfg_report
            .find("error DS002 ×1  [HIGH]")
            .expect(&cfg_report);
        let m_pos = cfg_report
            .find("warning DS026 ×1  [MEDIUM]")
            .expect(&cfg_report);
        assert!(c_pos < h_pos && h_pos < m_pos, "{cfg_report}");
        assert!(
            cfg_report.contains("infra/storage.tf:12-24 [stdout:"),
            "{cfg_report}"
        );
        assert!(
            cfg_report.contains("Dockerfile:1-18 [stdout:"),
            "{cfg_report}"
        );
        assert!(
            cfg_report.contains("error aws-access-key-id ×1  [HIGH]"),
            "{cfg_report}"
        );
        assert!(cfg_report.contains("config.env:4 [stdout:"), "{cfg_report}");
        // Security: secret snippet line MUST NEVER appear in output!
        assert!(
            !cfg_report.contains(&fake_secret),
            "leaked secret:\n{cfg_report}"
        );

        // Clean `trivy fs` run collapses cleanly.
        let clean_trivy = "\
2026-12-27T09:00:00Z\tINFO\t[vuln] Vulnerability scanning is enabled
2026-12-27T09:00:01Z\tINFO\tNumber of language-specific files\tnum=1

Cargo.lock (cargo)
==================
Total: 0 (UNKNOWN: 0, LOW: 0, MEDIUM: 0, HIGH: 0, CRITICAL: 0)
";
        let clean = feed(clean_trivy, "").clean("trivy fs").unwrap();
        assert!(
            clean.contains("trivy fs: 0 findings") && clean.contains("Total: 0"),
            "{clean}"
        );
    }

    #[test]
    fn checkov_groups_by_ckv_rule_preserves_resources_ranges_and_summary() {
        let out = "\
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
        let (report, _) = feed(out, "").finish("checkov", 4096, None).unwrap();
        eprintln!(
            "metric: checkov: {} -> {} bytes ({:.1}% cut)",
            out.len(),
            report.len(),
            100.0 * (1.0 - report.len() as f64 / out.len() as f64)
        );
        assert!(
            report.len() * 2 < out.len(),
            "expected >50% byte cut: raw={} compact={}\n{report}",
            out.len(),
            report.len()
        );
        // PASSED check ignored; only the 3 failed checks counted.
        assert!(
            report.contains(
                "checkov: 4 finding(s), 4 error(s), 0 warning(s) · 3 rule(s) · 2 file(s)"
            ),
            "{report}"
        );
        assert!(
            report.contains("error CKV_AWS_18 ×2  Ensure the S3 bucket has access logging enabled"),
            "{report}"
        );
        assert!(
            report.contains(
                "aws_s3_bucket.logs (infra/s3.tf:1-14), aws_s3_bucket.assets (infra/s3.tf:16-28) [stdout:13-20]"
            ),
            "{report}"
        );
        assert!(report.contains("error CKV_AWS_20 ×1"), "{report}");
        assert!(
            report.contains("aws_s3_bucket_acl.public (infra/s3.tf:30-35) [stdout:30-33]"),
            "{report}"
        );
        assert!(
            report.contains("error CKV_K8S_43 ×1  Image should use digest"),
            "{report}"
        );
        assert!(
            report.contains("Deployment.default.api (k8s/deploy.yaml:1-42) [stdout:39-42]"),
            "{report}"
        );
        assert!(
            report.contains("Passed checks: 42, Failed checks: 4, Skipped checks: 1 [stdout:11]"),
            "{report}"
        );
        assert!(
            !report.contains("CKV_AWS_19"),
            "PASSED check must not be reported:\n{report}"
        );

        // Clean Checkov run collapses into 1 line.
        let clean_out = "\
       _               _
   ___| |__   ___  ___| | _______   __
  / __| '_ \\ / _ \\/ __| |/ / _ \\ \\ / /
 | (__| | | |  __/ (__|   < (_) \\ V /
  \\___|_| |_|\\___|\\___|_|\\_\\___/ \\_/

By Prisma Cloud | version: 3.2.142

terraform scan results:

Passed checks: 42, Failed checks: 0, Skipped checks: 0
";
        let clean = feed(clean_out, "").clean("checkov").unwrap();
        assert!(
            clean.contains("checkov: 0 findings") && clean.contains("Failed checks: 0"),
            "{clean}"
        );
    }

    #[test]
    fn detekt_groups_rulesets_and_one_line_diagnostics_with_line_links() {
        let out = "\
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
        let (report, _) = feed(out, "").finish("detekt", 4096, None).unwrap();
        eprintln!(
            "metric: detekt: {} -> {} bytes ({:.1}% cut)",
            out.len(),
            report.len(),
            100.0 * (1.0 - report.len() as f64 / out.len() as f64)
        );
        assert!(
            report.len() < out.len(),
            "expected byte reduction: raw={} compact={}\n{report}",
            out.len(),
            report.len()
        );
        assert!(
            report
                .contains("detekt: 7 finding(s), 2 error(s), 5 warning(s) · 3 rule(s) · 5 file(s)"),
            "{report}"
        );
        // `potential-bugs` sorts first as errors ahead of `style` and `complexity` warnings.
        let bug_pos = report
            .find("error potential-bugs/UnsafeCast ×2")
            .expect(&report);
        let style_pos = report.find("warning style/MagicNumber ×3").expect(&report);
        assert!(bug_pos < style_pos, "{report}");
        assert!(
            report.contains(
                "src/main/kotlin/com/acme/Codec.kt:44:9, src/main/kotlin/com/acme/Parser.kt:18:12 [stdout:2-2]"
            ),
            "{report}"
        );
        assert!(
            report.contains("src/main/kotlin/com/acme/Pricing.kt:19:21, 27:14, 35:18 [stdout:8-8]"),
            "{report}"
        );
        assert!(
            report.contains("warning complexity/LongMethod ×2"),
            "{report}"
        );
        assert!(
            report.contains("Overall debt: 45min [stdout:12]"),
            "{report}"
        );
        assert!(
            report.contains("Analysis failed with 7 weighted issues. [stdout:17]"),
            "{report}"
        );
        assert!(!report.contains("other line(s)"), "{report}");

        // Clean Detekt run collapses cleanly.
        let clean = feed("detekt finished in 1420 ms.\n", "")
            .clean("detekt")
            .unwrap();
        assert!(
            clean.contains("detekt: 0 findings") && clean.contains("detekt finished in 1420 ms."),
            "{clean}"
        );
    }

    #[test]
    fn gitleaks_groups_by_rule_links_lines_and_never_prints_raw_secrets() {
        let secret_aws = ["AKIA", "IOSFODNN7", "FAKEEXAMPLE"].concat();
        let secret_ghp = ["ghp_", "1234567890abcdef", "1234567890abcdef1234"].concat();
        let secret_ghp2 = ["ghp_", "fedcba0987654321", "fedcba09876543214321"].concat();
        let out = format!(
            "\
    ○
    │╲
    │ ○
    ○ ░
    ░    gitleaks

Finding:     AWS_KEY={secret_aws}
Secret:      {secret_aws}
RuleID:      aws-access-token
Entropy:     3.684184
File:        config/aws.env
Line:        12
Fingerprint: a1b2c3d4:config/aws.env:aws-access-token:12

Finding:     TOKEN={secret_ghp}
Secret:      {secret_ghp}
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

Finding:     BACKUP={secret_ghp2}
Secret:      {secret_ghp2}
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
        let (report, _) = feed(&out, "")
            .finish("gitleaks detect", 4096, None)
            .unwrap();
        eprintln!(
            "metric: gitleaks detect: {} -> {} bytes ({:.1}% cut)",
            out.len(),
            report.len(),
            100.0 * (1.0 - report.len() as f64 / out.len() as f64)
        );
        assert!(
            report.len() * 3 < out.len(),
            "expected >65% byte cut: raw={} compact={}\n{report}",
            out.len(),
            report.len()
        );
        assert!(
            report.contains(
                "gitleaks detect: 3 finding(s), 3 error(s), 0 warning(s) · 2 rule(s) · 3 file(s)"
            ),
            "{report}"
        );
        assert!(
            report.contains("error github-pat ×2  secret leak detected"),
            "{report}"
        );
        assert!(
            report.contains("scripts/deploy.sh:44, scripts/release.sh:19 [stdout:15-26]"),
            "{report}"
        );
        assert!(
            report.contains("error aws-access-token ×1  secret leak detected"),
            "{report}"
        );
        assert!(
            report.contains("config/aws.env:12 [stdout:7-13]"),
            "{report}"
        );
        assert!(
            report.contains("9:22AM WRN leaks found: 3 [stdout:38]"),
            "{report}"
        );

        // CRITICAL SECURITY INVARIANT: ZERO raw secret, Finding, or Commit Message text leaked!
        for forbidden in [
            secret_aws.as_str(),
            secret_ghp.as_str(),
            secret_ghp2.as_str(),
            "AWS_KEY=",
            "TOKEN=",
            "BACKUP=",
            "temp token commit",
        ] {
            assert!(
                !report.contains(forbidden),
                "gitleaks compactor MUST NEVER echo {forbidden:?}:\n{report}"
            );
        }

        // Clean gitleaks run collapses cleanly.
        let clean_out = "\
    ○
    │╲
    │ ○
    ○ ░
    ░    gitleaks

9:22AM INF 42 commits scanned.
9:22AM INF scan completed in 95ms
9:22AM INF no leaks found
";
        let clean = feed(clean_out, "").clean("gitleaks detect").unwrap();
        assert!(
            clean.contains("gitleaks detect: 0 findings") && clean.contains("no leaks found"),
            "{clean}"
        );

        // Non-verbose gitleaks leak warning (no parsed blocks) fails closed!
        let non_verbose = "9:22AM INF 42 commits scanned.\n9:22AM WRN leaks found: 2\n";
        assert_eq!(feed(non_verbose, "").clean("gitleaks detect"), None);
        assert!(
            feed(non_verbose, "")
                .finish("gitleaks detect", 4096, None)
                .is_none()
        );
    }

    #[test]
    fn biome_v2_groups_rules_sorts_severity_counts_fixable_unsafe_and_links_exact_lines() {
        let raw = "\
src/auth/login.ts:14:9 lint/correctness/noUnusedVariables  FIXABLE  ━━━━━━━━━━━

  ⚠ This variable session is unused.

    12 │ export function login(user: string) {
    13 │   const token = makeToken(user);
  > 14 │   const session = token.slice(0, 8);
       │         ^^^^^^^
    15 │   return token;
    16 │ }

  ℹ Unsafe fix: If this is intentional, prepend session with an underscore.

    14 │ - ··const·session·=·token.slice(0,·8);
    14 │ + ··const·_session·=·token.slice(0,·8);

src/auth/logout.ts:7:9 lint/correctness/noUnusedVariables  FIXABLE  ━━━━━━━━━━

  ⚠ This variable expired is unused.

  ℹ Unsafe fix: If this is intentional, prepend expired with an underscore.

src/api/client.ts:28:3 lint/style/useConst  FIXABLE  ━━━━━━━━━━━━━━━━━━━━━━━━━

  × This let declares a variable that is only assigned once.

    26 │ export function fetchUser(id: string) {
  > 28 │   let url = `/users/${id}`;
       │       ^^^

  ℹ Safe fix: Use const instead.

src/api/orders.ts:19:3 lint/style/useConst  FIXABLE  ━━━━━━━━━━━━━━━━━━━━━━━━━

  × This let declares a variable that is only assigned once.

  ℹ Safe fix: Use const instead.

src/api/billing.ts:44:3 lint/style/useConst  FIXABLE  ━━━━━━━━━━━━━━━━━━━━━━━━

  × This let declares a variable that is only assigned once.

  ℹ Safe fix: Use const instead.

src/api/types.ts:5:18 lint/suspicious/noExplicitAny ━━━━━━━━━━━━━━━━━━━━━━━━━━

  × Unexpected any. Specify a different type.

src/ui/Card.tsx format ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━

  × Formatter would have printed the following content:

    1 │ -export  const Card = () => null
    1 │ +export const Card = () => null;

src/ui/List.tsx:3:1 assist/source/organizeImports  FIXABLE  ━━━━━━━━━━━━━━━━━━

  ℹ The imports and exports are not sorted.

  ℹ Safe fix: Organize imports.

Checked 24 files in 14ms. No fixes applied.
Found 5 errors.
Found 2 warnings.
Found 1 info.
check ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━

  × Some errors were emitted while running checks.
";
        let mut lint = Lint::new(Path::new("/repo"));
        for (i, line) in raw.split_inclusive('\n').enumerate() {
            lint.observe(line, i + 1, Stream::Stdout);
        }
        let (report, _) = lint.finish("biome check", 4096, None).unwrap();
        assert!(
            report.len() < raw.len(),
            "expected byte reduction ({} vs {}):\n{report}",
            report.len(),
            raw.len()
        );
        // Header reports exact counts AND safe/unsafe fixable breakdown.
        assert!(
            report.starts_with(
                "biome check: 8 finding(s), 5 error(s), 3 warning(s) · 5 rule(s) · 8 file(s) · 6 fixable (4 safe, 2 unsafe)\n"
            ),
            "{report}"
        );
        // Errors sort before warnings, and warnings sort before info!
        let pos_use_const = report.find("error lint/style/useConst ×3").unwrap();
        let pos_format = report.find("error format ×1").unwrap();
        let pos_any = report
            .find("error lint/suspicious/noExplicitAny ×1")
            .unwrap();
        let pos_unused = report
            .find("warning lint/correctness/noUnusedVariables ×2")
            .unwrap();
        let pos_info = report
            .find("warning assist/source/organizeImports ×1")
            .unwrap();
        assert!(
            pos_use_const < pos_format
                && pos_format < pos_any
                && pos_any < pos_unused
                && pos_unused < pos_info,
            "{report}"
        );
        // Exact `[stdout:A-B]` pointers stop before trailing blank/footer lines!
        assert!(
            report.contains("src/auth/login.ts:14:9, src/auth/logout.ts:7:9 [stdout:1-15]"),
            "{report}"
        );
        assert!(
            report.contains("src/ui/Card.tsx [stdout:49-54]"),
            "{report}"
        );
        // Last diagnostic stops at line 60, NOT swallowing `Checked 24 files...` (line 62) or `check ━━━` (line 66)!
        assert!(
            report.contains("src/ui/List.tsx:3:1 [stdout:56-60]"),
            "{report}"
        );
        assert!(report.contains("Found 5 errors. [stdout:63]"), "{report}");
        assert!(report.contains("Found 2 warnings. [stdout:64]"), "{report}");
        assert!(report.contains("Found 1 info. [stdout:65]"), "{report}");
        assert!(
            !report.contains("Some errors were emitted"),
            "boilerplate footer should not leak into report:\n{report}"
        );

        // Clean `biome check` run collapses to a single status line.
        let mut clean = Lint::new(Path::new("/repo"));
        clean.observe(
            "Checked 42 files in 11ms. No fixes applied.\n",
            1,
            Stream::Stdout,
        );
        assert_eq!(
            clean.clean("biome check").as_deref(),
            Some(
                "biome check: 0 findings · 1 lint status line(s) [stdout:1-1] · Checked 42 files in 11ms. No fixes applied.\n"
            )
        );
    }

    #[test]
    fn rubocop_pins_fatals_and_errors_ahead_of_warnings_and_conventions_with_exact_spans() {
        let raw = "\
Inspecting 12 files
..C.C.W.E.F.

Offenses:

app/models/user.rb:12:5: C: [Correctable] Style/StringLiterals: Prefer single-quoted strings when you don't need string interpolation or special symbols.
    name = \"alice\"
           ^^^^^^^
app/models/order.rb:20:5: C: [Correctable] Style/StringLiterals: Prefer single-quoted strings when you don't need string interpolation or special symbols.
    code = \"USD\"
           ^^^^^
app/models/order.rb:31:3: C: [Corrected] Layout/TrailingWhitespace: Trailing whitespace detected.
  x = 1   
       ^^^
spec/features/login_spec.rb:18:5: C: RSpec/Capybara/FeatureMethods: Use `scenario` instead of `it`.
    it 'signs in' do
    ^^
Gemfile:4:1: C: [Correctable] Bundler/OrderedGems: Gems should be sorted in an alphabetical order within their section of the Gemfile.
gem 'rails'
^^^^^^^^^^^
app/services/metrics.rb:8:1: R: Metrics/AbcSize: Assignment Branch Condition size for run is too high. [<12, 20, 5> 23.85/17]
def run(items)
^^^^^^^^^^^^^^
app/models/user.rb:18:1: W: Lint/UselessAssignment: Useless assignment to variable - `tmp`.
tmp = 42
^^^
Rakefile:10:3: E: Lint/Syntax: unexpected token tEND
  end
  ^^^
app/services/billing.rb:88:1: F: Lint/CircularArgumentReference: Circular argument reference - `amount`.
def charge(amount = amount)
                    ^^^^^^

12 files inspected, 9 offenses detected, 3 offenses autocorrectable
";
        let mut lint = Lint::new(Path::new("/repo"));
        for (i, line) in raw.split_inclusive('\n').enumerate() {
            lint.observe(line, i + 1, Stream::Stdout);
        }
        let (report, _) = lint.finish("rubocop", 4096, None).unwrap();
        assert!(
            report.len() < raw.len(),
            "expected byte reduction ({} vs {}):\n{report}",
            report.len(),
            raw.len()
        );
        assert!(
            report.starts_with(
                "rubocop: 9 finding(s), 2 error(s), 7 warning(s) · 8 rule(s) · 7 file(s)\n"
            ),
            "{report}"
        );
        // Priority order: F (fatal) < E (error) < W (warning) < R (refactor) < C (convention/layout)!
        let p_fatal = report
            .find("error Lint/CircularArgumentReference ×1")
            .unwrap();
        let p_err = report.find("error Lint/Syntax ×1").unwrap();
        let p_warn = report.find("warning Lint/UselessAssignment ×1").unwrap();
        let p_ref = report.find("warning Metrics/AbcSize ×1").unwrap();
        let p_conv = report.find("warning Style/StringLiterals ×2").unwrap();
        let p_rspec = report
            .find("warning RSpec/Capybara/FeatureMethods ×1")
            .unwrap();
        let p_gem = report.find("warning Bundler/OrderedGems ×1").unwrap();
        assert!(
            p_fatal < p_err
                && p_err < p_warn
                && p_warn < p_ref
                && p_ref < p_conv
                && p_conv < p_rspec,
            "{report}"
        );
        assert!(p_ref < p_gem, "{report}");
        // Extensionless Gemfile & Rakefile + unindented column-1 snippets span exact `[stdout:A-B]`!
        assert!(report.contains("Gemfile:4:1 [stdout:18-20]"), "{report}");
        assert!(report.contains("Rakefile:10:3 [stdout:27-29]"), "{report}");
        assert!(
            report.contains("app/models/user.rb:18:1 [stdout:24-26]"),
            "{report}"
        );
        assert!(
            report.contains("app/models/order.rb:20:5, app/models/user.rb:12:5 [stdout:6-8]"),
            "{report}"
        );
        assert!(
            report.contains("12 files inspected, 9 offenses detected, 3 offenses autocorrectable"),
            "{report}"
        );

        // `--format simple` works too.
        let simple = "\
== app/models/user.rb ==
C: 12:  5: [Correctable] Style/StringLiterals: Prefer single-quoted strings.
E: 20:  1: Lint/Syntax: unexpected token tEND

1 file inspected, 2 offenses detected
";
        let mut s_lint = Lint::new(Path::new("/repo"));
        for (i, line) in simple.split_inclusive('\n').enumerate() {
            s_lint.observe(line, i + 1, Stream::Stdout);
        }
        let (s_report, _) = s_lint.finish("rubocop", 4096, None).unwrap();
        let pe = s_report.find("error Lint/Syntax ×1").unwrap();
        let pc = s_report.find("warning Style/StringLiterals ×1").unwrap();
        assert!(pe < pc, "{s_report}");
        assert!(
            s_report.contains("app/models/user.rb:20:1 [stdout:3-3]"),
            "{s_report}"
        );

        // Clean RuboCop run collapses via `clean()`.
        let clean_raw = "\
Inspecting 12 files
............

12 files inspected, no offenses detected
";
        let mut clean = Lint::new(Path::new("/repo"));
        for (i, line) in clean_raw.split_inclusive('\n').enumerate() {
            clean.observe(line, i + 1, Stream::Stdout);
        }
        assert_eq!(
            clean.clean("rubocop").as_deref(),
            Some(
                "rubocop: 0 findings · 3 lint status line(s) [stdout:1-4] · 12 files inspected, no offenses detected\n"
            )
        );
    }

    #[test]
    fn hadolint_groups_dl_and_sc_rules_with_severity_sorting_and_exact_pointers() {
        let raw = "\
Dockerfile:4 DL3009 style: Delete the apt-get lists after installing something
Dockerfile:8 DL3059 info: Multiple consecutive `RUN` instructions. Consider consolidation.
Dockerfile:12 DL3008 warning: Pin versions in apt get install. Instead of `apt-get install <package>` use `apt-get install <package>=<version>`
Dockerfile:15 SC2086 warning: Double quote to prevent globbing and word splitting.
Dockerfile:19 DL3008 warning: Pin versions in apt get install. Instead of `apt-get install <package>` use `apt-get install <package>=<version>`
docker/api.Dockerfile:6 DL3008 warning: Pin versions in apt get install. Instead of `apt-get install <package>` use `apt-get install <package>=<version>`
docker/api.Dockerfile:11 DL3020 error: Use COPY instead of ADD for files and folders
docker/api.Dockerfile:14 SC2086 warning: Double quote to prevent globbing and word splitting.
Containerfile:7 DL3059 info: Multiple consecutive `RUN` instructions. Consider consolidation.
Containerfile:9 DL3009 style: Delete the apt-get lists after installing something
";
        let mut lint = Lint::new(Path::new("/repo"));
        for (i, line) in raw.split_inclusive('\n').enumerate() {
            lint.observe(line, i + 1, Stream::Stdout);
        }
        let (report, _) = lint.finish("hadolint", 4096, None).unwrap();
        assert!(
            report.len() < raw.len(),
            "expected byte reduction ({} vs {}):\n{report}",
            report.len(),
            raw.len()
        );
        assert!(
            report.starts_with(
                "hadolint: 10 finding(s), 1 error(s), 9 warning(s) · 5 rule(s) · 3 file(s)\n"
            ),
            "{report}"
        );
        // Priority order: error (DL3020) < warning (DL3008, SC2086) < info (DL3059) < style (DL3009)!
        let p_err = report.find("error DL3020 ×1").unwrap();
        let p_dl3008 = report.find("warning DL3008 ×3").unwrap();
        let p_sc2086 = report.find("warning SC2086 ×2").unwrap();
        let p_info = report.find("warning DL3059 ×2").unwrap();
        let p_style = report.find("warning DL3009 ×2").unwrap();
        assert!(
            p_err < p_dl3008 && p_dl3008 < p_sc2086 && p_sc2086 < p_info && p_info < p_style,
            "{report}"
        );
        assert!(
            report.contains("docker/api.Dockerfile:11 [stdout:7-7]"),
            "{report}"
        );
        assert!(
            report.contains("Dockerfile:12, 19, docker/api.Dockerfile:6 [stdout:3-3]"),
            "{report}"
        );
        assert!(
            report.contains("Dockerfile:15, docker/api.Dockerfile:14 [stdout:4-4]"),
            "{report}"
        );
    }

    #[test]
    fn eslint_v9_multifile_stylish_sorts_errors_before_warnings_and_keeps_totals() {
        let raw = "\
/repo/src/api/client.ts
   4:11  warning  'unusedA' is assigned a value but never used                   @typescript-eslint/no-unused-vars
   8:11  warning  'unusedB' is assigned a value but never used                   @typescript-eslint/no-unused-vars
  12:5   error    Unexpected any. Specify a different type                       @typescript-eslint/no-explicit-any
  18:3   warning  Unexpected console statement                                   no-console

/repo/src/components/Button.tsx
   6:14  warning  React Hook useEffect has a missing dependency: 'id'            react-hooks/exhaustive-deps
  19:7   error    Unexpected console statement                                   no-console
  24:5   error    Unexpected any. Specify a different type                       @typescript-eslint/no-explicit-any

/repo/src/utils/format.mts
   9:11  warning  'unusedC' is assigned a value but never used                   @typescript-eslint/no-unused-vars
  14:1   error    Parsing error: Unexpected token }

/repo/src/styles/tokens.ts
   3:22  warning  Missing semicolon                                              @stylistic/js/semi
   5:22  warning  Missing semicolon                                              @stylistic/js/semi

✖ 11 problems (4 errors, 7 warnings)
  2 warnings potentially fixable with the `--fix` option.
ESLint found too many warnings (maximum: 0).
";
        let mut lint = Lint::new(Path::new("/repo"));
        for (i, line) in raw.split_inclusive('\n').enumerate() {
            lint.observe(line, i + 1, Stream::Stdout);
        }
        let (report, _) = lint.finish("eslint", 4096, None).unwrap();
        assert!(
            report.len() < raw.len(),
            "expected byte reduction ({} vs {}):\n{report}",
            report.len(),
            raw.len()
        );
        assert!(
            report.starts_with(
                "eslint: 11 finding(s), 4 error(s), 7 warning(s) · 7 rule(s) · 4 file(s)\n"
            ),
            "{report}"
        );
        // Every error group MUST precede every warning group (even when warnings outnumber errors!).
        let p_any = report
            .find("error @typescript-eslint/no-explicit-any ×2")
            .unwrap();
        let p_parse = report
            .find("error Parsing error: Unexpected token } ×1")
            .unwrap();
        let p_err_console = report.find("error no-console ×1").unwrap();
        let p_unused = report
            .find("warning @typescript-eslint/no-unused-vars ×3")
            .unwrap();
        let p_semi = report.find("warning @stylistic/js/semi ×2").unwrap();
        let p_warn_console = report.find("warning no-console ×1").unwrap();
        assert!(
            p_any < p_parse
                && p_parse < p_err_console
                && p_err_console < p_unused
                && p_unused < p_semi
                && p_semi < p_warn_console,
            "{report}"
        );
        // Root prefix `/repo/` stripped cleanly, exact `[stdout:A-B]` pointers preserved.
        assert!(
            report.contains("src/api/client.ts:12:5, src/components/Button.tsx:24:5 [stdout:4-4]"),
            "{report}"
        );
        assert!(
            report.contains("src/utils/format.mts:14:1 [stdout:14-14]"),
            "{report}"
        );
        // All three ESLint v9 footer/outcome lines preserved!
        assert!(
            report.contains("✖ 11 problems (4 errors, 7 warnings) [stdout:20]"),
            "{report}"
        );
        assert!(
            report.contains("2 warnings potentially fixable with the `--fix` option. [stdout:21]"),
            "{report}"
        );
        assert!(
            report.contains("ESLint found too many warnings (maximum: 0). [stdout:22]"),
            "{report}"
        );
    }

    #[test]
    fn pyright_and_basedpyright_group_by_rule_with_error_warning_info_priority_and_spans() {
        let out = "\
/repo/src/models.py
  /repo/src/models.py:10:5 - information: Import \"os\" is not accessed (reportUnusedImport)
  /repo/src/models.py:11:5 - information: Import \"sys\" is not accessed (reportUnusedImport)
  /repo/src/models.py:12:5 - information: Import \"re\" is not accessed (reportUnusedImport)
  /repo/src/models.py:18:9 - warning: Unnecessary isinstance call; \"str\" is always an instance of \"str\" (reportUnnecessaryIsInstance)
  /repo/src/models.py:24:12 - error: Cannot access attribute \"tax_rate\" for class \"Invoice\"
    Attribute \"tax_rate\" is unknown (reportAttributeAccessIssue)
  /repo/src/models.py:31:12 - error: Cannot access attribute \"currency\" for class \"Invoice\"
    Attribute \"currency\" is unknown (reportAttributeAccessIssue)
/repo/src/service.py
  /repo/src/service.py:42:16 - error: Expression of type \"str | None\" cannot be assigned to return type \"str\"
    Type \"str | None\" cannot be assigned to type \"str\"
      \"None\" is not assignable to \"str\" (reportGeneralTypeIssues)
/repo/src/service.py:55:16 - error: Expression of type \"int\" cannot be assigned to return type \"str\" (reportGeneralTypeIssues)
4 errors, 1 warning, 3 notes
";
        let (report, _) = feed(out, "").finish("basedpyright", 4096, None).unwrap();
        assert!(
            report.len() < out.len(),
            "expected byte cut: {} >= {}\n{report}",
            report.len(),
            out.len()
        );
        assert!(
            report.starts_with(
                "basedpyright: 8 finding(s), 4 error(s), 4 warning(s) · 4 rule(s) · 2 file(s)\n"
            ),
            "{report}"
        );
        let p_attr = report.find("error reportAttributeAccessIssue ×2").unwrap();
        let p_gen = report.find("error reportGeneralTypeIssues ×2").unwrap();
        let p_warn = report
            .find("warning reportUnnecessaryIsInstance ×1")
            .unwrap();
        let p_info = report.find("warning reportUnusedImport ×3").unwrap();
        // Strict severity priority: error > warning > information (even when info has higher count!).
        assert!(
            p_attr < p_warn && p_gen < p_warn && p_warn < p_info,
            "{report}"
        );
        // Multi-line diagnostic spans cover the entire continuation block.
        assert!(
            report.contains("src/models.py:24:12, 31:12 [stdout:6-7]"),
            "{report}"
        );
        assert!(
            report.contains("src/service.py:42:16, 55:16 [stdout:11-13]"),
            "{report}"
        );
        assert!(
            report.contains("4 errors, 1 warning, 3 notes [stdout:15]"),
            "{report}"
        );

        // Clean `basedpyright` / `pyright` runs collapse cleanly.
        assert!(
            feed("0 errors, 0 warnings, 0 notes\n", "")
                .clean("basedpyright")
                .is_some()
        );
        assert!(
            feed("0 errors, 0 warnings, 0 informations\n", "")
                .clean("pyright")
                .is_some()
        );
    }

    #[test]
    fn mypy_attaches_followup_notes_to_parent_error_span_without_splitting_or_miscounting() {
        let out = "\
src/orders.py:18: error: Argument 1 to \"charge\" has incompatible type \"dict[str, int]\"; expected \"Mapping[str, str]\"  [arg-type]
src/orders.py:18: note: Following member(s) of \"dict\" have conflicts:
src/orders.py:18: note:     Expected type is list[str] (optional)
src/orders.py:18: note:     Use Mapping[str, str] instead [int]
src/orders.py:18: note: See https://mypy.rtfd.io/en/stable/common_issues.html (variance)
src/orders.py:34: error: Incompatible return value type (got \"int\", expected \"str\")  [return-value]
note: Error code \"return-value\" not covered by \"type: ignore\" comment
src/orders.py:48: error: Argument 1 to \"charge\" has incompatible type \"int\"; expected \"Mapping[str, str]\"  [arg-type]
src/orders.py:48: note: \"charge\" defined here
src/billing.py:12: error: Incompatible return value type (got \"None\", expected \"str\")  [return-value]
Found 4 errors in 2 files (checked 18 source files)
";
        let (report, _) = feed(out, "").finish("mypy", 4096, None).unwrap();
        assert!(
            report.len() < out.len(),
            "expected byte cut: {} >= {}\n{report}",
            report.len(),
            out.len()
        );
        // Exactly 4 errors, 0 warnings — none of the 6 `note:` lines split or create fake warnings!
        assert!(
            report.starts_with(
                "mypy: 4 finding(s), 4 error(s), 0 warning(s) · 2 rule(s) · 2 file(s)\n"
            ),
            "{report}"
        );
        assert!(
            report.contains("error arg-type ×2")
                && report.contains("src/orders.py:18, 48 [stdout:1-5]"),
            "first arg-type error span must cover lines 1-5 including all follow-up notes:\n{report}"
        );
        assert!(
            report.contains("error return-value ×2")
                && report.contains("src/billing.py:12, src/orders.py:34 [stdout:6-7]"),
            "return-value error span must include unlocated follow-up note on line 7:\n{report}"
        );
        assert!(
            report.contains("Found 4 errors in 2 files (checked 18 source files) [stdout:11]"),
            "{report}"
        );
        assert!(
            feed("Success: no issues found in 18 source files\n", "")
                .clean("mypy")
                .is_some()
        );
    }

    #[test]
    fn shellcheck_sorts_error_warning_info_style_across_default_and_gcc_formats() {
        // 1. Default multi-line ShellCheck output with style > info > warning > error counts reversed.
        let default_out = "\
In scripts/deploy.sh line 4:
echo `date`
     ^----^ SC2006 (style): Use $(...) notation instead of legacy backticks `...`.

In scripts/deploy.sh line 5:
echo `hostname`
     ^--------^ SC2006 (style): Use $(...) notation instead of legacy backticks `...`.

In scripts/deploy.sh line 6:
echo `whoami`
     ^------^ SC2006 (style): Use $(...) notation instead of legacy backticks `...`.

In scripts/deploy.sh line 10:
echo $1 $2
     ^-- SC2086 (info): Double quote to prevent globbing and word splitting.
        ^-- SC2086 (info): Double quote to prevent globbing and word splitting.

In scripts/deploy.sh line 14:
unused_var=42
^--------^ SC2034 (warning): unused_var appears unused. Verify use (or export if used externally).

In scripts/deploy.sh line 19:
for f in $(ls); do echo \"$f\"; done
         ^---^ SC2045 (error): Iterating over ls output is fragile. Use globs.

For more information:
  https://www.shellcheck.net/wiki/SC2045 -- Iterating over ls output is fragile.
";
        let (def_report, _) = feed(default_out, "")
            .finish("shellcheck", 4096, None)
            .unwrap();
        assert!(
            def_report.len() < default_out.len(),
            "expected byte cut on default shellcheck: {} >= {}\n{def_report}",
            def_report.len(),
            default_out.len()
        );
        assert!(
            def_report.starts_with(
                "shellcheck: 7 finding(s), 1 error(s), 6 warning(s) · 4 rule(s) · 1 file(s)\n"
            ),
            "{def_report}"
        );
        // Strict severity order: error (SC2045) < warning (SC2034) < info (SC2086) < style (SC2006)!
        let p_err = def_report.find("error SC2045 ×1").unwrap();
        let p_warn = def_report.find("warning SC2034 ×1").unwrap();
        let p_info = def_report.find("warning SC2086 ×2").unwrap();
        let p_style = def_report.find("warning SC2006 ×3").unwrap();
        assert!(
            p_err < p_warn && p_warn < p_info && p_info < p_style,
            "default shellcheck must sort error > warning > info > style:\n{def_report}"
        );
        assert!(
            def_report.contains("scripts/deploy.sh:19 [stdout:22-24]"),
            "{def_report}"
        );
        assert!(
            def_report.contains("scripts/deploy.sh:14 [stdout:18-20]"),
            "{def_report}"
        );
        assert!(
            def_report.contains("scripts/deploy.sh:4, 5, 6 [stdout:1-3]"),
            "{def_report}"
        );

        // 2. `--format=gcc` output with notes outnumbering warnings and errors.
        let gcc_out = "\
scripts/deploy.sh:4:6: note: Use $(...) notation instead of legacy backticks `...`. [SC2006]
scripts/deploy.sh:5:6: note: Use $(...) notation instead of legacy backticks `...`. [SC2006]
scripts/deploy.sh:10:6: note: Double quote to prevent globbing and word splitting. [SC2086]
scripts/deploy.sh:10:9: note: Double quote to prevent globbing and word splitting. [SC2086]
scripts/deploy.sh:11:6: note: Double quote to prevent globbing and word splitting. [SC2086]
scripts/deploy.sh:14:1: warning: unused_var appears unused. Verify use (or export if used externally). [SC2034]
scripts/deploy.sh:19:10: error: Iterating over ls output is fragile. Use globs. [SC2045]
";
        let (gcc_report, _) = feed(gcc_out, "").finish("shellcheck", 4096, None).unwrap();
        assert!(
            gcc_report.len() < gcc_out.len(),
            "expected byte cut on gcc shellcheck: {} >= {}\n{gcc_report}",
            gcc_report.len(),
            gcc_out.len()
        );
        assert!(
            gcc_report.starts_with(
                "shellcheck: 7 finding(s), 1 error(s), 6 warning(s) · 4 rule(s) · 1 file(s)\n"
            ),
            "{gcc_report}"
        );
        let g_err = gcc_report.find("error SC2045 ×1").unwrap();
        let g_warn = gcc_report.find("warning SC2034 ×1").unwrap();
        let g_info = gcc_report.find("warning SC2086 ×3").unwrap();
        assert!(
            g_err < g_warn && g_warn < g_info,
            "gcc shellcheck must sort error > warning > note:\n{gcc_report}"
        );
    }

    #[test]
    fn tsc_attaches_nested_type_assignability_explanations_in_default_and_pretty_modes() {
        // 1. Default `tsc --noEmit` with deeply nested indented `Type '...' is not assignable to type '...'` lines.
        let default_out = "\
src/api/client.ts(42,10): error TS2322: Type '{ id: string; role: string; meta: { fn: () => void; }; }' is not assignable to type 'User'.
  Types of property 'role' are incompatible.
    Type 'string' is not assignable to type '\"admin\" | \"member\"'.
      Checking nested union member '\"admin\"' failed.
src/api/client.ts(58,10): error TS2322: Type '{ id: number; }' is not assignable to type 'User'.
  Types of property 'id' are incompatible.
    Type 'number' is not assignable to type 'string'.
src/api/client.ts(71,10): error TS2322: Type 'null' is not assignable to type 'User'.
src/api/orders.ts(15,5): error TS2345: Argument of type 'OrderDraft' is not assignable to parameter of type 'Order'.
  Property 'currency' is missing in type 'OrderDraft' but required in type 'Order'.
";
        let (report, _) = feed(default_out, "").finish("tsc", 4096, None).unwrap();
        assert!(
            report.len() < default_out.len(),
            "expected byte cut on tsc: {} >= {}\n{report}",
            report.len(),
            default_out.len()
        );
        assert!(
            report.starts_with(
                "tsc: 4 finding(s), 4 error(s), 0 warning(s) · 2 rule(s) · 2 file(s)\n"
            ),
            "{report}"
        );
        assert!(
            report.contains("error TS2322 ×3")
                && report.contains("      Types of property 'role' are incompatible.")
                && report.contains(
                    "        Type 'string' is not assignable to type '\"admin\" | \"member\"'."
                )
                && report.contains("src/api/client.ts:42:10, 58:10, 71:10 [stdout:1-4]"),
            "nested TS2322 explanation must stay attached to [stdout:1-4]:\n{report}"
        );
        assert!(
            report.contains("error TS2345 ×1")
                && report.contains("src/api/orders.ts:15:5 [stdout:9-10]"),
            "{report}"
        );

        // 2. `tsc --pretty` format with nested explanation lines and code frame.
        let pretty_out = "\
src/api/client.ts:42:10 - error TS2322: Type '{ role: string; }' is not assignable to type 'User'.
  Types of property 'role' are incompatible.
    Type 'string' is not assignable to type '\"admin\" | \"member\"'.

42   return payload;
            ~~~~~~~

src/api/client.ts:58:10 - error TS2322: Type 'number' is not assignable to type 'User'.

58   return 123;
            ~~~

Found 2 errors in the same file, starting at: src/api/client.ts:42
";
        let (pretty_report, _) = feed(pretty_out, "").finish("tsc", 4096, None).unwrap();
        assert!(
            pretty_report.len() < pretty_out.len(),
            "expected byte cut on tsc --pretty: {} >= {}\n{pretty_report}",
            pretty_report.len(),
            pretty_out.len()
        );
        assert!(
            pretty_report.contains("error TS2322 ×2")
                && pretty_report.contains("      Types of property 'role' are incompatible.")
                && pretty_report.contains(
                    "        Type 'string' is not assignable to type '\"admin\" | \"member\"'."
                )
                && pretty_report.contains("src/api/client.ts:42:10, 58:10 [stdout:1-6]")
                && pretty_report.contains("Found 2 errors in the same file"),
            "tsc --pretty must attach nested explanation + code frame to [stdout:1-6]:\n{pretty_report}"
        );
        assert!(feed("Found 0 errors.\n", "").clean("tsc").is_some());
    }
}
