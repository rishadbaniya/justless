//! The closed table of command mistakes `learn` recognizes, how a failure pairs with
//! its correction, and the checks that confirm a rule against the current tree.
//!
//! Every signature matches a line captured from real tool output or quoted from the
//! tool's source, and tests/learn.rs holds a fixture with each exact line. Provenance:
//! [here] marks a line captured on a development machine, [source] one quoted from the
//! tool's source or exit-code enum. Recalled strings that could not be confirmed are
//! left out on purpose: a wrong signature produces confident wrong rules.
use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use sha2::{Digest, Sha256};

use super::events::{self, Cmd, Event, Pointer, Runner, Status, basename};
use super::privacy;

/// A correction must follow within this many events of the thread and this long.
const WINDOW_EVENTS: usize = 6;
const WINDOW_MS: u64 = 15 * 60 * 1000;
const MANAGERS: [&str; 4] = ["npm", "pnpm", "yarn", "bun"];
// GNU make reads GNUmakefile, makefile, then Makefile. Makefile comes before makefile
// here so a case-insensitive file system reports the usual spelling.
const MAKEFILES: [&str; 3] = ["GNUmakefile", "Makefile", "makefile"];
const BAZEL_WORKSPACES: [&str; 3] = ["MODULE.bazel", "WORKSPACE.bazel", "WORKSPACE"];
const RAKEFILES: [&str; 4] = ["Rakefile", "rakefile", "Rakefile.rb", "rakefile.rb"];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Class {
    MissingProgram,
    ZshGlob,
    ZshEquals,
    WrongDirectory,
    UnknownTarget,
    UnknownOption,
    MissingOption,
    WrongTestPath,
    EmptyTests,
    WrongPackageManager,
    PrerequisiteStep,
    ToolchainWrapper,
    RecurringFailure,
}

impl Class {
    const META: [(Self, &'static str, &'static str); 13] = [
        (Self::MissingProgram, "missing_program", "missing program"),
        (Self::ZshGlob, "zsh_glob", "zsh glob"),
        (Self::ZshEquals, "zsh_equals", "zsh equals"),
        (Self::WrongDirectory, "wrong_directory", "wrong directory"),
        (Self::UnknownTarget, "unknown_target", "unknown target"),
        (Self::UnknownOption, "unknown_option", "unknown option"),
        (Self::MissingOption, "missing_option", "missing option"),
        (Self::WrongTestPath, "wrong_test_path", "wrong test path"),
        (Self::EmptyTests, "empty_tests", "empty test run"),
        (
            Self::WrongPackageManager,
            "wrong_package_manager",
            "wrong package manager",
        ),
        (
            Self::PrerequisiteStep,
            "prerequisite_step",
            "prerequisite step",
        ),
        (
            Self::ToolchainWrapper,
            "toolchain_wrapper",
            "toolchain wrapper",
        ),
        (
            Self::RecurringFailure,
            "recurring_failure",
            "recurring failure",
        ),
    ];

    pub fn name(self) -> &'static str {
        Self::META
            .iter()
            .find(|(c, _, _)| *c == self)
            .expect("class meta")
            .1
    }

    pub fn label(self) -> &'static str {
        Self::META
            .iter()
            .find(|(c, _, _)| *c == self)
            .expect("class meta")
            .2
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::META
            .iter()
            .find_map(|(c, n, _)| (*n == name).then_some(*c))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    Project,
    Machine,
}

impl Scope {
    pub fn name(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::Machine => "machine",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Check {
    Verified(String),
    Unverified,
    Stale(String),
}

/// Programs, zsh and the environment as `learn` sees them, without running anything.
pub struct Env {
    /// `None` where executables cannot be checked, as on Windows.
    pub path: Option<Vec<PathBuf>>,
    pub shell: Option<String>,
}

impl Env {
    pub fn current() -> Self {
        let path = (!cfg!(windows)).then(|| {
            std::env::var_os("PATH")
                .map(|path| std::env::split_paths(&path).collect())
                .unwrap_or_default()
        });
        let shell = std::env::var("SHELL")
            .ok()
            .filter(|shell| !shell.is_empty());
        Self { path, shell }
    }

    fn executable(&self, program: &str) -> Option<bool> {
        let path = self.path.as_ref()?;
        Some(!program.contains('/') && path.iter().any(|dir| is_executable(&dir.join(program))))
    }
}

fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = path.metadata() else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        metadata.is_file()
    }
}

// SELF-EVIDENT classes: an error line in any accepted result is evidence by itself,
// when its operand appears in the command that produced it.

const ZSH: &str = r"(?:\(eval\):\d+: |zsh:(?:\d+: )? ?)";
const PROGRAM: &str = r"[A-Za-z0-9._+-][A-Za-z0-9._+/-]{0,63}";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Missing {
    Program,
    Relative,
    Module,
}

impl Missing {
    fn name(self) -> &'static str {
        match self {
            Self::Program => "program",
            Self::Relative => "relative",
            Self::Module => "module",
        }
    }
}

static MISSING: LazyLock<Vec<(Regex, Missing)>> = LazyLock::new(|| {
    [
        // zsh [here]: `zsh:1: command not found: x`, `(eval):1: command not found: x`
        (
            format!(r"(?m)^{ZSH}command not found: ({PROGRAM})\s*$"),
            Missing::Program,
        ),
        // bash and sh [here]: `/bin/sh: x: command not found`, `bash: line 3: x: command not found`
        (
            format!(r"(?m)^(?:[\w./-]+: )?(?:line \d+: )?({PROGRAM}): command not found\s*$"),
            Missing::Program,
        ),
        // dash [here]: `/bin/dash: 1: x: not found`
        (
            format!(r"(?m)^(?:/bin/)?(?:sh|dash): \d+: ({PROGRAM}): not found\s*$"),
            Missing::Program,
        ),
        // zsh relative path [here]: `zsh:1: no such file or directory: ./x`
        (
            format!(r"(?m)^{ZSH}no such file or directory: (\./{PROGRAM})\s*$"),
            Missing::Relative,
        ),
        // justless [source]: main.rs prints `justless: {error:#}` and capture.rs adds
        // the context `run PROGRAM`.
        (
            format!(r"(?m)^justless: run ({PROGRAM}): No such file or directory"),
            Missing::Program,
        ),
        // python [here]: `/usr/bin/python3: No module named x`
        (
            r"(?m)^\S*python[\d.]*: No module named (\S+)$".to_owned(),
            Missing::Module,
        ),
    ]
    .into_iter()
    .map(|(pattern, kind)| (Regex::new(&pattern).expect("missing program pattern"), kind))
    .collect()
});
// zsh [here]: `zsh:1: no matches found: --include=*.zz`, also inside exit-0 lists.
static GLOB: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"(?m)^{ZSH}no matches found: (\S+)\s*$")).expect("glob pattern")
});
// zsh [here]: `echo ===== done` prints `zsh:1: ==== not found`; zsh drops one `=`.
static EQUALS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"(?m)^{ZSH}(=\S*) not found\s*$")).expect("equals pattern")
});
static EXAMPLE_FLAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(--[a-z][a-z-]{0,20}=)\*\.([A-Za-z0-9]{1,8})$").expect("example pattern")
});
static EXAMPLE_EXT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\*\.([A-Za-z0-9]{1,8})$").expect("example pattern"));

enum SelfHit {
    Missing(Missing, String),
    Glob(String),
    Equals,
}

/// Self-evident hits, each with the bytes of the error line that shows it.
fn self_evident(event: &Event) -> Vec<(SelfHit, u64)> {
    let mut hits = Vec::new();
    let text = event.transcript_text();
    if !event.transcript || event.status == Status::Unknown {
        return hits;
    }
    let maybe_missing = text.contains("not found")
        || text.contains("no such file or directory")
        || text.contains("No such file or directory")
        || text.contains("No module named");
    let line = |found: regex::Match| found.as_str().len() as u64 + 1;
    if maybe_missing {
        let words: Vec<&str> = event.raw.split_whitespace().collect();
        for (pattern, kind) in MISSING.iter() {
            for captures in pattern.captures_iter(text) {
                let operand = captures[1].to_owned();
                // A path names a file in the tree, not an installed program.
                let kind = &if *kind == Missing::Program && operand.contains('/') {
                    Missing::Relative
                } else {
                    *kind
                };
                let gated = match kind {
                    Missing::Module => words
                        .windows(2)
                        .any(|pair| pair[0] == "-m" && pair[1] == operand),
                    _ => words.contains(&operand.as_str()) && basename(&operand) != "justless",
                };
                if gated
                    && !hits.iter().any(
                        |(hit, _)| matches!(hit, SelfHit::Missing(k, o) if k == kind && *o == operand),
                    )
                {
                    hits.push((
                        SelfHit::Missing(*kind, operand),
                        line(captures.get(0).expect("match")),
                    ));
                }
            }
        }
    }
    if text.contains("no matches found")
        && let Some(captures) = GLOB
            .captures_iter(text)
            .find(|captures| event.raw.contains(&captures[1]))
    {
        let bytes = line(captures.get(0).expect("match"));
        hits.push((SelfHit::Glob(captures[1].to_owned()), bytes));
    }
    if text.contains(" not found") {
        let mut eq = EQUALS.captures_iter(text).peekable();
        if eq.peek().is_some() {
            let unquoted = unquoted_words(&event.raw);
            if let Some(captures) = eq.find(|captures| {
                unquoted
                    .iter()
                    .any(|word| word.strip_prefix('=') == Some(&captures[1]))
            }) {
                hits.push((SelfHit::Equals, line(captures.get(0).expect("match"))));
            }
        }
    }
    hits
}

/// Whitespace-separated words of shell text that contain no quotes.
fn unquoted_words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quoted = false;
    let mut quote = None;
    for c in text.chars() {
        match quote {
            Some(active) if c == active => quote = None,
            Some(_) => {}
            None if c == '\'' || c == '"' => {
                quote = Some(c);
                quoted = true;
            }
            None if c.is_whitespace() => {
                if !quoted && !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
                word.clear();
                quoted = false;
                continue;
            }
            None => {}
        }
        word.push(c);
    }
    if !quoted && !word.is_empty() {
        words.push(word);
    }
    words
}

// CORRECTED classes: a failing command with one of these signatures, then a later
// command in the same thread that differs in exactly the way the class describes.

#[derive(Clone, Debug, PartialEq, Eq)]
enum Hit {
    NoMakefile,
    NoRule(String),
    NoCargoToml,
    NoPackageJson,
    NoPyproject,
    NoGoMod,
    NoPubspecYaml,
    NoTerraformConfig,
    NoDockerfile,
    NoChartYaml,
    NoBazelWorkspace,
    NoBuildZig,
    NoRakefile,
    NoGemfile,
    CargoPackage(String),
    CargoTarget(&'static str, String),
    NoSuchCommand(String),
    MissingScript(String),
    BazelTarget(String),
    ZigStep(String),
    RakeTask(String),
    DockerTarget(String),
    UnknownOption(String),
    RequiredOption(String),
    TestPath(String),
    WorkspaceProtocol,
    Corepack(String),
    FlutterPubGet,
    DartCodegen,
    FlutterSdkMismatch,
    TerraformUpgrade,
    TerraformInit,
    TerraformStateLock,
    TerraformWorkspace(String),
    TerraformWorkspaceError,
    TflintInit,
    HelmDeps,
    CargoDenyFetch,
    BundleInstall,
    BundlerExec,
    KubectlNotFound,
    KubectlEmptyNamespace(String),
    KubectlContext,
    DockerDaemon,
    DockerBuildx,
    DockerBuildFailed,
    UvSync,
    ModuleNotFound,
    UvPackage(String),
    PnpmFilter,
}

impl Hit {
    fn manifest(&self) -> Option<&'static str> {
        match self {
            Self::NoMakefile | Self::NoRule(_) => Some("Makefile"),
            Self::NoCargoToml => Some("Cargo.toml"),
            Self::NoPackageJson => Some("package.json"),
            Self::NoPyproject => Some("pyproject.toml"),
            Self::NoGoMod => Some("go.mod"),
            Self::NoPubspecYaml => Some("pubspec.yaml"),
            Self::NoTerraformConfig => Some(".tf"),
            Self::NoDockerfile => Some("Dockerfile"),
            Self::NoChartYaml => Some("Chart.yaml"),
            Self::NoBazelWorkspace => Some("MODULE.bazel"),
            Self::NoBuildZig => Some("build.zig"),
            Self::NoRakefile => Some("Rakefile"),
            Self::NoGemfile => Some("Gemfile"),
            _ => None,
        }
    }
}

enum Sig {
    Plain(Hit),
    PlainWith(&'static str, Hit),
    Capture(fn(String) -> Hit),
    CargoTarget,
    GitOption,
    Getopt,
    ShortFlag,
}

static LINE_NOISE_PREFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?m)^(?:",
        r"[0-9]{4}-[0-9]{2}-[0-9]{2}[T ][0-9]{2}:[0-9]{2}:[0-9]{2}(?:\.[0-9]+)?(?:Z|[+-][0-9]{2}:?[0-9]{2})?\s+",
        r"|(?:\(\d{2}:\d{2}:\d{2}\)|\[\d{2}:\d{2}:\d{2}\])\s+",
        r"|#\d+\s+(?:\d+(?:\.\d+)?\s+|\[[^\]]+\]\s+)?",
        r"|[│┃]\s+",
        r")+",
    ))
    .expect("line noise prefix pattern")
});

static EPHEMERAL_DIR_PREFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^(?:",
        r"(?:/private)?/var/folders/[^/\s]+/[^/\s]+/T/[^/\s]+/",
        r"|(?:/private)?/var/tmp/_bazel_[^/\s]+/[0-9a-f]{16,}/execroot/[^/\s]+/",
        r"|/home/[^/\s]+/\.cache/bazel/_bazel_[^/\s]+/[0-9a-f]{16,}/execroot/[^/\s]+/",
        r"|/(?:private/)?(?:var/)?tmp/[^/\s]+/",
        r")",
    ))
    .expect("ephemeral dir prefix pattern")
});

static TRAILING_LINE_COL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(\.[a-z0-9]{1,8}):\d+(?::\d+)?$").expect("trailing line col pattern")
});

static GO_RACE_GOROUTINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bgoroutine\s+\d+\b").expect("go race goroutine pattern"));

static GO_RACE_ADDR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b0x[0-9a-fA-F]{6,16}\b").expect("go race addr pattern"));

static GO_RACE_OFFSET: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\+0x[0-9a-fA-F]{1,8}\b").expect("go race offset pattern"));

/// Strip volatile ANSI codes, BuildKit step numbers, timestamps, Bazel clock
/// stamps, Terraform box-drawing gutters, and Go race detector goroutine IDs /
/// memory addresses so recurring failures cluster cleanly across runs.
fn normalize_error_text(text: &str) -> std::borrow::Cow<'_, str> {
    let mut cur: std::borrow::Cow<'_, str> = if text.contains('\x1b') {
        justless_core::view_util::strip_ansi_cow(text)
    } else {
        std::borrow::Cow::Borrowed(text)
    };
    if (cur.contains('#')
        || cur.contains('│')
        || cur.contains('┃')
        || cur.contains('(')
        || cur.contains('[')
        || cur.contains('T'))
        && let std::borrow::Cow::Owned(replaced) = LINE_NOISE_PREFIX.replace_all(cur.as_ref(), "")
    {
        cur = std::borrow::Cow::Owned(replaced);
    }
    if cur.contains("goroutine ")
        && let std::borrow::Cow::Owned(replaced) =
            GO_RACE_GOROUTINE.replace_all(cur.as_ref(), "goroutine <N>")
    {
        cur = std::borrow::Cow::Owned(replaced);
    }
    if cur.contains("0x") {
        if let std::borrow::Cow::Owned(replaced) =
            GO_RACE_ADDR.replace_all(cur.as_ref(), "0x<ADDR>")
        {
            cur = std::borrow::Cow::Owned(replaced);
        }
        if let std::borrow::Cow::Owned(replaced) =
            GO_RACE_OFFSET.replace_all(cur.as_ref(), "+0x<OFF>")
        {
            cur = std::borrow::Cow::Owned(replaced);
        }
    }
    cur
}

/// Normalize a captured test file path by stripping ephemeral temp/Bazel
/// execroot prefixes and volatile trailing `:line[:col]` decorations.
fn normalize_test_path(raw: String) -> Hit {
    let trimmed = raw.trim().trim_matches(['\'', '"', '`']);
    let without_tmp = EPHEMERAL_DIR_PREFIX.replace(trimmed, "");
    let cleaned = TRAILING_LINE_COL.replace(without_tmp.as_ref(), "$1");
    Hit::TestPath(cleaned.into_owned())
}

/// Normalize a Bazel target or package label (`@//pkg:target` / `//pkg:target`
/// -> `pkg:target`, stripping volatile repo prefixes and trailing punctuation).
fn normalize_bazel_target(raw: String) -> Hit {
    let trimmed = raw
        .trim()
        .trim_matches(['\'', '"', '`'])
        .trim_start_matches('@')
        .trim_start_matches("//");
    Hit::BazelTarget(trimmed.to_owned())
}

static SIGNATURES: LazyLock<Vec<(Regex, Sig)>> = LazyLock::new(|| {
    use Hit::*;
    use Sig::*;
    let opt = |s: String| UnknownOption(option_name(&s));
    let entries: Vec<(&str, Sig)> = vec![
        // make [here]
        (
            r"No targets specified and no makefile found",
            Plain(NoMakefile),
        ),
        (
            r"No rule to make target [`'‘]([^'’`]+)['’]",
            Capture(NoRule),
        ),
        // cargo / npm / uv / go / flutter / terraform / docker / helm [here/source]
        (r"could not find `Cargo\.toml` in", Plain(NoCargoToml)),
        (
            r"npm (?:error|ERR!) code ENOENT",
            PlainWith("package.json", NoPackageJson),
        ),
        (
            r"No `pyproject\.toml` found in current directory or any parent directory",
            Plain(NoPyproject),
        ),
        (
            r"(?:go\.mod file not found in current directory or any parent directory|directory prefix \. does not contain main module or its selected dependencies)",
            Plain(NoGoMod),
        ),
        (
            r#"(?:No pubspec\.yaml file found|Could not find a file named "pubspec\.yaml")"#,
            Plain(NoPubspecYaml),
        ),
        (
            r"(?:Error: No configuration files|(?:contains|has) no (?:Terraform|OpenTofu) configuration files)",
            Plain(NoTerraformConfig),
        ),
        (
            r"(?:failed to read dockerfile|unable to evaluate symlinks in Dockerfile path|open Dockerfile: no such file or directory)",
            Plain(NoDockerfile),
        ),
        (r"Chart\.yaml file is missing", Plain(NoChartYaml)),
        // bazel / zig / rails / rake / bundler [source]
        (
            r"is only supported from within a workspace",
            Plain(NoBazelWorkspace),
        ),
        (r"no build\.zig file found", Plain(NoBuildZig)),
        (r"No Rakefile found", Plain(NoRakefile)),
        (r"Could not locate Gemfile", Plain(NoGemfile)),
        // cargo, git, bazel, zig, rake, docker targets / subcommands [here/source]
        (
            r"package ID specification `([^`]+)` did not match any packages",
            Capture(CargoPackage),
        ),
        (
            r"no (bin|test|example|bench) target named `([^`]+)`",
            Sig::CargoTarget,
        ),
        (
            r"(?:no such target|no such package)\s+['\x22]([^'\x22]+)['\x22]",
            Capture(normalize_bazel_target),
        ),
        (r"no step named '([^']+)'", Capture(ZigStep)),
        (r"Don't know how to build task '([^']+)'", Capture(RakeTask)),
        (
            r#"target stage "([^"]+)" could not be found"#,
            Capture(DockerTarget),
        ),
        (r"no such command: `([^`]+)`", Capture(NoSuchCommand)),
        (
            r"git: '([^']+)' is not a git command",
            Capture(NoSuchCommand),
        ),
        // npm/pnpm/yarn/bun missing script [here/source]
        (r#"Missing script: "?([^"\s]+)"?"#, Capture(MissingScript)),
        (
            r#"Command "([^"\s]+)" not found\.?"#,
            Capture(MissingScript),
        ),
        (
            r#"Couldn't find a script named "([^"\s]+)""#,
            Capture(MissingScript),
        ),
        (r#"Script not found "([^"\s]+)""#, Capture(MissingScript)),
        // clap 4, clap 3, git, Commander/Mocha, Cobra, Click, Bazel, Zig, BSD/GNU, argparse/pytest unknown options [here/source]
        (r"unexpected argument '([^']+)' found", Capture(opt)),
        (
            r"Found argument '([^']+)' which wasn't expected",
            Capture(opt),
        ),
        (r"unrecognized argument: (\S+)", Capture(opt)),
        (r"unrecognized option [`']([^']+)'", Capture(opt)),
        (
            r"(?i)unrecognized option:\s*'?(--?[A-Za-z0-9_=-]+)'?",
            Capture(opt),
        ),
        (r"unrecognized arguments: (\S+)", Capture(opt)),
        (r"unknown (option|switch) [`']([^']+)'", GitOption),
        (r"unknown flag:\s*(--?[A-Za-z0-9_=-]+)", Capture(opt)),
        (r"unknown shorthand flag:\s*'([^'\s])'", ShortFlag),
        (r"No such option:\s*(--?[A-Za-z0-9_=-]+)", Capture(opt)),
        (
            r"(?:invalid option -- '?(.)'?|illegal option -- (.))",
            Getopt,
        ),
        // argparse / Click / pytest / node --test / mocha / minitest / zig [here/source]
        (
            r"the following arguments are required: (--?[\w-]+)",
            Capture(RequiredOption),
        ),
        (
            r#"Missing option ['"](--?[A-Za-z0-9_-]+)['"]"#,
            Capture(RequiredOption),
        ),
        (
            r"^ERROR: (?:file or directory not found|not found): (\S+)",
            Capture(normalize_test_path),
        ),
        (r"^Could not find '([^']+)'", Capture(normalize_test_path)),
        (
            r#"No test files found:\s*"([^"]+)""#,
            Capture(normalize_test_path),
        ),
        (
            r"Could not find any test files matching pattern:\s*(\S+)",
            Capture(normalize_test_path),
        ),
        (
            r"unable to open '([^']+\.zig(?::\d+(?::\d+)?)?)':\s*FileNotFound",
            Capture(normalize_test_path),
        ),
        (
            r"cannot load such file -- (\S+?_test\.rb)\b",
            Capture(normalize_test_path),
        ),
        (
            r"No such file or directory @ rb_sysopen - (\S+\.rb(?::\d+(?::\d+)?)?)",
            Capture(normalize_test_path),
        ),
        // npm / corepack [here/source]
        (
            r#"Unsupported URL Type "workspace:""#,
            Plain(WorkspaceProtocol),
        ),
        (
            r"This project is configured to use (npm|pnpm|yarn|bun) because",
            Capture(Corepack),
        ),
        // dart/flutter (codegen checked before pub get) [source]
        (
            r"(?:Target of URI hasn't been generated:|Error when reading '[^']*\.(?:g|freezed|mocks|gr)\.dart')",
            Plain(DartCodegen),
        ),
        (
            r#"(?:please run ["'](?:flutter|dart) pub get["']|pubspec\.yaml has been modified since the last 'pub get'|Target of URI doesn't exist: 'package:|Couldn't resolve the package '|package_config\.json|pub get has not been run)"#,
            Plain(FlutterPubGet),
        ),
        (
            r"(?:requires (?:Flutter |a higher minimum Dart |a Dart )?SDK version|The current (?:Dart|Flutter) SDK version is|language version override can't specify a version greater than)",
            Plain(FlutterSdkMismatch),
        ),
        // terraform/opentofu/terragrunt (upgrade checked before init) [source]
        (
            r"(?:Inconsistent dependency lock file|(?:terraform|tofu|terragrunt) init -upgrade|does not match configured version constraint)",
            Plain(TerraformUpgrade),
        ),
        (
            r#"(?:Initialization required|Plugin reinitialization required|Module not installed|Backend initialization required|Backend configuration changed|Required plugins are not installed|run "(?:terraform|tofu|terragrunt) init")"#,
            Plain(TerraformInit),
        ),
        (
            r"(?:Error acquiring the state lock|Error locking state:)",
            Plain(TerraformStateLock),
        ),
        (
            r#"Workspace "([^"]+)" doesn't exist"#,
            Capture(TerraformWorkspace),
        ),
        (
            r#"(?:currently selected workspace|not allowed in the "default" workspace|cannot be used with the "default" workspace)"#,
            Plain(TerraformWorkspaceError),
        ),
        // tflint / cargo-deny / bundler [source]
        (
            r#"(?:Did you run "tflint --init"\?|Failed to initialize plugins)"#,
            Plain(TflintInit),
        ),
        (
            r"(?:(?:failed|unable) to (?:load|find) advisory database|advisory database .* not found)",
            Plain(CargoDenyFetch),
        ),
        (
            r"(?:Run `bundle install` to install missing gems|Could not find .* in locally installed gems)",
            Plain(BundleInstall),
        ),
        (
            r"You have already activated .+, but your Gemfile requires",
            Plain(BundlerExec),
        ),
        // helm / kubectl [source]
        (
            r"(?:found in Chart\.yaml, but missing in charts/|helm dependency (?:update|build)|Chart\.lock is out of sync)",
            Plain(HelmDeps),
        ),
        (r"Error from server \(NotFound\):", Plain(KubectlNotFound)),
        (
            r"No resources found in ([A-Za-z0-9._-]+) namespace\.",
            Capture(KubectlEmptyNamespace),
        ),
        (
            r#"(?:connection to the server localhost:8080 was refused|current-context is not set|context "[^"]+" does not exist|Unable to connect to the server:)"#,
            Plain(KubectlContext),
        ),
        // docker / buildkit [source]
        (
            r"(?:Cannot connect to the Docker daemon|Is the docker daemon running\?|failed to connect to the docker (?:API|daemon))",
            Plain(DockerDaemon),
        ),
        (
            r"(?:Multi-platform build is not supported for the docker driver|Legacy builder is deprecated)",
            Plain(DockerBuildx),
        ),
        (
            r#"(?:ERROR: failed to solve:|ERROR: failed to build:|failed to compute cache key:|invalid reference format|missing build-arg|required build arg|Error:\s+building at STEP\s+"|did not complete successfully:\s*exit code:\s*[1-9]\d*)"#,
            Plain(DockerBuildFailed),
        ),
        // uv / python / pnpm [source/here]
        (
            r"(?:The lockfile at `uv\.lock` needs to be updated|No virtual environment found; run `uv venv`)",
            Plain(UvSync),
        ),
        (
            r"ModuleNotFoundError: No module named '[^']+'",
            Plain(ModuleNotFound),
        ),
        (
            r"Package `([^`]+)` not found in workspace",
            Capture(UvPackage),
        ),
        (r"No projects matched the filters", Plain(PnpmFilter)),
    ];
    entries
        .into_iter()
        .map(|(pattern, sig)| {
            (
                Regex::new(&format!("(?m){pattern}")).expect("signature pattern"),
                sig,
            )
        })
        .collect()
});

/// Words at least one of which every signature and self-evident error contains. A
/// text without any of them can match neither, so its body need not be kept.
static SIGNALS: LazyLock<Regex> = LazyLock::new(|| {
    let words = [
        "not found",
        "no such file or directory",
        "No such file or directory",
        "No module named",
        "no matches found",
        "no makefile found",
        "No rule to make target",
        "Cargo.toml",
        "ENOENT",
        "pyproject.toml",
        "go.mod",
        "does not contain main module",
        "pubspec.yaml",
        "No configuration files",
        "configuration files",
        "failed to read dockerfile",
        "Dockerfile path",
        "Chart.yaml",
        "Chart.lock",
        "within a workspace",
        "build.zig",
        "No Rakefile found",
        "Could not locate Gemfile",
        "no such target",
        "no such package",
        "no step named",
        "Don't know how to build task",
        "target stage",
        "did not match any packages",
        "target named",
        "no such command",
        "is not a git command",
        "Missing script",
        "Couldn't find a script named",
        "unexpected argument",
        "which wasn't expected",
        "unrecognized argument",
        "unrecognized option",
        "Unrecognized option",
        "unknown option",
        "unknown switch",
        "unknown flag",
        "unknown shorthand flag",
        "No such option",
        "Missing option",
        "invalid option",
        "illegal option",
        "arguments are required",
        "Could not find",
        "No test files found",
        "unable to open",
        "cannot load such file",
        "rb_sysopen",
        "tflint --init",
        "Failed to initialize plugins",
        "advisory database",
        "bundle install",
        "locally installed gems",
        "your Gemfile requires",
        "building at STEP",
        "did not complete successfully",
        "Unsupported URL Type",
        "is configured to use",
        "pub get",
        "Target of URI doesn't exist",
        "Couldn't resolve the package",
        "package_config.json",
        "hasn't been generated",
        "Error when reading '",
        "SDK version",
        "language version override",
        "Inconsistent dependency lock file",
        "init -upgrade",
        "configured version constraint",
        "Initialization required",
        "Plugin reinitialization required",
        "Module not installed",
        "Backend initialization required",
        "Backend configuration changed",
        "Required plugins are not installed",
        "terraform init",
        "tofu init",
        "terragrunt init",
        "state lock",
        "Error locking state",
        "doesn't exist",
        "selected workspace",
        "\"default\" workspace",
        "helm dependency",
        "Error from server (NotFound)",
        "No resources found in ",
        "localhost:8080 was refused",
        "current-context is not set",
        "does not exist",
        "Unable to connect to the server",
        "Cannot connect to the Docker daemon",
        "docker daemon running",
        "connect to the docker",
        "not supported for the docker driver",
        "Legacy builder is deprecated",
        "failed to solve:",
        "failed to build:",
        "failed to compute cache key",
        "invalid reference format",
        "build-arg",
        "required build arg",
        "uv.lock",
        "No virtual environment found",
        "ModuleNotFoundError",
        "not found in workspace",
        "No projects matched the filters",
        "WARNING: DATA RACE",
        "LEAK-FAIL",
        "SIGSEGV",
        "TIMEOUT [",
        "Diff < left / right > :",
        "Check: CKV",
        "CVE-",
        "GHSA-",
        "PYSEC-",
        "RUSTSEC-",
        "AVD-",
        "Advisory:",
        "Insecure Source URI",
        "advisories FAILED",
        "bans FAILED",
        "licenses FAILED",
        "sources FAILED",
        "minimal failing input:",
        "FailedScheduling",
        "CrashLoopBackOff",
        "OOMKilled",
        "FailedMount",
        "BackOff",
        "Unhealthy",
        "Error: Reference to undeclared",
        "Error: Unsupported argument",
        "Error: Missing required argument",
        "Error: Unsupported block type",
        "Error: Duplicate ",
        "Error: Invalid reference",
        "Error: Invalid function argument",
        "Error: Incorrect attribute value type",
    ];
    let pattern = words.map(regex::escape).join("|");
    Regex::new(&pattern).expect("signal words")
});

pub fn may_signal(text: &str) -> bool {
    SIGNALS.is_match(text)
}

fn hits(text: &str) -> Vec<Hit> {
    if !may_signal(text) {
        return Vec::new();
    }
    let normalized = normalize_error_text(text);
    let text = normalized.as_ref();
    let mut hits = Vec::new();
    let mut add = |hit: Hit| {
        if !hits.contains(&hit) {
            hits.push(hit);
        }
    };
    for (pattern, sig) in SIGNATURES.iter() {
        match sig {
            Sig::Plain(hit) => {
                if pattern.is_match(text) {
                    add(hit.clone());
                }
            }
            Sig::PlainWith(needle, hit) => {
                if pattern.is_match(text) && text.contains(needle) {
                    add(hit.clone());
                }
            }
            Sig::Capture(build) => {
                for captures in pattern.captures_iter(text) {
                    add(build(captures[1].to_owned()));
                }
            }
            Sig::CargoTarget => {
                for captures in pattern.captures_iter(text) {
                    let kind = match &captures[1] {
                        "bin" => "bin",
                        "test" => "test",
                        "example" => "example",
                        _ => "bench",
                    };
                    add(Hit::CargoTarget(kind, captures[2].to_owned()));
                }
            }
            Sig::GitOption => {
                for captures in pattern.captures_iter(text) {
                    let raw = &captures[2];
                    if raw.starts_with('-') {
                        add(Hit::UnknownOption(option_name(raw)));
                    } else {
                        let dashes = if &captures[1] == "switch" { "-" } else { "--" };
                        add(Hit::UnknownOption(format!("{dashes}{raw}")));
                    }
                }
            }
            Sig::Getopt => {
                for captures in pattern.captures_iter(text) {
                    let c = captures
                        .get(1)
                        .or(captures.get(2))
                        .map_or("", |m| m.as_str());
                    // `-- '-'` cannot name the flag.
                    if c != "-" && !c.is_empty() {
                        add(Hit::UnknownOption(format!("-{c}")));
                    }
                }
            }
            Sig::ShortFlag => {
                for captures in pattern.captures_iter(text) {
                    let c = &captures[1];
                    if c != "-" && !c.is_empty() {
                        add(Hit::UnknownOption(format!("-{c}")));
                    }
                }
            }
        }
    }
    hits
}

/// `--flag=value` names `--flag`.
fn option_name(word: &str) -> String {
    match word.split_once('=') {
        Some((flag, _)) if flag.starts_with('-') => flag.to_owned(),
        _ => word.to_owned(),
    }
}

/// Signature hits in an event's output, each with the stream or result that held it.
fn event_hits(event: &Event) -> Vec<(Hit, Pointer)> {
    let mut found: Vec<(Hit, Pointer)> = Vec::new();
    for text in &event.texts {
        let pointer = match &text.run {
            Some(id) => Pointer::Run {
                id: id.clone(),
                stream: text.stream,
            },
            None => event.pointer.clone(),
        };
        for hit in hits(&text.body) {
            if !found.iter().any(|(seen, _)| *seen == hit) {
                found.push((hit, pointer.clone()));
            }
        }
    }
    found
}

/// What a later success of the mistaken form looks like.
#[derive(Clone, PartialEq, Eq)]
enum Wrong {
    Command { dir: String, argv: Vec<String> },
    Program(Vec<String>),
    Tests { dir: String, argv: Vec<String> },
}

pub struct Candidate {
    pub class: Class,
    pub id: String,
    /// Key slots, then the latest context slots and the most frequent display slots.
    pub slots: BTreeMap<String, String>,
    votes: BTreeMap<&'static str, BTreeMap<String, u64>>,
    pub failures: u64,
    pub corrections: u64,
    /// Each session with the time of its last failure.
    pub sessions: BTreeMap<String, u64>,
    pub threads: BTreeSet<String>,
    pub failure_bytes: u64,
    pub first_ms: u64,
    pub last_ms: u64,
    evidence: BTreeSet<(u64, Pointer)>,
    /// Claude Code transcripts supplied evidence.
    pub transcript: bool,
    pub contradicted: bool,
    counted: HashSet<(usize, usize)>,
    corrected: HashSet<(usize, usize)>,
    context_ms: u64,
    wrong: Vec<Wrong>,
}

impl Candidate {
    fn new(class: Class, key: &[(&'static str, String)]) -> Self {
        let mut digest = Sha256::new();
        digest.update(class.name());
        for (_, value) in key {
            digest.update([0]);
            digest.update(value);
        }
        Self {
            class,
            id: format!("{:x}", digest.finalize())[..12].to_owned(),
            slots: key
                .iter()
                .map(|(name, value)| ((*name).to_owned(), value.clone()))
                .collect(),
            votes: BTreeMap::new(),
            failures: 0,
            corrections: 0,
            sessions: BTreeMap::new(),
            threads: BTreeSet::new(),
            failure_bytes: 0,
            first_ms: u64::MAX,
            last_ms: 0,
            evidence: BTreeSet::new(),
            transcript: false,
            contradicted: false,
            counted: HashSet::new(),
            corrected: HashSet::new(),
            context_ms: 0,
            wrong: Vec::new(),
        }
    }

    fn fail(&mut self, at: (usize, usize), event: &Event, pointer: Pointer, bytes: u64) {
        if !self.counted.insert(at) {
            return;
        }
        self.failures += 1;
        let last = self.sessions.entry(event.session.clone()).or_default();
        *last = (*last).max(event.time_ms);
        self.threads.insert(event.thread.clone());
        self.failure_bytes += bytes;
        self.first_ms = self.first_ms.min(event.time_ms);
        self.last_ms = self.last_ms.max(event.time_ms);
        self.transcript |= event.transcript && !event.codex;
        self.evidence.insert((event.time_ms, pointer));
    }

    fn correct(&mut self, at: (usize, usize)) {
        if self.corrected.insert(at) {
            self.corrections += 1;
        }
    }

    fn context(&mut self, time_ms: u64, slots: &[(&'static str, String)]) {
        if time_ms >= self.context_ms {
            self.context_ms = time_ms;
            for (name, value) in slots {
                self.slots.insert((*name).to_owned(), value.clone());
            }
        }
    }

    fn vote(&mut self, slot: &'static str, value: &str) {
        *self
            .votes
            .entry(slot)
            .or_default()
            .entry(value.to_owned())
            .or_default() += 1;
    }

    fn expect(&mut self, wrong: Wrong) {
        if !self.wrong.contains(&wrong) {
            self.wrong.push(wrong);
        }
    }

    /// Up to three of the most recent evidence pointers.
    pub fn evidence(&self) -> Vec<&Pointer> {
        self.evidence.iter().rev().take(3).map(|(_, p)| p).collect()
    }

    /// Fill display slots with their most frequent value, the first on a tie.
    fn finish(&mut self) {
        for (slot, counts) in &self.votes {
            if let Some((value, _)) = counts
                .iter()
                .max_by(|a, b| a.1.cmp(b.1).then_with(|| b.0.cmp(a.0)))
            {
                self.slots.insert((*slot).to_owned(), value.clone());
            }
        }
    }
}

pub struct Analysis {
    pub candidates: Vec<Candidate>,
    pub typos: u64,
    pub credentials: u64,
    pub nested_checkout: u64,
}

impl Wrong {
    fn cmd(f: &Cmd) -> Self {
        Self::Command {
            dir: f.dir.clone(),
            argv: f.argv.clone(),
        }
    }
}

struct Outcome {
    class: Class,
    key: Vec<(&'static str, String)>,
    context: Vec<(&'static str, String)>,
    wrong: Option<Wrong>,
    typo: bool,
    nested: bool,
}

impl Outcome {
    fn new(class: Class, key: Vec<(&'static str, String)>, wrong: Option<Wrong>) -> Self {
        Self {
            class,
            key,
            context: Vec::new(),
            wrong,
            typo: false,
            nested: false,
        }
    }

    fn cmd(class: Class, key: Vec<(&'static str, String)>, f: &Cmd) -> Self {
        Self::new(class, key, Some(Wrong::cmd(f)))
    }

    fn with_dir(mut self, dir: &str) -> Self {
        self.context.push(("dir", dir.to_owned()));
        self
    }

    fn with_context(mut self, context: Vec<(&'static str, String)>) -> Self {
        self.context = context;
        self
    }

    fn with_typo(mut self, typo: bool) -> Self {
        self.typo = typo;
        self
    }

    fn with_nested(mut self, nested: bool) -> Self {
        self.nested = nested;
        self
    }
}

struct Thread<'e> {
    index: usize,
    events: Vec<&'e Event>,
    hits: Vec<OnceCell<Vec<(Hit, Pointer)>>>,
}

impl Thread<'_> {
    fn hits(&self, at: usize) -> &[(Hit, Pointer)] {
        self.hits[at].get_or_init(|| event_hits(self.events[at]))
    }

    fn has(&self, at: usize, kind: &Hit) -> bool {
        self.hits(at)
            .iter()
            .any(|(hit, _)| std::mem::discriminant(hit) == std::mem::discriminant(kind))
    }
}

struct Builder<'a> {
    root: &'a Path,
    candidates: BTreeMap<String, Candidate>,
    skipped: HashSet<(usize, usize)>,
    typos: u64,
    credentials: u64,
    nested_checkout: u64,
}

pub fn analyze(root: &Path, events: &[Event]) -> Analysis {
    let mut grouped: BTreeMap<&str, Vec<&Event>> = BTreeMap::new();
    for event in events {
        grouped.entry(&event.thread).or_default().push(event);
    }
    let mut builder = Builder {
        root,
        candidates: BTreeMap::new(),
        skipped: HashSet::new(),
        typos: 0,
        credentials: 0,
        nested_checkout: 0,
    };
    for (index, events) in grouped.into_values().enumerate() {
        let thread = Thread {
            index,
            hits: events.iter().map(|_| OnceCell::new()).collect(),
            events,
        };
        for at in 0..thread.events.len() {
            if thread.events[at].status == Status::Unknown {
                continue;
            }
            builder.self_evident(&thread, at);
            builder.corrected(&thread, at);
            builder.recurring_failures(&thread, at);
        }
    }
    let mut candidates: Vec<Candidate> = builder.candidates.into_values().collect();
    for candidate in &mut candidates {
        candidate.finish();
        candidate.contradicted = events
            .iter()
            .filter(|event| event.time_ms > candidate.last_ms)
            .any(|event| contradicts(candidate, event));
    }
    Analysis {
        candidates,
        typos: builder.typos,
        credentials: builder.credentials,
        nested_checkout: builder.nested_checkout,
    }
}

impl Builder<'_> {
    fn entry(&mut self, class: Class, key: &[(&'static str, String)]) -> &mut Candidate {
        let candidate = Candidate::new(class, key);
        self.candidates
            .entry(candidate.id.clone())
            .or_insert(candidate)
    }

    fn self_evident(&mut self, thread: &Thread, at: usize) {
        let event = thread.events[at];
        let place = (thread.index, at);
        let hits = self_evident(event);
        if hits.is_empty() {
            return;
        }
        // A command with a credential teaches nothing, and a remote shell's error
        // describes another machine. `PATH` and zsh do not depend on the directory, so
        // a path outside the workspace is no reason to drop these; a missing relative
        // path needs a parsed command, whose directory is always inside the root.
        if privacy::carries_credential(&event.raw, &event.env)
            || justless_core::redact::finds_secret(&event.raw)
            || event
                .env
                .iter()
                .any(|e| justless_core::redact::finds_secret(e))
        {
            self.credentials += 1;
            return;
        }
        // A simple failed command cost its whole result; in a list or an exit-0
        // result, only the error line and the exit header are the mistake's.
        let whole = event.simple().is_some() && event.status != Status::Code(0);
        let header = match event.status {
            Status::Code(code) if code != 0 => format!("Exit code {code}\n").len() as u64,
            _ => 0,
        };
        for (hit, line) in hits {
            let bytes = if whole {
                event.failure_bytes
            } else {
                (line + header).min(event.failure_bytes)
            };
            match hit {
                SelfHit::Missing(kind, operand) => {
                    let failed = failed_piece(event, kind, &operand);
                    // A missing relative path is checked in the directory that ran it,
                    // which only a parsed command shows.
                    if kind == Missing::Relative && failed.is_none() {
                        continue;
                    }
                    let python = failed
                        .filter(|_| kind == Missing::Module)
                        .map(|cmd| basename(&cmd.argv[0]).to_owned());
                    let dir = failed.map(|cmd| cmd.dir.clone()).unwrap_or_default();
                    let alternative = (kind != Missing::Relative)
                        .then(|| {
                            failed.and_then(|cmd| alternative(thread, at, kind, &operand, cmd))
                        })
                        .flatten();
                    let lead = match (kind, failed) {
                        (Missing::Module, Some(cmd)) => cmd.argv[..3].to_vec(),
                        _ => vec![operand.clone()],
                    };
                    let candidate = self.entry(
                        Class::MissingProgram,
                        &[("kind", kind.name().to_owned()), ("program", operand)],
                    );
                    candidate.fail(place, event, event.pointer.clone(), bytes);
                    candidate.expect(Wrong::Program(lead));
                    if kind == Missing::Relative {
                        candidate.context(event.time_ms, &[("dir", dir)]);
                    }
                    if let Some(python) = python {
                        candidate.vote("python", &python);
                    }
                    if let Some((g, q, q_dir)) = alternative {
                        candidate.correct((thread.index, g));
                        candidate.vote("alternative", &q);
                        if q.split(' ').next().is_some_and(|w| w.contains('/')) {
                            candidate.context(event.time_ms, &[("alternative_dir", q_dir)]);
                        }
                    }
                }
                SelfHit::Glob(operand) => {
                    let candidate = self.entry(Class::ZshGlob, &[]);
                    candidate.fail(place, event, event.pointer.clone(), bytes);
                    candidate.vote("example", &operand);
                }
                SelfHit::Equals => {
                    self.entry(Class::ZshEquals, &[]).fail(
                        place,
                        event,
                        event.pointer.clone(),
                        bytes,
                    );
                }
            }
        }
    }

    fn corrected(&mut self, thread: &Thread, at: usize) {
        let event = thread.events[at];
        let Some(f) = event.simple() else {
            return;
        };
        let Status::Code(code) = event.status else {
            return;
        };
        if basename(f.program()) == "justless" {
            return;
        }
        if let Some(runner) = empty_run(event, f) {
            let found = find(thread, at, true, |g_event, g| {
                empty_tests(runner, f, g_event, g)
            });
            if let Some((g, outcome)) = found {
                let pointer = test_pointer(event);
                self.record(thread, at, g, outcome, pointer, None);
            }
            return;
        }
        if code == 0 && !f.masked {
            // `kubectl get` exits 0 when printing "No resources found in <ns> namespace.".
            if basename(f.program()) == "kubectl" {
                let hits = thread.hits(at);
                if let Some((hit, pointer)) = hits
                    .iter()
                    .find(|(hit, _)| matches!(hit, Hit::KubectlEmptyNamespace(_)))
                    .cloned()
                    && let Some((g, outcome)) = find(thread, at, false, |g_event, g| {
                        if thread_has(thread, g_event, &hit) {
                            return None;
                        }
                        kubectl_option(&hit, f, g)
                    })
                {
                    self.record(thread, at, g, outcome, pointer, Some(&hit));
                }
            }
            return;
        }
        if query_exit(f, code) {
            return;
        }
        if thread.hits(at).is_empty() {
            if code != 0 && !test_run(f, event) {
                // Any failure text that names the flag the correction adds. A failed test
                // run is left out: cargo's `to rerun pass --lib` is not a missing option.
                let found = find(thread, at, false, |_, g| missing_option(f, g, None, event));
                if let Some((g, outcome)) = found {
                    self.record(thread, at, g, outcome, event.pointer.clone(), None);
                }
            }
            return;
        }
        let hits = thread.hits(at).to_vec();
        for (hit, pointer) in &hits {
            let direct = find(thread, at, false, |g_event, g| {
                if g.masked && thread_has(thread, g_event, hit) {
                    return None;
                }
                pair(hit, event, f, code, g)
            });
            let prereq = find_prereq(thread, at, hit, f);
            let found = match (direct, prereq) {
                (Some(a), Some(b)) => Some(if a.0 <= b.0 { a } else { b }),
                (Some(a), None) | (None, Some(a)) => Some(a),
                (None, None) => None,
            };
            if let Some((g, outcome)) = found {
                self.record(thread, at, g, outcome, pointer.clone(), Some(hit));
                return;
            }
        }
    }

    fn record(
        &mut self,
        thread: &Thread,
        at: usize,
        g: usize,
        outcome: Outcome,
        pointer: Pointer,
        hit: Option<&Hit>,
    ) {
        let event = thread.events[at];
        let correction = thread.events[g];
        let first = self.skipped.insert((thread.index, g));
        if outcome.nested {
            self.nested_checkout += u64::from(first);
            return;
        }
        let event_raw = bazel_privacy_raw(&event.raw, event.simple());
        let corr_raw = bazel_privacy_raw(&correction.raw, correction.simple());
        if privacy::unsafe_command(&event_raw, &event.env, self.root)
            || privacy::unsafe_command(&corr_raw, &correction.env, self.root)
            || justless_core::redact::finds_secret(&event.raw)
            || justless_core::redact::finds_secret(&correction.raw)
            || event
                .env
                .iter()
                .any(|e| justless_core::redact::finds_secret(e))
            || correction
                .env
                .iter()
                .any(|e| justless_core::redact::finds_secret(e))
        {
            self.credentials += u64::from(first);
            return;
        }
        if outcome.typo {
            self.typos += u64::from(first);
            return;
        }
        let f = event.simple().expect("simple failure");
        let candidate = self.entry(outcome.class, &outcome.key);
        candidate.fail((thread.index, at), event, pointer, event.failure_bytes);
        candidate.correct((thread.index, g));
        candidate.context(event.time_ms, &outcome.context);
        if let Some(wrong) = outcome.wrong {
            candidate.expect(wrong);
        }
        // Identical failures just before this one belong to the same episode.
        for before in (0..at).rev() {
            let earlier = thread.events[before];
            if earlier.status == Status::Unknown {
                continue;
            }
            let same = earlier
                .simple()
                .is_some_and(|cmd| cmd.argv == f.argv && cmd.same_place(f))
                && earlier.status != Status::Code(0)
                && hit.is_none_or(|hit| thread.has(before, hit));
            if !same {
                break;
            }
            let pointer = hit
                .and_then(|hit| {
                    thread
                        .hits(before)
                        .iter()
                        .find(|(seen, _)| {
                            std::mem::discriminant(seen) == std::mem::discriminant(hit)
                        })
                        .map(|(_, pointer)| pointer.clone())
                })
                .unwrap_or_else(|| earlier.pointer.clone());
            candidate.fail(
                (thread.index, before),
                earlier,
                pointer,
                earlier.failure_bytes,
            );
        }
    }

    fn recurring_failures(&mut self, thread: &Thread, at: usize) {
        let event = thread.events[at];
        let Some(f) = event.simple() else {
            return;
        };
        let Status::Code(code) = event.status else {
            return;
        };
        if basename(f.program()) == "justless" {
            return;
        }
        let words = events::unwrap(&f.argv);
        let Some(first) = words.first() else {
            return;
        };
        let program = basename(first);
        // Most failure extractors only apply to failed runs; `trivy` and `kubectl`/`oc`
        // events may exit 0 while still reporting findings or Warning events.
        if code == 0 && !f.masked && !matches!(program, "trivy" | "kubectl" | "oc") {
            return;
        }
        let findings = recurring_failures_in_event(f, event);
        if findings.is_empty() {
            return;
        }
        let event_raw = bazel_privacy_raw(&event.raw, Some(f));
        if privacy::unsafe_command(&event_raw, &event.env, self.root)
            || justless_core::redact::finds_secret(&event.raw)
            || event
                .env
                .iter()
                .any(|e| justless_core::redact::finds_secret(e))
        {
            if self.skipped.insert((thread.index, at)) {
                self.credentials += 1;
            }
            return;
        }
        for (key, pointer) in findings {
            if key.iter().any(|(_, val)| {
                (!val.is_empty() && !val.split(' ').all(privacy::safe_token))
                    || justless_core::redact::finds_secret(val)
            }) {
                continue;
            }
            let candidate = self.entry(Class::RecurringFailure, &key);
            candidate.fail((thread.index, at), event, pointer, event.failure_bytes);
            candidate.context(event.time_ms, &[("dir", f.dir.clone())]);
            candidate.expect(Wrong::cmd(f));
        }
    }
}

/// Cap recurring-failure candidates emitted per single command run so large
/// audit/lint scans stay focused and bounded.
const MAX_RECURRING_PER_EVENT: usize = 4;

static GO_FAIL_TEST: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^---\s*FAIL:\s+([A-Za-z0-9_.-]+)").expect("go fail test pattern")
});
static GO_RACE_FILE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"([A-Za-z0-9_.-]+\.go):\d+").expect("go race file pattern"));
static NEXTEST_FAILURE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?m)^\s*(TIMEOUT|SIGSEGV|LEAK-FAIL)\s+\[\s*\d+(?:\.\d+)?s\s*\]\s+(?:\(\d+/\d+\)\s+|\[retry\s+\d+/\d+\]\s+)?([A-Za-z0-9_.-]+(?:::[A-Za-z0-9_.-]+)*)\s+([A-Za-z0-9_:.-]+)\s*$",
    )
    .expect("nextest failure pattern")
});
static RUST_PANIC_TEST: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^thread '([A-Za-z0-9_:.-]+)' panicked at\b").expect("rust panic test pattern")
});
static RUST_FAIL_HEADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^---- ([A-Za-z0-9_:.-]+) stdout ----$").expect("rust fail header pattern")
});
static TRIVY_FINDING_ID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\b(CVE-\d{4}-\d{4,7}|GHSA-[a-z0-9]{4}-[a-z0-9]{4}-[a-z0-9]{4}|AVD-[A-Z0-9]+-\d{4}|(?:DS|KSV|AWS|GCP|AZU)\d{3,4})\b",
    )
    .expect("trivy finding id pattern")
});
static CHECKOV_FINDING_ID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^Check:\s+(CKV2?_[A-Z0-9_]+):").expect("checkov finding id pattern")
});
static OXLINT_RULE_PAREN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^\s*[×✖!⚠x]\x{fe0f}?\s+([A-Za-z0-9_@/-]+)\(([A-Za-z0-9_./-]+)\):")
        .expect("oxlint paren rule pattern")
});
static OXLINT_RULE_SLASH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^\s*[×✖!⚠x]\x{fe0f}?\s+([a-z][a-z0-9_-]*/[a-z][a-z0-9_./-]+):")
        .expect("oxlint slash rule pattern")
});
static TF_VALIDATE_ERROR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^Error:\s+([^\r\n]+)$").expect("tf validate error pattern"));
static PIP_AUDIT_ID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\b(PYSEC-\d{4}-\d{1,6}|GHSA-[a-z0-9]{4}-[a-z0-9]{4}-[a-z0-9]{4}|CVE-\d{4}-\d{4,7})\b",
    )
    .expect("pip-audit id pattern")
});
static BUNDLE_AUDIT_ADVISORY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?m)^Advisory:\s+(CVE-\d{4}-\d{4,7}|GHSA-[a-z0-9]{4}-[a-z0-9]{4}-[a-z0-9]{4}|OSV-[A-Za-z0-9-]+)\b",
    )
    .expect("bundle-audit advisory pattern")
});
static RUSTSEC_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(RUSTSEC-\d{4}-\d{4})\b").expect("rustsec id pattern"));
static CARGO_DENY_DIAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^(?:error|warning)\[([A-Za-z][A-Za-z0-9_-]{1,40})\]:")
        .expect("cargo-deny diagnostic pattern")
});
static CARGO_DENY_COMPACT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^\s*(?:error|warning)\s+([A-Za-z][A-Za-z0-9_-]{1,40})\s+×\d+")
        .expect("cargo-deny compact pattern")
});
static CARGO_DENY_SUMMARY_FAILED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(advisories|bans|licenses|sources)\s+FAILED\b")
        .expect("cargo-deny summary failed pattern")
});

/// Closed allowlist of `kubectl events` / `oc events` `Warning` reasons mined
/// into recurring rules so pod names, namespaces, and message secrets never leak.
const KUBECTL_WARNING_REASONS: &[&str] = &[
    "FailedScheduling",
    "CrashLoopBackOff",
    "OOMKilled",
    "FailedMount",
    "BackOff",
    "Unhealthy",
];

/// Closed allowlist of `cargo-deny` diagnostic codes across `advisories`,
/// `bans`, `licenses`, and `sources`.
const CARGO_DENY_CODES: &[&str] = &[
    // advisories
    "advisories",
    "vulnerability",
    "unmaintained",
    "unsound",
    "notice",
    "yanked",
    "advisory-not-detected",
    "yanked-not-detected",
    "unsound-not-detected",
    "unmaintained-not-detected",
    "unmatched-advisory",
    "unknown-advisory",
    // bans
    "bans",
    "banned",
    "not-allowed",
    "duplicate",
    "wildcards",
    "unmatched-skip",
    "unmatched-skip-root",
    "unmatched-bypass",
    "unmatched-path-bypass",
    "unmatched-wrapper",
    "unnecessary-skip",
    "features-enabled",
    "feature-banned",
    "feature-not-explicitly-allowed",
    "default-feature-enabled",
    "checksum-mismatch",
    "detected-executable",
    "detected-executable-script",
    "build-script-not-allowed",
    // licenses
    "licenses",
    "rejected",
    "unlicensed",
    "parse-error",
    "license-not-encountered",
    "license-exception-not-encountered",
    "missing-clarification-file",
    "invalid-clarification-file",
    "invalid-license-expression",
    "deprecated-license-id",
    "unknown-license-id",
    // sources
    "sources",
    "source-not-allowed",
    "unmatched-source",
    "unmatched-organization",
    "unmatched-allow-source",
    "git-source-underspecified",
];

fn is_cargo_deny_code(code: &str) -> bool {
    if CARGO_DENY_CODES.contains(&code) {
        return true;
    }
    let bytes = code.as_bytes();
    if bytes.len() == 4
        && matches!(bytes[0], b'A' | b'B' | b'L' | b'S')
        && bytes[1..].iter().all(u8::is_ascii_digit)
    {
        return true;
    }
    RUSTSEC_ID
        .find(code)
        .is_some_and(|m| m.start() == 0 && m.end() == code.len())
}

fn skip_cargo_global_flags(words: &[String]) -> &[String] {
    let mut i = 1;
    if words.get(i).is_some_and(|w| w.starts_with('+')) {
        i += 1;
    }
    while i < words.len() {
        let arg = words[i].as_str();
        if matches!(
            arg,
            "-q" | "--quiet"
                | "-v"
                | "-vv"
                | "--verbose"
                | "--locked"
                | "--frozen"
                | "--offline"
                | "--color=auto"
                | "--color=always"
                | "--color=never"
        ) || (arg.starts_with("-Z") && arg.len() > 2)
        {
            i += 1;
        } else if matches!(arg, "--color" | "-Z") && i + 1 < words.len() {
            i += 2;
        } else {
            break;
        }
    }
    &words[i..]
}

fn cargo_deny_has_check(tail: &[String]) -> bool {
    let mut i = 0;
    while i < tail.len() {
        let arg = tail[i].as_str();
        if arg == "--" {
            break;
        }
        if matches!(
            arg,
            "-f" | "--format"
                | "-L"
                | "--log-level"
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
        ) {
            i += 2;
            continue;
        }
        if arg.starts_with('-') {
            i += 1;
            continue;
        }
        return arg == "check";
    }
    false
}

fn kubectl_events_stem(program: &str, words: &[String]) -> Option<&'static str> {
    let mut i = 1;
    while i < words.len() {
        let arg = words[i].as_str();
        if matches!(
            arg,
            "-n" | "--namespace" | "--context" | "--kubeconfig" | "--cluster"
        ) && i + 1 < words.len()
        {
            i += 2;
        } else if matches!(
            arg,
            "-A" | "--all-namespaces" | "--insecure-skip-tls-verify"
        ) || arg.starts_with("--namespace=")
            || arg.starts_with("--context=")
            || arg.starts_with("--kubeconfig=")
            || arg.starts_with("--cluster=")
        {
            i += 1;
        } else {
            break;
        }
    }
    let tail = &words[i..];
    let is_events = match tail.first().map(String::as_str) {
        Some("events") => true,
        Some("get") => matches!(
            tail.get(1).map(String::as_str),
            Some("events" | "event" | "ev")
        ),
        _ => false,
    };
    is_events.then_some(if program == "oc" {
        "oc events"
    } else {
        "kubectl events"
    })
}

fn extract_kubectl_warning_reasons(body: &str) -> Vec<&'static str> {
    let mut reasons = Vec::new();
    for line in body.lines() {
        let mut iter = line.split_whitespace();
        while let Some(tok) = iter.next() {
            if tok == "Normal" {
                break;
            }
            if tok == "Warning" {
                if let Some(next) = iter.next() {
                    let clean = next.trim_end_matches(':');
                    if let Some(&canonical) = KUBECTL_WARNING_REASONS
                        .iter()
                        .find(|&&reason| reason == clean)
                        && !reasons.contains(&canonical)
                    {
                        reasons.push(canonical);
                    }
                }
                break;
            }
        }
        if reasons.len() >= MAX_RECURRING_PER_EVENT {
            break;
        }
    }
    reasons
}

fn extract_proptest_targets(body: &str) -> Vec<String> {
    if !body.contains("Test failed:") || !body.contains("minimal failing input:") {
        return Vec::new();
    }
    let mut targets = Vec::new();
    let mut search_from = 0usize;
    while let Some(rel) = body[search_from..].find("minimal failing input:") {
        let pos = search_from + rel;
        let win_start = body.ceil_char_boundary(pos.saturating_sub(4096).max(search_from));
        let window = &body[win_start..pos];
        if window.contains("Test failed:") {
            let target = RUST_PANIC_TEST
                .captures_iter(window)
                .last()
                .or_else(|| RUST_FAIL_HEADER.captures_iter(window).last())
                .map(|c| c[1].to_owned())
                .filter(|t| privacy::safe_token(t) && !justless_core::redact::finds_secret(t))
                .unwrap_or_default();
            if !targets.contains(&target) {
                targets.push(target);
            }
            if targets.len() >= MAX_RECURRING_PER_EVENT {
                break;
            }
        }
        search_from = pos + "minimal failing input:".len();
    }
    targets
}

fn extract_cargo_deny_codes(body: &str) -> Vec<String> {
    let mut codes = Vec::new();
    for cap in CARGO_DENY_DIAG
        .captures_iter(body)
        .chain(CARGO_DENY_COMPACT.captures_iter(body))
    {
        let code = cap[1].to_owned();
        if is_cargo_deny_code(&code) && privacy::safe_token(&code) && !codes.contains(&code) {
            codes.push(code);
            if codes.len() >= MAX_RECURRING_PER_EVENT {
                return codes;
            }
        }
    }
    if codes.is_empty() {
        for cap in CARGO_DENY_SUMMARY_FAILED.captures_iter(body) {
            let check_name = cap[1].to_owned();
            if is_cargo_deny_code(&check_name) && !codes.contains(&check_name) {
                codes.push(check_name);
                if codes.len() >= MAX_RECURRING_PER_EVENT {
                    break;
                }
            }
        }
    }
    codes
}

fn terraform_validate_error_slug(title: &str) -> Option<&'static str> {
    let t = title.trim();
    if t.starts_with("Reference to undeclared input variable") {
        Some("undeclared-input-variable")
    } else if t.starts_with("Reference to undeclared resource") {
        Some("undeclared-resource")
    } else if t.starts_with("Reference to undeclared local value") {
        Some("undeclared-local-value")
    } else if t.starts_with("Reference to undeclared module") {
        Some("undeclared-module")
    } else if t.starts_with("Unsupported argument") {
        Some("unsupported-argument")
    } else if t.starts_with("Missing required argument") {
        Some("missing-required-argument")
    } else if t.starts_with("Unsupported block type") {
        Some("unsupported-block-type")
    } else if t.starts_with("Duplicate resource") {
        Some("duplicate-resource")
    } else if t.starts_with("Duplicate variable") {
        Some("duplicate-variable")
    } else if t.starts_with("Duplicate output") {
        Some("duplicate-output")
    } else if t.starts_with("Invalid reference") {
        Some("invalid-reference")
    } else if t.starts_with("Invalid function argument") {
        Some("invalid-function-argument")
    } else if t.starts_with("Incorrect attribute value type") {
        Some("incorrect-attribute-type")
    } else if t.starts_with("Invalid block definition")
        || t.starts_with("Argument or block definition required")
    {
        Some("invalid-hcl-syntax")
    } else {
        None
    }
}

fn trivy_stem(words: &[String]) -> String {
    let mut i = 1;
    while i < words.len() {
        let arg = words[i].as_str();
        if matches!(arg, "-c" | "--config" | "--cache-dir" | "--timeout") {
            i += 2;
        } else if arg.starts_with('-') {
            i += 1;
        } else {
            return match arg {
                "fs" | "config" | "repo" | "image" => format!("trivy {arg}"),
                _ => "trivy".to_owned(),
            };
        }
    }
    "trivy".to_owned()
}

fn terraform_validate_stem(program: &str, words: &[String]) -> Option<String> {
    let mut i = 1;
    while i < words.len() {
        let arg = words[i].as_str();
        if matches!(arg, "-chdir" | "--terragrunt-working-dir" | "--working-dir") {
            i += 2;
        } else if arg.starts_with('-') {
            i += 1;
        } else if arg == "validate" {
            return Some(format!("{program} validate"));
        } else if program == "terragrunt"
            && arg == "run-all"
            && words.get(i + 1).map(String::as_str) == Some("validate")
        {
            return Some("terragrunt validate".to_owned());
        } else {
            return None;
        }
    }
    None
}

type RecurringKey = Vec<(&'static str, String)>;

fn push_recurring(out: &mut Vec<(RecurringKey, Pointer)>, key: RecurringKey, pointer: &Pointer) {
    if out.len() < MAX_RECURRING_PER_EVENT && !out.iter().any(|(seen, _)| *seen == key) {
        out.push((key, pointer.clone()));
    }
}

/// Extract bounded, normalized, allowlisted Wave 27–34 recurring failure keys
/// from one event's output streams.
fn recurring_failures_in_event(cmd: &Cmd, event: &Event) -> Vec<(RecurringKey, Pointer)> {
    let words = events::unwrap(&cmd.argv);
    let Some(first) = words.first() else {
        return Vec::new();
    };
    let program = basename(first);
    let cargo_tail = (program == "cargo").then(|| skip_cargo_global_flags(words));
    let sub = cargo_tail
        .and_then(|tail| tail.first().map(String::as_str))
        .or_else(|| words.get(1).map(String::as_str));

    let mut out: Vec<(RecurringKey, Pointer)> = Vec::new();

    for text in &event.texts {
        if text.body.is_empty() || out.len() >= MAX_RECURRING_PER_EVENT {
            continue;
        }
        let pointer = match &text.run {
            Some(id) => Pointer::Run {
                id: id.clone(),
                stream: text.stream,
            },
            None => event.pointer.clone(),
        };
        let normalized = normalize_error_text(&text.body);
        let body = normalized.as_ref();

        match (program, sub) {
            ("go", Some("test")) if body.contains("WARNING: DATA RACE") => {
                let target = GO_FAIL_TEST
                    .captures(body)
                    .map(|c| c[1].to_owned())
                    .or_else(|| {
                        body.find("WARNING: DATA RACE").and_then(|pos| {
                            GO_RACE_FILE
                                .captures(&body[pos..])
                                .map(|c| basename(&c[1]).to_owned())
                        })
                    })
                    .filter(|t| privacy::safe_token(t))
                    .unwrap_or_default();
                push_recurring(
                    &mut out,
                    vec![
                        ("kind", "go_data_race".to_owned()),
                        ("stem", "go test".to_owned()),
                        ("target", target),
                    ],
                    &pointer,
                );
            }
            ("cargo", Some("nextest")) => {
                for cap in NEXTEST_FAILURE.captures_iter(body) {
                    let status = cap[1].to_owned();
                    let target = cap[3].to_owned();
                    if privacy::safe_token(&target) {
                        push_recurring(
                            &mut out,
                            vec![
                                ("kind", "nextest_failure".to_owned()),
                                ("stem", "cargo nextest".to_owned()),
                                ("status", status),
                                ("target", target),
                            ],
                            &pointer,
                        );
                    }
                }
                if body.contains("Diff < left / right > :") {
                    let target = RUST_PANIC_TEST
                        .captures(body)
                        .or_else(|| RUST_FAIL_HEADER.captures(body))
                        .map(|c| c[1].to_owned())
                        .filter(|t| privacy::safe_token(t))
                        .unwrap_or_default();
                    push_recurring(
                        &mut out,
                        vec![
                            ("kind", "pretty_assertions".to_owned()),
                            ("stem", "cargo nextest".to_owned()),
                            ("target", target),
                        ],
                        &pointer,
                    );
                }
                for target in extract_proptest_targets(body) {
                    push_recurring(
                        &mut out,
                        vec![
                            ("kind", "proptest_failure".to_owned()),
                            ("stem", "cargo nextest".to_owned()),
                            ("target", target),
                        ],
                        &pointer,
                    );
                }
            }
            ("cargo", Some("test")) => {
                if body.contains("Diff < left / right > :") {
                    let target = RUST_PANIC_TEST
                        .captures(body)
                        .or_else(|| RUST_FAIL_HEADER.captures(body))
                        .map(|c| c[1].to_owned())
                        .filter(|t| privacy::safe_token(t))
                        .unwrap_or_default();
                    push_recurring(
                        &mut out,
                        vec![
                            ("kind", "pretty_assertions".to_owned()),
                            ("stem", "cargo test".to_owned()),
                            ("target", target),
                        ],
                        &pointer,
                    );
                }
                for target in extract_proptest_targets(body) {
                    push_recurring(
                        &mut out,
                        vec![
                            ("kind", "proptest_failure".to_owned()),
                            ("stem", "cargo test".to_owned()),
                            ("target", target),
                        ],
                        &pointer,
                    );
                }
            }
            ("cargo", Some("audit")) => {
                let audit_sub = cargo_tail.and_then(|tail| tail.get(1)).map(String::as_str);
                if !matches!(audit_sub, Some("fix" | "fetch")) {
                    for cap in RUSTSEC_ID.captures_iter(body) {
                        let advisory = cap[1].to_owned();
                        if privacy::safe_token(&advisory) {
                            push_recurring(
                                &mut out,
                                vec![
                                    ("kind", "audit_vuln".to_owned()),
                                    ("stem", "cargo audit".to_owned()),
                                    ("advisory", advisory),
                                ],
                                &pointer,
                            );
                        }
                    }
                }
            }
            ("cargo", Some("deny"))
                if cargo_tail
                    .and_then(|tail| tail.get(1..))
                    .is_some_and(cargo_deny_has_check) =>
            {
                for code in extract_cargo_deny_codes(body) {
                    push_recurring(
                        &mut out,
                        vec![
                            ("kind", "cargo_deny".to_owned()),
                            ("stem", "cargo deny check".to_owned()),
                            ("code", code),
                        ],
                        &pointer,
                    );
                }
            }
            ("cargo-deny", _) if cargo_deny_has_check(&words[1..]) => {
                for code in extract_cargo_deny_codes(body) {
                    push_recurring(
                        &mut out,
                        vec![
                            ("kind", "cargo_deny".to_owned()),
                            ("stem", "cargo deny check".to_owned()),
                            ("code", code),
                        ],
                        &pointer,
                    );
                }
            }
            (prog @ ("kubectl" | "oc"), _) => {
                if let Some(stem_str) = kubectl_events_stem(prog, words) {
                    for reason in extract_kubectl_warning_reasons(body) {
                        push_recurring(
                            &mut out,
                            vec![
                                ("kind", "kubectl_warning".to_owned()),
                                ("stem", stem_str.to_owned()),
                                ("reason", reason.to_owned()),
                            ],
                            &pointer,
                        );
                    }
                }
            }
            ("trivy", _) => {
                let stem_str = trivy_stem(words);
                for cap in TRIVY_FINDING_ID.captures_iter(body) {
                    let rule = cap[1].to_owned();
                    if privacy::safe_token(&rule) {
                        push_recurring(
                            &mut out,
                            vec![
                                ("kind", "trivy_finding".to_owned()),
                                ("stem", stem_str.clone()),
                                ("rule", rule),
                            ],
                            &pointer,
                        );
                    }
                }
            }
            ("checkov", _) => {
                for cap in CHECKOV_FINDING_ID.captures_iter(body) {
                    let rule = cap[1].to_owned();
                    if privacy::safe_token(&rule) {
                        push_recurring(
                            &mut out,
                            vec![
                                ("kind", "checkov_finding".to_owned()),
                                ("stem", "checkov".to_owned()),
                                ("rule", rule),
                            ],
                            &pointer,
                        );
                    }
                }
            }
            ("oxlint", _) => {
                for cap in OXLINT_RULE_PAREN.captures_iter(body) {
                    let plugin = cap[1].trim_start_matches('@');
                    let rule = format!("{plugin}/{}", &cap[2]);
                    if privacy::safe_token(&rule) {
                        push_recurring(
                            &mut out,
                            vec![
                                ("kind", "oxlint_rule".to_owned()),
                                ("stem", "oxlint".to_owned()),
                                ("rule", rule),
                            ],
                            &pointer,
                        );
                    }
                }
                for cap in OXLINT_RULE_SLASH.captures_iter(body) {
                    let rule = cap[1].to_owned();
                    if privacy::safe_token(&rule) {
                        push_recurring(
                            &mut out,
                            vec![
                                ("kind", "oxlint_rule".to_owned()),
                                ("stem", "oxlint".to_owned()),
                                ("rule", rule),
                            ],
                            &pointer,
                        );
                    }
                }
            }
            (prog @ ("terraform" | "tofu" | "terragrunt"), _) => {
                if let Some(stem_str) = terraform_validate_stem(prog, words) {
                    for cap in TF_VALIDATE_ERROR.captures_iter(body) {
                        if let Some(slug) = terraform_validate_error_slug(&cap[1]) {
                            push_recurring(
                                &mut out,
                                vec![
                                    ("kind", "terraform_validate".to_owned()),
                                    ("stem", stem_str.clone()),
                                    ("error", slug.to_owned()),
                                ],
                                &pointer,
                            );
                        }
                    }
                }
            }
            ("pip-audit", _) => {
                for cap in PIP_AUDIT_ID.captures_iter(body) {
                    let advisory = cap[1].to_owned();
                    if privacy::safe_token(&advisory) {
                        push_recurring(
                            &mut out,
                            vec![
                                ("kind", "audit_vuln".to_owned()),
                                ("stem", "pip-audit".to_owned()),
                                ("advisory", advisory),
                            ],
                            &pointer,
                        );
                    }
                }
            }
            ("bundle-audit" | "bundler-audit", _) | ("bundle" | "bundler", Some("audit")) => {
                for cap in BUNDLE_AUDIT_ADVISORY.captures_iter(body) {
                    let advisory = cap[1].to_owned();
                    if privacy::safe_token(&advisory) {
                        push_recurring(
                            &mut out,
                            vec![
                                ("kind", "audit_vuln".to_owned()),
                                ("stem", "bundle-audit".to_owned()),
                                ("advisory", advisory),
                            ],
                            &pointer,
                        );
                    }
                }
                if body.contains("Insecure Source URI found:") {
                    push_recurring(
                        &mut out,
                        vec![
                            ("kind", "audit_vuln".to_owned()),
                            ("stem", "bundle-audit".to_owned()),
                            ("advisory", "insecure-source-uri".to_owned()),
                        ],
                        &pointer,
                    );
                }
            }
            _ => {}
        }
    }
    out
}

/// Whether `word` is a workspace-local Bazel target/package label (`//pkg:target`,
/// `//:target`, `//pkg/...`, `//...`). External repos (`@repo//...`), UNC paths
/// without `:`, and parent traversals (`..`) are rejected.
fn is_bazel_target_word(word: &str) -> bool {
    let Some(rest) = word.strip_prefix("//") else {
        return false;
    };
    !rest.is_empty()
        && !rest.starts_with('/')
        && !rest.split('/').any(|part| part == "..")
        && !word.contains("://")
        && (rest.contains(':') || rest == "..." || rest.ends_with("/..."))
}

/// Strip leading `//` from workspace-local Bazel targets in `bazel`/`bazelisk`
/// commands before `privacy::unsafe_command` so Bazel labels are not mistaken
/// for out-of-workspace filesystem paths. Every other word (including flags,
/// credentials, and real `/abs/paths`) is passed through verbatim.
fn bazel_privacy_raw<'a>(raw: &'a str, cmd: Option<&Cmd>) -> std::borrow::Cow<'a, str> {
    let is_bazel = cmd.is_some_and(|c| matches!(basename(c.program()), "bazel" | "bazelisk"));
    if !is_bazel || !raw.contains("//") {
        return std::borrow::Cow::Borrowed(raw);
    }
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while !rest.is_empty() {
        let ws = rest
            .find(|c: char| !c.is_whitespace())
            .unwrap_or(rest.len());
        out.push_str(&rest[..ws]);
        rest = &rest[ws..];
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let word = &rest[..end];
        let trimmed = word.trim_matches(['\'', '"']);
        if is_bazel_target_word(trimmed)
            && let Some(pos) = word.find("//")
        {
            out.push_str(&word[..pos]);
            out.push_str(&word[pos + 2..]);
        } else {
            out.push_str(word);
        }
        rest = &rest[end..];
    }
    std::borrow::Cow::Owned(out)
}

fn thread_has(thread: &Thread, event: &Event, kind: &Hit) -> bool {
    let at = thread
        .events
        .iter()
        .position(|e| std::ptr::eq(*e, event))
        .expect("event in thread");
    thread.has(at, kind)
}

/// Scan later events in the thread within the time and event window.
fn scan_window<'e, T>(
    thread: &Thread<'e>,
    at: usize,
    any_status: bool,
    mut check: impl FnMut(usize, &'e Event) -> Option<T>,
) -> Option<T> {
    let start = thread.events[at].time_ms;
    let mut seen = 0;
    for (later, &event) in thread.events.iter().enumerate().skip(at + 1) {
        if event.time_ms.saturating_sub(start) > WINDOW_MS {
            break;
        }
        if event.status == Status::Unknown {
            continue;
        }
        seen += 1;
        if seen > WINDOW_EVENTS {
            break;
        }
        if !any_status && event.status != Status::Code(0) {
            continue;
        }
        if let Some(found) = check(later, event) {
            return Some(found);
        }
    }
    None
}

/// The first later event in the thread, within the window, that pairs with event `at`.
fn find<'e>(
    thread: &Thread<'e>,
    at: usize,
    any_status: bool,
    mut pair: impl FnMut(&'e Event, &'e Cmd) -> Option<Outcome>,
) -> Option<(usize, Outcome)> {
    scan_window(thread, at, any_status, |later, event| {
        Some((later, pair(event, event.simple()?)?))
    })
}

/// The first later successful prerequisite command (standalone or inside a chain)
/// in the same directory within the window, provided an immediate retry of `f` did
/// not fail again with the same hit.
fn find_prereq(thread: &Thread, at: usize, hit: &Hit, f: &Cmd) -> Option<(usize, Outcome)> {
    if !matches!(
        hit,
        Hit::FlutterPubGet
            | Hit::DartCodegen
            | Hit::TerraformUpgrade
            | Hit::TerraformInit
            | Hit::TerraformWorkspace(_)
            | Hit::TerraformWorkspaceError
            | Hit::TflintInit
            | Hit::HelmDeps
            | Hit::CargoDenyFetch
            | Hit::BundleInstall
            | Hit::KubectlContext
            | Hit::DockerDaemon
            | Hit::UvSync
            | Hit::ModuleNotFound
    ) {
        return None;
    }
    scan_window(thread, at, false, |later, event| {
        for cmd in event.commands() {
            let Some(outcome) = prerequisite_step(hit, f, cmd) else {
                continue;
            };
            // Reject the prerequisite if `f` immediately fails again with the same hit.
            let still_broken = thread.events[later + 1..]
                .iter()
                .enumerate()
                .take(WINDOW_EVENTS)
                .any(|(offset, retry)| {
                    retry.time_ms.saturating_sub(event.time_ms) <= WINDOW_MS
                        && !matches!(retry.status, Status::Code(0) | Status::Unknown)
                        && retry
                            .simple()
                            .is_some_and(|c| c.argv == f.argv && c.same_place(f))
                        && thread.has(later + 1 + offset, hit)
                });
            if !still_broken {
                return Some((later, outcome));
            }
        }
        None
    })
}

fn pair(hit: &Hit, event: &Event, f: &Cmd, code: i32, g: &Cmd) -> Option<Outcome> {
    match hit {
        Hit::NoMakefile
        | Hit::NoCargoToml
        | Hit::NoPackageJson
        | Hit::NoPyproject
        | Hit::NoGoMod
        | Hit::NoPubspecYaml
        | Hit::NoTerraformConfig
        | Hit::NoChartYaml
        | Hit::NoBazelWorkspace
        | Hit::NoBuildZig
        | Hit::NoRakefile
        | Hit::NoGemfile => wrong_directory(hit, f, g),
        Hit::NoDockerfile => wrong_directory(hit, f, g).or_else(|| docker_option(hit, f, g)),
        Hit::NoRule(_) => wrong_directory(hit, f, g).or_else(|| unknown_target(hit, f, g)),
        Hit::CargoPackage(_)
        | Hit::CargoTarget(..)
        | Hit::NoSuchCommand(_)
        | Hit::MissingScript(_)
        | Hit::BazelTarget(_)
        | Hit::ZigStep(_)
        | Hit::RakeTask(_)
        | Hit::DockerTarget(_)
        | Hit::TerraformWorkspace(_)
        | Hit::UvPackage(_)
        | Hit::PnpmFilter => unknown_target(hit, f, g),
        Hit::UnknownOption(flag) => unknown_option(flag, f, g),
        Hit::RequiredOption(flag) => missing_option(f, g, Some(flag), event),
        Hit::TestPath(path) => wrong_test_path(path, f, code, g),
        Hit::WorkspaceProtocol | Hit::Corepack(_) => wrong_package_manager(hit, f, g),
        Hit::FlutterSdkMismatch | Hit::ModuleNotFound | Hit::DockerBuildx | Hit::BundlerExec => {
            toolchain_wrapper(hit, f, g)
        }
        Hit::TerraformUpgrade | Hit::TerraformStateLock => terraform_option(hit, f, g),
        Hit::KubectlNotFound | Hit::KubectlEmptyNamespace(_) | Hit::KubectlContext => {
            kubectl_option(hit, f, g)
        }
        Hit::DockerDaemon | Hit::DockerBuildFailed => docker_option(hit, f, g),
        Hit::FlutterPubGet
        | Hit::DartCodegen
        | Hit::TerraformInit
        | Hit::TerraformWorkspaceError
        | Hit::TflintInit
        | Hit::HelmDeps
        | Hit::CargoDenyFetch
        | Hit::BundleInstall
        | Hit::UvSync => None,
    }
}

fn uv_stem(argv: &[String]) -> String {
    match argv.get(1).map(String::as_str) {
        Some(sub) if !sub.starts_with('-') => format!("uv {sub}"),
        _ => "uv".to_owned(),
    }
}

fn wrong_directory(hit: &Hit, f: &Cmd, g: &Cmd) -> Option<Outcome> {
    if g.argv != f.argv || f.same_place(g) {
        return None;
    }
    let nested = f.checkout != g.checkout;
    if !nested && f.dir == g.dir {
        return None;
    }
    Some(
        Outcome::cmd(
            Class::WrongDirectory,
            vec![
                ("program", f.program().to_owned()),
                ("from", f.dir.clone()),
                ("to", g.dir.clone()),
            ],
            f,
        )
        .with_context(vec![
            ("manifest", hit.manifest()?.to_owned()),
            ("command", stem(&f.argv)),
        ])
        .with_nested(nested),
    )
}

/// Split a package-manager script invocation (`npm run X ...`, `npm test ...`,
/// or `pnpm|yarn|bun [run] X ...`) into `(manager, script, trailing_args)`.
fn script_invocation(argv: &[String]) -> Option<(&str, &str, &[String])> {
    let manager = basename(argv.first()?.as_str());
    if !MANAGERS.contains(&manager) {
        return None;
    }
    match argv.get(1).map(String::as_str) {
        Some("run") => {
            let script = argv.get(2)?.as_str();
            (!script.is_empty() && !script.starts_with('-')).then(|| (manager, script, &argv[3..]))
        }
        Some(word) if manager == "npm" => matches!(word, "test" | "start" | "stop" | "restart")
            .then(|| (manager, word, &argv[2..])),
        Some(word) if !word.is_empty() && !word.starts_with('-') => {
            Some((manager, word, &argv[2..]))
        }
        _ => None,
    }
}

fn missing_script(name: &str, f: &Cmd, g: &Cmd) -> Option<Outcome> {
    let (f_mgr, x, f_tail) = script_invocation(&f.argv)?;
    let (g_mgr, y, g_tail) = script_invocation(&g.argv)?;
    if f_mgr != g_mgr || x != name || y == x || f_tail != g_tail {
        return None;
    }
    Some(
        Outcome::new(
            Class::UnknownTarget,
            vec![
                ("kind", "script".to_owned()),
                ("stem", format!("{f_mgr} run")),
                ("name", x.to_owned()),
                ("replacement", y.to_owned()),
            ],
            Some(Wrong::Command {
                dir: f.dir.clone(),
                argv: canonical(&f.argv),
            }),
        )
        .with_dir(&g.dir)
        .with_typo(typo(x, y)),
    )
}

fn unknown_target(hit: &Hit, f: &Cmd, g: &Cmd) -> Option<Outcome> {
    if !f.same_place(g) {
        return None;
    }
    if let Hit::MissingScript(name) = hit {
        return missing_script(name, f, g);
    }
    let (before, after) = (canonical(&f.argv), canonical(&g.argv));
    let (index, wrong, right) = replaced(&before, &after)?;
    let program = f.program();
    let flag_of = |names: &[&str]| -> Option<(String, String, String)> {
        // `-p X`, `--package X` or `--package=X`.
        if index > 0 && names.contains(&before[index - 1].as_str()) {
            return Some((wrong.clone(), right.clone(), before[index - 1].clone()));
        }
        let (flag, x) = wrong.split_once('=')?;
        let (other, y) = right.split_once('=')?;
        (names.contains(&flag) && flag == other)
            .then(|| (x.to_owned(), y.to_owned(), flag.to_owned()))
    };
    let (kind, stem_text, x, y, context) = match hit {
        Hit::NoRule(name) if matches!(program, "make" | "gmake") && wrong == *name => {
            ("make", program.to_owned(), wrong, right, vec![])
        }
        Hit::CargoPackage(name) if program == "cargo" => {
            let (x, y, flag) = flag_of(&["-p", "--package"])?;
            (x == *name).then_some(())?;
            ("package", stem(&f.argv), x, y, vec![("flag", flag)])
        }
        Hit::CargoTarget(target, name) if program == "cargo" => {
            let long = format!("--{target}");
            let (x, y, flag) = flag_of(&[long.as_str()])?;
            (x == *name).then_some(())?;
            (
                "target",
                stem(&f.argv),
                x,
                y,
                vec![("flag", flag), ("target_kind", (*target).to_owned())],
            )
        }
        Hit::NoSuchCommand(name)
            if matches!(program, "cargo" | "git") && index == 1 && wrong == *name =>
        {
            ("subcommand", program.to_owned(), wrong, right, vec![])
        }
        Hit::TerraformWorkspace(name)
            if matches!(program, "terraform" | "tofu")
                && before.get(1).map(String::as_str) == Some("workspace")
                && before.get(2).map(String::as_str) == Some("select")
                && index == 3
                && wrong == *name =>
        {
            (
                "workspace",
                format!("{program} workspace select"),
                wrong,
                right,
                vec![],
            )
        }
        Hit::UvPackage(name) if program == "uv" => {
            let (x, y, flag) = flag_of(&["-p", "--package"])?;
            (x == *name).then_some(())?;
            ("package", uv_stem(&f.argv), x, y, vec![("flag", flag)])
        }
        Hit::PnpmFilter if program == "pnpm" => {
            let (x, y, flag) = flag_of(&["-F", "--filter"])?;
            ("filter", "pnpm".to_owned(), x, y, vec![("flag", flag)])
        }
        Hit::BazelTarget(name)
            if matches!(program, "bazel" | "bazelisk")
                && is_bazel_target_word(&wrong)
                && is_bazel_target_word(&right) =>
        {
            let wrong_norm = wrong.trim_start_matches("//");
            let right_norm = right.trim_start_matches("//");
            let matches_hit = wrong_norm == *name
                || wrong_norm.split(':').next() == Some(name.as_str())
                || wrong_norm.strip_suffix("/...") == Some(name.as_str());
            matches_hit.then_some(())?;
            (
                "bazel",
                stem(&f.argv),
                wrong_norm.to_owned(),
                right_norm.to_owned(),
                vec![],
            )
        }
        Hit::ZigStep(name)
            if program == "zig"
                && before.get(1).map(String::as_str) == Some("build")
                && index == 2
                && wrong == *name =>
        {
            ("zig", "zig build".to_owned(), wrong, right, vec![])
        }
        Hit::RakeTask(name) if program == "rake" && wrong == *name => {
            ("rake", "rake".to_owned(), wrong, right, vec![])
        }
        Hit::DockerTarget(name)
            if matches!(program, "docker" | "podman") && is_docker_build(&f.argv) =>
        {
            let (x, y, flag) = flag_of(&["--target"])?;
            (x == *name).then_some(())?;
            (
                "docker_target",
                docker_build_stem(&f.argv),
                x,
                y,
                vec![("flag", flag)],
            )
        }
        _ => return None,
    };
    if y.is_empty() || y.starts_with('-') {
        return None;
    }
    let is_typo = typo(&x, &y);
    Some(
        Outcome::new(
            Class::UnknownTarget,
            vec![
                ("kind", kind.to_owned()),
                ("stem", stem_text),
                ("name", x),
                ("replacement", y),
            ],
            Some(Wrong::Command {
                dir: f.dir.clone(),
                argv: before,
            }),
        )
        .with_context(context)
        .with_dir(&g.dir)
        .with_typo(is_typo),
    )
}

fn unknown_option(flag: &str, f: &Cmd, g: &Cmd) -> Option<Outcome> {
    if !flag.starts_with('-') || !f.same_place(g) || stem(&f.argv) != stem(&g.argv) {
        return None;
    }
    let index = f.argv.iter().position(|word| {
        word.strip_prefix(flag)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('='))
    })?;
    let replacement = if f.argv.len() == g.argv.len() {
        let (at, _, right) = replaced(&f.argv, &g.argv)?;
        (at == index && right.starts_with('-')).then(|| option_name(&right))?
    } else {
        let without = |width: usize| {
            let mut words = f.argv.clone();
            words.drain(index..(index + width).min(words.len()));
            words == g.argv
        };
        let takes_value = !f.argv[index].contains('=')
            && f.argv.get(index + 1).is_some_and(|w| !w.starts_with('-'));
        (without(1) || takes_value && without(2)).then(String::new)?
    };
    let is_typo = !replacement.is_empty()
        && typo(
            flag.trim_start_matches('-'),
            replacement.trim_start_matches('-'),
        );
    Some(
        Outcome::cmd(
            Class::UnknownOption,
            vec![
                ("stem", stem(&f.argv)),
                ("flag", flag.to_owned()),
                ("replacement", replacement),
            ],
            f,
        )
        .with_typo(is_typo),
    )
}

fn missing_option(f: &Cmd, g: &Cmd, required: Option<&String>, event: &Event) -> Option<Outcome> {
    if !f.same_place(g) || stem(&f.argv) != stem(&g.argv) || g.argv.len() <= f.argv.len() {
        return None;
    }
    let start = f
        .argv
        .iter()
        .zip(&g.argv)
        .position(|(a, b)| a != b)
        .unwrap_or(f.argv.len());
    let width = g.argv.len() - f.argv.len();
    if g.argv[start + width..] != f.argv[start..] {
        return None;
    }
    let added = &g.argv[start..start + width];
    let flag = option_name(&added[0]);
    if !flag.starts_with('-') || added[1..].iter().any(|word| word.starts_with('-')) {
        return None;
    }
    let named = match required {
        Some(required) => flag == *required,
        None => {
            flag.len() >= 3
                && event
                    .texts
                    .iter()
                    .any(|text| contains_word(&text.body, &flag))
        }
    };
    named.then(|| {
        Outcome::cmd(
            Class::MissingOption,
            vec![("stem", stem(&f.argv)), ("flag", flag)],
            f,
        )
    })
}

fn wrong_test_path(path: &str, f: &Cmd, code: i32, g: &Cmd) -> Option<Outcome> {
    let runner = events::runner(&f.argv)?;
    let valid = match runner {
        Runner::Pytest => code == 4,
        Runner::NodeTest | Runner::Mocha | Runner::Minitest | Runner::Zig => code != 0,
        Runner::Cargo | Runner::Nextest | Runner::Bazel => false,
    };
    if !valid || !f.same_place(g) || stem(&f.argv) != stem(&g.argv) {
        return None;
    }
    let target = node_id(path);
    let index = f.argv.iter().position(|word| {
        let word = node_id(word);
        path_like(word)
            && (word == target
                || target
                    .strip_suffix(word)
                    .is_some_and(|prefix| prefix.ends_with('/')))
    })?;
    let (at, wrong, right) = replaced(&f.argv, &g.argv)?;
    let (wrong, right) = (node_id(&wrong), node_id(&right));
    if at != index || !path_like(right) {
        return None;
    }
    let (from, to) = (parent(wrong), parent(right));
    if from.is_empty() || to.is_empty() || from == to {
        return None;
    }
    Some(
        Outcome::cmd(
            Class::WrongTestPath,
            vec![
                ("stem", stem(&f.argv)),
                ("from", from.to_owned()),
                ("to", to.to_owned()),
            ],
            f,
        )
        .with_dir(&f.dir)
        .with_typo(typo(from, to)),
    )
}

fn wrong_package_manager(hit: &Hit, f: &Cmd, g: &Cmd) -> Option<Outcome> {
    let (from, to) = (basename(f.program()), basename(g.program()));
    let valid = match hit {
        Hit::WorkspaceProtocol => from == "npm",
        Hit::Corepack(configured) => MANAGERS.contains(&from) && to == configured,
        _ => false,
    };
    if !valid
        || !MANAGERS.contains(&to)
        || from == to
        || !f.same_place(g)
        || manager_args(&f.argv[1..]) != manager_args(&g.argv[1..])
    {
        return None;
    }
    Some(
        Outcome::cmd(
            Class::WrongPackageManager,
            vec![("from", from.to_owned()), ("to", to.to_owned())],
            f,
        )
        .with_dir(&g.dir),
    )
}

fn prerequisite_step(hit: &Hit, f: &Cmd, g: &Cmd) -> Option<Outcome> {
    if !f.same_place(g) {
        return None;
    }
    let f_words = events::unwrap(&f.argv);
    let f_prog = basename(f_words.first()?);
    let f_sub = f_words.get(1).map(String::as_str).unwrap_or("");
    let g_words = events::unwrap(&g.argv);
    let g_prog = basename(g_words.first()?);
    let g_tail: Vec<&str> = g_words[1..].iter().map(String::as_str).collect();
    let fvm_prefix = if basename(g.program()) == "fvm" {
        "fvm "
    } else {
        ""
    };
    let mut context = vec![("dir", g.dir.clone())];

    let (kind, prereq, stem_text): (&'static str, String, String) = match hit {
        Hit::FlutterPubGet
            if matches!(f_prog, "flutter" | "dart")
                && !f_sub.is_empty()
                && f_sub != "pub"
                && matches!(g_prog, "flutter" | "dart")
                && matches!(g_tail.as_slice(), ["pub", "get", ..]) =>
        {
            (
                "pub_get",
                format!("{fvm_prefix}{g_prog} pub get"),
                stem(&f.argv),
            )
        }
        Hit::DartCodegen if matches!(f_prog, "flutter" | "dart") && !f_sub.is_empty() => {
            let base = match (g_prog, g_tail.as_slice()) {
                ("dart", ["run", "build_runner", "build", ..]) => "dart run build_runner build",
                ("flutter", ["pub", "run", "build_runner", "build", ..]) => {
                    "flutter pub run build_runner build"
                }
                _ => return None,
            };
            let delete_flag = if g_tail
                .iter()
                .any(|w| matches!(*w, "--delete-conflicting-outputs" | "-d"))
            {
                " --delete-conflicting-outputs"
            } else {
                ""
            };
            (
                "build_runner",
                format!("{fvm_prefix}{base}{delete_flag}"),
                stem(&f.argv),
            )
        }
        Hit::TerraformInit | Hit::TerraformUpgrade
            if matches!(f_prog, "terraform" | "tofu" | "terragrunt")
                && !f_sub.is_empty()
                && f_sub != "init"
                && g_prog == f_prog =>
        {
            let run_all = match g_tail.as_slice() {
                ["init", ..] => false,
                ["run-all", "init", ..] => true,
                _ => return None,
            };
            let base = if run_all {
                format!("{g_prog} run-all init")
            } else {
                format!("{g_prog} init")
            };
            let (kind, prereq) = if g_tail.contains(&"-upgrade") {
                ("tf_upgrade", format!("{base} -upgrade"))
            } else if matches!(hit, Hit::TerraformUpgrade) {
                return None;
            } else {
                ("tf_init", base)
            };
            (kind, prereq, stem(&f.argv))
        }
        Hit::TerraformWorkspace(_) | Hit::TerraformWorkspaceError
            if matches!(f_prog, "terraform" | "tofu" | "terragrunt")
                && !f_sub.is_empty()
                && f_sub != "workspace"
                && g_prog == f_prog =>
        {
            let ["workspace", action @ ("select" | "new"), ws, ..] = g_tail.as_slice() else {
                return None;
            };
            if ws.is_empty() || ws.starts_with('-') {
                return None;
            }
            (
                "tf_workspace",
                format!("{g_prog} workspace {action} {ws}"),
                stem(&f.argv),
            )
        }
        Hit::HelmDeps
            if f_prog == "helm"
                && !f_sub.is_empty()
                && !matches!(f_sub, "dependency" | "dep")
                && g_prog == "helm" =>
        {
            let (action, rest) = match g_tail.as_slice() {
                ["dependency" | "dep", "update" | "up", rest @ ..] => ("update", rest),
                ["dependency" | "dep", "build", rest @ ..] => ("build", rest),
                _ => return None,
            };
            if let Some(chart_dir) = rest
                .iter()
                .find(|w| !w.starts_with('-') && !w.starts_with('/'))
            {
                context.push(("chart_dir", chart_dir.trim_start_matches("./").to_owned()));
            }
            (
                "helm_deps",
                format!("helm dependency {action}"),
                stem(&f.argv),
            )
        }
        Hit::KubectlContext if f_prog == "kubectl" && f_sub != "config" && g_prog == "kubectl" => {
            let ["config", "use-context", ctx, ..] = g_tail.as_slice() else {
                return None;
            };
            if !safe_kubectl_context(ctx) {
                return None;
            }
            (
                "kubectl_context",
                format!("kubectl config use-context {ctx}"),
                stem(&f.argv),
            )
        }
        Hit::DockerDaemon if f_prog == "docker" && g_prog == "docker" => {
            let [sub @ ("context" | "buildx"), "use", target, ..] = g_tail.as_slice() else {
                return None;
            };
            if target.is_empty() || target.starts_with('-') {
                return None;
            }
            (
                "docker_context",
                format!("docker {sub} use {target}"),
                docker_build_stem(&f.argv),
            )
        }
        Hit::TflintInit
            if f_prog == "tflint"
                && !f.argv.iter().any(|w| w == "--init")
                && g_prog == "tflint"
                && g_tail.contains(&"--init") =>
        {
            (
                "tflint_init",
                "tflint --init".to_owned(),
                "tflint".to_owned(),
            )
        }
        Hit::CargoDenyFetch
            if f_prog == "cargo"
                && f_sub == "deny"
                && f_words.get(2).map(String::as_str) != Some("fetch")
                && g_prog == "cargo"
                && matches!(g_tail.as_slice(), ["deny", "fetch", ..]) =>
        {
            (
                "cargo_deny_fetch",
                "cargo deny fetch".to_owned(),
                stem(&f.argv),
            )
        }
        Hit::CargoDenyFetch
            if (matches!(f_prog, "bundle-audit" | "bundler-audit")
                || (matches!(f_prog, "bundle" | "bundler") && f_sub == "audit"))
                && ((matches!(g_prog, "bundle-audit" | "bundler-audit")
                    && matches!(g_tail.as_slice(), ["update", ..]))
                    || (matches!(g_prog, "bundle" | "bundler")
                        && matches!(g_tail.as_slice(), ["audit", "update", ..]))) =>
        {
            (
                "bundle_audit_update",
                "bundle-audit update".to_owned(),
                "bundle-audit".to_owned(),
            )
        }
        Hit::BundleInstall
            if matches!(
                f_prog,
                "rails" | "rake" | "rspec" | "rubocop" | "ruby" | "bundle" | "bundle-audit"
            ) && !(f_prog == "bundle" && f_sub == "install")
                && g_prog == "bundle"
                && matches!(g_tail.as_slice(), ["install", ..]) =>
        {
            ("bundle_install", "bundle install".to_owned(), stem(&f.argv))
        }
        Hit::UvSync | Hit::ModuleNotFound
            if g_prog == "uv"
                && (basename(f.program()) == "uv"
                    && !matches!(
                        f.argv.get(1).map(String::as_str),
                        Some("sync" | "lock" | "venv")
                    )
                    || matches!(
                        f_prog,
                        "python"
                            | "python3"
                            | "pytest"
                            | "ruff"
                            | "mypy"
                            | "bandit"
                            | "semgrep"
                            | "checkov"
                            | "pip-audit"
                    )) =>
        {
            let [action @ ("sync" | "lock"), ..] = g_tail.as_slice() else {
                return None;
            };
            let target_stem = if basename(f.program()) == "uv" {
                uv_stem(&f.argv)
            } else {
                stem(&f.argv)
            };
            ("uv_sync", format!("uv {action}"), target_stem)
        }
        _ => return None,
    };

    Some(
        Outcome::new(
            Class::PrerequisiteStep,
            vec![
                ("kind", kind.to_owned()),
                ("prereq", prereq),
                ("stem", stem_text),
            ],
            None,
        )
        .with_context(context),
    )
}

fn toolchain_wrapper(hit: &Hit, f: &Cmd, g: &Cmd) -> Option<Outcome> {
    if !f.same_place(g) {
        return None;
    }
    let f_prog = basename(f.program());
    let g_prog = basename(g.program());
    let (kind, from, to): (&'static str, String, String) = match hit {
        Hit::FlutterSdkMismatch
            if matches!(f_prog, "flutter" | "dart")
                && g_prog == "fvm"
                && g.argv.len() == f.argv.len() + 1
                && g.argv.get(1).map(String::as_str) == Some(f_prog)
                && g.argv[2..] == f.argv[1..] =>
        {
            ("fvm", f_prog.to_owned(), format!("fvm {f_prog}"))
        }
        Hit::ModuleNotFound
            if matches!(
                f_prog,
                "python"
                    | "python3"
                    | "pytest"
                    | "ruff"
                    | "mypy"
                    | "bandit"
                    | "semgrep"
                    | "checkov"
                    | "pip-audit"
            ) && g_prog == "uv"
                && g.argv.get(1).map(String::as_str) == Some("run")
                && g.argv.len() == f.argv.len() + 2
                && g.argv[3..] == f.argv[1..] =>
        {
            let inner = basename(&g.argv[2]);
            let same_tool = inner == f_prog
                || matches!(
                    (f_prog, inner),
                    ("python", "python3") | ("python3", "python")
                );
            same_tool.then(|| ("uv", f_prog.to_owned(), format!("uv run {inner}")))?
        }
        Hit::BundlerExec
            if matches!(
                f_prog,
                "rails" | "rake" | "rspec" | "rubocop" | "bundle-audit"
            ) && g_prog == "bundle"
                && g.argv.get(1).map(String::as_str) == Some("exec")
                && g.argv.len() == f.argv.len() + 2
                && g.argv.get(2).map(String::as_str) == Some(f_prog)
                && g.argv[3..] == f.argv[1..] =>
        {
            (
                "bundler",
                f_prog.to_owned(),
                format!("bundle exec {f_prog}"),
            )
        }
        Hit::DockerBuildx
            if f_prog == "docker"
                && f.argv.get(1).map(String::as_str) == Some("build")
                && g_prog == "docker"
                && g.argv.get(1).map(String::as_str) == Some("buildx")
                && g.argv.get(2).map(String::as_str) == Some("build")
                && g.argv[3..] == f.argv[2..] =>
        {
            (
                "buildx",
                "docker build".to_owned(),
                "docker buildx build".to_owned(),
            )
        }
        _ => return None,
    };
    Some(
        Outcome::cmd(
            Class::ToolchainWrapper,
            vec![("kind", kind.to_owned()), ("from", from), ("to", to)],
            f,
        )
        .with_dir(&g.dir),
    )
}

fn terraform_option(hit: &Hit, f: &Cmd, g: &Cmd) -> Option<Outcome> {
    let prog = basename(f.program());
    if !matches!(prog, "terraform" | "tofu" | "terragrunt")
        || basename(g.program()) != prog
        || !f.same_place(g)
        || stem(&f.argv) != stem(&g.argv)
    {
        return None;
    }
    let added = added_words(&f.argv, &g.argv)?;
    let [flag] = added.as_slice() else {
        return None;
    };
    let valid = match hit {
        Hit::TerraformUpgrade => {
            f.argv.get(1).map(String::as_str) == Some("init") && flag == "-upgrade"
        }
        Hit::TerraformStateLock => flag == "-lock=false",
        _ => false,
    };
    valid.then(|| {
        Outcome::cmd(
            Class::MissingOption,
            vec![("stem", stem(&f.argv)), ("flag", flag.clone())],
            f,
        )
        .with_dir(&g.dir)
    })
}

/// Remove a single `flag value` or `flag=value` occurrence from `argv`.
fn strip_opt<'a>(argv: &'a [String], flags: &[&str]) -> (Option<(&'a str, &'a str)>, Vec<&'a str>) {
    let mut found = None;
    let mut rest = Vec::with_capacity(argv.len());
    let mut i = 0;
    while i < argv.len() {
        let word = argv[i].as_str();
        if found.is_none() {
            if let Some((flag, value)) = word.split_once('=')
                && flags.contains(&flag)
                && !value.is_empty()
            {
                found = Some((flag, value));
                i += 1;
                continue;
            }
            if flags.contains(&word)
                && let Some(value) = argv.get(i + 1).map(String::as_str)
                && !value.is_empty()
                && !value.starts_with('-')
            {
                found = Some((word, value));
                i += 2;
                continue;
            }
        }
        rest.push(word);
        i += 1;
    }
    (found, rest)
}

/// Reject empty, flag-like, or colon-qualified kubectl context names (such as
/// AWS EKS ARNs `arn:aws:eks:...:123456789012:cluster/prod`) so cloud account
/// identifiers never enter learned rules.
fn safe_kubectl_context(ctx: &str) -> bool {
    !ctx.is_empty() && !ctx.starts_with('-') && !ctx.contains(':')
}

fn kubectl_option(hit: &Hit, f: &Cmd, g: &Cmd) -> Option<Outcome> {
    if basename(f.program()) != "kubectl" || basename(g.program()) != "kubectl" || !f.same_place(g)
    {
        return None;
    }
    let groups: &[&[&str]] = match hit {
        Hit::KubectlNotFound | Hit::KubectlEmptyNamespace(_) => {
            &[&["-n", "--namespace"], &["--context"], &["--kubeconfig"]]
        }
        Hit::KubectlContext => &[&["--context"], &["--kubeconfig"]],
        _ => return None,
    };
    for &group in groups {
        let (f_opt, f_rest) = strip_opt(&f.argv, group);
        let (g_opt, g_rest) = strip_opt(&g.argv, group);
        let Some((flag, value)) = g_opt else {
            continue;
        };
        if f_rest != g_rest {
            continue;
        }
        if flag == "--kubeconfig"
            && (value.starts_with('/') || value.starts_with('~') || value.contains(".."))
        {
            continue;
        }
        let from_value = f_opt.map(|(_, v)| v).unwrap_or("");
        if flag == "--context"
            && (!safe_kubectl_context(value)
                || (!from_value.is_empty() && !safe_kubectl_context(from_value)))
        {
            continue;
        }
        if from_value == value {
            continue;
        }
        let mut key = vec![
            ("stem", "kubectl".to_owned()),
            ("flag", flag.to_owned()),
            ("value", value.to_owned()),
        ];
        if !from_value.is_empty() {
            key.push(("from", from_value.to_owned()));
        }
        return Some(
            Outcome::cmd(Class::MissingOption, key, f)
                .with_dir(&g.dir)
                .with_typo(!from_value.is_empty() && typo(from_value, value)),
        );
    }
    // Also recognize adding `-A` / `--all-namespaces` on empty namespace output.
    if matches!(hit, Hit::KubectlEmptyNamespace(_))
        && let Some(added) = added_words(&f.argv, &g.argv)
        && let [flag] = added.as_slice()
        && matches!(flag.as_str(), "-A" | "--all-namespaces")
    {
        return Some(
            Outcome::cmd(
                Class::MissingOption,
                vec![("stem", "kubectl".to_owned()), ("flag", flag.clone())],
                f,
            )
            .with_dir(&g.dir),
        );
    }
    None
}

fn is_docker_build(argv: &[String]) -> bool {
    let prog = argv.first().map(|s| basename(s)).unwrap_or("");
    matches!(
        (
            prog,
            argv.get(1).map(String::as_str),
            argv.get(2).map(String::as_str)
        ),
        ("docker" | "podman", Some("build"), _)
            | ("docker", Some("buildx"), Some("build"))
            | ("docker" | "podman", Some("compose"), Some("build"))
    )
}

fn docker_build_stem(argv: &[String]) -> String {
    let prog = argv.first().map(|s| basename(s)).unwrap_or("");
    match (
        prog,
        argv.get(1).map(String::as_str),
        argv.get(2).map(String::as_str),
    ) {
        ("docker", Some("buildx"), Some("build")) => "docker buildx build".to_owned(),
        ("docker" | "podman", Some("compose"), Some("build")) => format!("{prog} compose build"),
        _ => stem(argv),
    }
}

fn added_flag_val<'a>(
    added: &'a [String],
    sep_flags: &[&str],
    eq_flags: &[&str],
) -> Option<(&'a str, &'a str, bool)> {
    match added {
        [flag, val] if sep_flags.contains(&flag.as_str()) => Some((flag, val, true)),
        [word] => {
            let (flag, val) = word.split_once('=')?;
            eq_flags.contains(&flag).then_some((flag, val, false))
        }
        _ => None,
    }
}

fn docker_option(hit: &Hit, f: &Cmd, g: &Cmd) -> Option<Outcome> {
    let prog = basename(f.program());
    if !matches!(prog, "docker" | "podman") || basename(g.program()) != prog || !f.same_place(g) {
        return None;
    }
    let added = added_words(&f.argv, &g.argv)?;
    let (stem_text, flag, value): (String, String, Option<String>) = match hit {
        Hit::DockerBuildFailed if is_docker_build(&f.argv) => {
            if let [flag] = added.as_slice()
                && matches!(flag.as_str(), "--no-cache" | "--pull")
            {
                (docker_build_stem(&f.argv), flag.clone(), None)
            } else if let Some((_, spec, _)) =
                added_flag_val(&added, &["--build-arg"], &["--build-arg"])
            {
                let arg_name = spec.split_once('=').map_or(spec, |(k, _)| k);
                if arg_name.is_empty()
                    || arg_name.starts_with('-')
                    || privacy::is_secret_name(arg_name)
                {
                    return None;
                }
                (
                    docker_build_stem(&f.argv),
                    "--build-arg".to_owned(),
                    Some(arg_name.to_owned()),
                )
            } else {
                return None;
            }
        }
        Hit::NoDockerfile if is_docker_build(&f.argv) => {
            let (flag, path, sep) = added_flag_val(&added, &["-f", "--file"], &["--file"])?;
            if path.is_empty()
                || (sep && path.starts_with('-'))
                || path.starts_with('/')
                || path.contains("..")
            {
                return None;
            }
            (
                docker_build_stem(&f.argv),
                flag.to_owned(),
                Some(path.to_owned()),
            )
        }
        Hit::DockerDaemon => {
            let (flag, val, _) = added_flag_val(
                &added,
                &["--context", "--builder"],
                &["--context", "--builder"],
            )?;
            if val.is_empty() || val.starts_with('-') {
                return None;
            }
            let st = if flag == "--context" {
                prog.to_owned()
            } else {
                docker_build_stem(&f.argv)
            };
            (st, flag.to_owned(), Some(val.to_owned()))
        }
        _ => return None,
    };
    let mut key = vec![("stem", stem_text), ("flag", flag)];
    if let Some(value) = value {
        key.push(("value", value));
    }
    Some(Outcome::cmd(Class::MissingOption, key, f).with_dir(&g.dir))
}

/// Which runner ran no tests: cargo printed only `running 0 tests` lines with nothing
/// filtered out and exited 0, or pytest exited 5 (ExitCode.NO_TESTS_COLLECTED [source]).
fn empty_run(event: &Event, f: &Cmd) -> Option<Runner> {
    if f.masked {
        return None;
    }
    match (events::runner(&f.argv)?, event.status) {
        (Runner::Cargo, Status::Code(0))
            if event.tests.reports > 0 && !event.tests.ran && !event.tests.filtered =>
        {
            Some(Runner::Cargo)
        }
        (Runner::Nextest, Status::Code(4))
            if event.tests.reports > 0 && !event.tests.ran
                || event.texts.iter().any(|t| t.body.contains("0 tests run:")) =>
        {
            Some(Runner::Nextest)
        }
        (Runner::Pytest, Status::Code(5)) => Some(Runner::Pytest),
        (Runner::Bazel, Status::Code(4))
            if event
                .texts
                .iter()
                .any(|t| t.body.contains("No test targets were found")) =>
        {
            Some(Runner::Bazel)
        }
        _ => None,
    }
}

fn ran_tests(runner: Runner, event: &Event) -> bool {
    match runner {
        Runner::Cargo => event.tests.ran,
        Runner::Nextest => event.tests.ran || matches!(event.status, Status::Code(0 | 100)),
        // ExitCode.OK and TESTS_FAILED [source].
        Runner::Pytest => matches!(event.status, Status::Code(0 | 1)),
        // Bazel ExitCode.SUCCESS (0) and ExitCode.TESTS_FAILED (3) [source].
        Runner::Bazel => matches!(event.status, Status::Code(0 | 3)),
        Runner::NodeTest | Runner::Mocha | Runner::Minitest | Runner::Zig => false,
    }
}

fn empty_tests(runner: Runner, f: &Cmd, g_event: &Event, g: &Cmd) -> Option<Outcome> {
    if g.masked
        || events::runner(&g.argv) != Some(runner)
        || stem(&f.argv) != stem(&g.argv)
        || !ran_tests(runner, g_event)
    {
        return None;
    }
    let wrong = Wrong::Tests {
        dir: f.dir.clone(),
        argv: f.argv.clone(),
    };
    let (form, fix, nested) = if f.argv == g.argv {
        if f.same_place(g) {
            return None;
        }
        ("dir", g.dir.clone(), f.checkout != g.checkout)
    } else if f.same_place(g) {
        ("words", added_words(&f.argv, &g.argv)?.join(" "), false)
    } else {
        return None;
    };
    Some(
        Outcome::new(
            Class::EmptyTests,
            vec![
                ("form", form.to_owned()),
                ("stem", stem(&f.argv)),
                ("fix", fix),
                ("from", f.dir.clone()),
            ],
            Some(wrong),
        )
        .with_nested(nested),
    )
}

fn test_pointer(event: &Event) -> Pointer {
    event
        .texts
        .iter()
        .find_map(|text| {
            let id = text.run.as_ref()?;
            (text.stream == "stdout").then(|| Pointer::Run {
                id: id.clone(),
                stream: "stdout",
            })
        })
        .unwrap_or_else(|| event.pointer.clone())
}

/// The piece of a failed command whose leading words are the missing program.
fn failed_piece<'e>(event: &'e Event, kind: Missing, operand: &str) -> Option<&'e Cmd> {
    event.commands().iter().find(|cmd| match kind {
        Missing::Module => {
            cmd.argv.len() >= 3
                && basename(&cmd.argv[0]).starts_with("python")
                && cmd.argv[1] == "-m"
                && cmd.argv[2] == operand
        }
        _ => cmd.argv[0] == operand,
    })
}

/// A later successful command that keeps the failed piece's arguments and changes
/// only its leading program words to a related program.
fn alternative(
    thread: &Thread,
    at: usize,
    kind: Missing,
    operand: &str,
    failed: &Cmd,
) -> Option<(usize, String, String)> {
    let lead = if kind == Missing::Module { 3 } else { 1 };
    let args = &failed.argv[lead..];
    scan_window(thread, at, false, |later, next| {
        for cmd in next.commands() {
            if cmd.argv.len() <= args.len() || cmd.argv[cmd.argv.len() - args.len()..] != *args {
                continue;
            }
            let words = &cmd.argv[..cmd.argv.len() - args.len()];
            if !related(kind, operand, failed, words) {
                continue;
            }
            let missing = self_evident(next).into_iter().any(
                |(hit, _)| matches!(hit, SelfHit::Missing(_, ref program) if *program == words[0]),
            );
            if !missing {
                return Some((later, words.join(" "), cmd.dir.clone()));
            }
        }
        None
    })
}

fn related(kind: Missing, operand: &str, failed: &Cmd, words: &[String]) -> bool {
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    let single = |prefix: &str| {
        words.len() == 1 && {
            let name = basename(words[0]);
            name != prefix
                && name.len().min(prefix.len()) >= 2
                && (name.starts_with(prefix) || prefix.starts_with(name))
        }
    };
    match kind {
        Missing::Program => {
            let name = basename(operand);
            let table: &[&[&str]] = match name {
                "python" => &[
                    &["python3"],
                    &["uv", "run", "python"],
                    &["poetry", "run", "python"],
                    &[".venv/bin/python"],
                    &[".venv/bin/python3"],
                ],
                "python3" => &[
                    &["uv", "run", "python3"],
                    &["uv", "run", "python"],
                    &[".venv/bin/python3"],
                    &[".venv/bin/python"],
                ],
                "pip" => &[&["pip3"], &["python3", "-m", "pip"], &["uv", "pip"]],
                "pytest" => &[
                    &["uv", "run", "pytest"],
                    &["poetry", "run", "pytest"],
                    &[".venv/bin/pytest"],
                ],
                "ruff" => &[&["uv", "run", "ruff"], &[".venv/bin/ruff"]],
                "mypy" => &[&["uv", "run", "mypy"], &[".venv/bin/mypy"]],
                "bandit" => &[
                    &["uv", "run", "bandit"],
                    &["poetry", "run", "bandit"],
                    &[".venv/bin/bandit"],
                ],
                "semgrep" => &[
                    &["uv", "run", "semgrep"],
                    &["poetry", "run", "semgrep"],
                    &[".venv/bin/semgrep"],
                ],
                "mocha" => &[
                    &["npx", "mocha"],
                    &["pnpm", "exec", "mocha"],
                    &["yarn", "mocha"],
                ],
                "oxlint" => &[
                    &["npx", "oxlint"],
                    &["pnpm", "exec", "oxlint"],
                    &["bunx", "oxlint"],
                ],
                "checkov" => &[
                    &["uv", "run", "checkov"],
                    &["poetry", "run", "checkov"],
                    &[".venv/bin/checkov"],
                ],
                "pip-audit" => &[
                    &["uv", "run", "pip-audit"],
                    &["uvx", "pip-audit"],
                    &["poetry", "run", "pip-audit"],
                    &[".venv/bin/pip-audit"],
                ],
                "bundle-audit" => &[&["bundle", "exec", "bundle-audit"], &["bundle", "audit"]],
                "rails" => &[&["bundle", "exec", "rails"]],
                "rake" => &[&["bundle", "exec", "rake"]],
                "bazel" => &[&["bazelisk"]],
                "bazelisk" => &[&["bazel"]],
                "flutter" => &[&["fvm", "flutter"]],
                "dart" => &[&["fvm", "dart"]],
                "terraform" => &[&["tofu"]],
                "tofu" => &[&["terraform"]],
                "node" => &[&["nodejs"]],
                "fd" => &[&["fdfind"]],
                "bat" => &[&["batcat"]],
                "docker-compose" => &[&["docker", "compose"]],
                "sed" => &[&["gsed"]],
                "grep" => &[&["ggrep"]],
                "awk" => &[&["gawk"]],
                "find" => &[&["gfind"]],
                "tar" => &[&["gtar"]],
                "make" => &[&["gmake"]],
                _ => &[],
            };
            table.contains(&words.as_slice()) || single(name)
        }
        Missing::Module => {
            let python = failed.argv[0].as_str();
            match words.as_slice() {
                [interpreter, "-m", module] => {
                    *module == operand
                        && *interpreter != python
                        && basename(interpreter).starts_with("python")
                }
                ["uv" | "poetry", "run", "pytest"] => operand == "pytest",
                [program] => basename(program).starts_with(operand),
                _ => false,
            }
        }
        Missing::Relative => false,
    }
}

fn contradicts(candidate: &Candidate, event: &Event) -> bool {
    let Some(cmd) = event.simple() else {
        return false;
    };
    let Status::Code(code) = event.status else {
        return false;
    };
    if cmd.masked {
        return false;
    }
    let same_argv = |a: &[String], b: &[String]| {
        if a.first().map(String::as_str) == Some("npm")
            || b.first().map(String::as_str) == Some("npm")
        {
            canonical(a) == canonical(b)
        } else {
            a == b
        }
    };
    candidate.wrong.iter().any(|wrong| match wrong {
        Wrong::Command { dir, argv } => {
            code == 0
                && cmd.dir == *dir
                && same_argv(&cmd.argv, argv)
                && event_hits(event).is_empty()
                && recurring_failures_in_event(cmd, event).is_empty()
        }
        Wrong::Program(lead) => {
            code == 0
                && cmd.argv.len() >= lead.len()
                && basename(&cmd.argv[0]) == basename(&lead[0])
                && cmd.argv[1..lead.len()] == lead[1..]
                && !self_evident(event)
                    .iter()
                    .any(|(hit, _)| matches!(hit, SelfHit::Missing(..)))
        }
        Wrong::Tests { dir, argv } => {
            cmd.dir == *dir
                && same_argv(&cmd.argv, argv)
                && events::runner(argv).is_some_and(|runner| ran_tests(runner, event))
        }
    })
}

/// Test runners that do not name themselves with `test`.
const TEST_PROGRAMS: &[&str] = &[
    "jest",
    "mocha",
    "rspec",
    "phpunit",
    "ava",
    "tox",
    "nox",
    "karma",
    "cypress",
    "playwright",
];
/// Lines test runners print when tests fail [here: cargo, go test, unittest].
const TEST_FAILED: &[&str] = &[
    "test result: FAILED",
    "to rerun pass",
    "--- FAIL",
    "WARNING: DATA RACE",
    "LEAK-FAIL [",
    "SIGSEGV [",
    "TIMEOUT [",
    "Diff < left / right > :",
    "minimal failing input:",
    "FAILED (",
    "tests failed",
    "Tests failed",
    "tests FAILED",
    "FAILED TO BUILD",
    " failing",
    "test_failure",
];

/// A test run: a known runner, a program or subcommand named for tests, or output
/// that reports failed tests.
fn test_run(cmd: &Cmd, event: &Event) -> bool {
    let words = canonical(events::unwrap(&cmd.argv));
    events::runner(&cmd.argv).is_some()
        || words
            .first()
            .is_some_and(|program| TEST_PROGRAMS.contains(&basename(program)))
        || words.iter().take(3).enumerate().any(|(index, word)| {
            let word = if index == 0 { basename(word) } else { word };
            word.to_ascii_lowercase().contains("test")
        })
        || event
            .texts
            .iter()
            .any(|text| TEST_FAILED.iter().any(|marker| text.body.contains(marker)))
}

/// A search or comparison that exits 1 to say it found nothing.
fn query_exit(cmd: &Cmd, code: i32) -> bool {
    const QUERY_PROGS: &[&str] = &[
        "grep", "egrep", "fgrep", "rg", "ag", "ack", "diff", "cmp", "test", "[", "which", "pgrep",
    ];
    let (prog, sub) = (basename(cmd.program()), cmd.argv.get(1).map(String::as_str));
    code == 1
        && (QUERY_PROGS.contains(&prog)
            || matches!((prog, sub), ("git", Some("grep")) | ("command", Some("-v"))))
}

/// The program and subcommand, as in `cargo test`, keeping a relative program as
/// written and naming test runners by their runner.
pub fn stem(argv: &[String]) -> String {
    let words = events::unwrap(argv);
    let Some(first) = words.first() else {
        return String::new();
    };
    let program = if first.contains('/') && !Path::new(first).is_absolute() {
        first.as_str()
    } else {
        basename(first)
    };
    match events::runner(words) {
        Some(Runner::Nextest) => return "cargo nextest".into(),
        Some(Runner::Pytest) => return "pytest".into(),
        Some(Runner::NodeTest) => return "node --test".into(),
        Some(Runner::Mocha) => return "mocha".into(),
        _ => {}
    }
    match (
        program,
        words.get(1).map(String::as_str),
        words.get(2).map(String::as_str),
    ) {
        ("cargo", Some("deny"), Some("check")) => return "cargo deny check".into(),
        ("zig", Some("build"), Some("test")) => return "zig build test".into(),
        ("swift", Some("package"), Some("show-dependencies")) => {
            return "swift package show-dependencies".into();
        }
        ("dotnet", Some("list"), Some("package")) => return "dotnet list package".into(),
        _ => {}
    }
    if matches!(
        program,
        "rg" | "grep" | "ag" | "ack" | "find" | "ls" | "tree" | "fd" | "fdfind"
    ) {
        return program.to_owned();
    }
    match words.get(1) {
        Some(sub)
            if sub.starts_with(|c: char| c.is_ascii_lowercase())
                && sub.chars().all(|c| c.is_ascii_lowercase() || c == '-') =>
        {
            format!("{program} {sub}")
        }
        _ => program.to_owned(),
    }
}

/// `npm test` is `npm run test`.
fn canonical(argv: &[String]) -> Vec<String> {
    let mut words = argv.to_vec();
    if words.first().is_some_and(|w| w == "npm")
        && words
            .get(1)
            .is_some_and(|w| matches!(w.as_str(), "test" | "start" | "stop" | "restart"))
    {
        words.insert(1, "run".into());
    }
    words
}

/// Package-manager arguments with `run` dropped, so `npm run x` is `pnpm x`.
fn manager_args(words: &[String]) -> Vec<&str> {
    let mut args: Vec<&str> = words.iter().map(String::as_str).collect();
    if args.first() == Some(&"run") {
        args.remove(0);
    }
    if args.first() == Some(&"i") {
        args[0] = "install";
    }
    args
}

/// The single position where two equally long commands differ.
fn replaced(before: &[String], after: &[String]) -> Option<(usize, String, String)> {
    if before.len() != after.len() {
        return None;
    }
    let mut differences = before
        .iter()
        .zip(after)
        .enumerate()
        .filter(|(_, (a, b))| a != b);
    let (index, (wrong, right)) = differences.next()?;
    differences
        .next()
        .is_none()
        .then(|| (index, wrong.clone(), right.clone()))
}

/// The words a correction adds, when the failed command is a subsequence of it.
fn added_words(before: &[String], after: &[String]) -> Option<Vec<String>> {
    let mut added = Vec::new();
    let mut remaining = before.iter().peekable();
    for word in after {
        if remaining.peek() == Some(&word) {
            remaining.next();
        } else {
            added.push(word.clone());
        }
    }
    (remaining.peek().is_none() && !added.is_empty()).then_some(added)
}

fn node_id(path: &str) -> &str {
    path.split("::").next().unwrap_or(path)
}

fn path_like(word: &str) -> bool {
    !word.starts_with('-')
        && (word.contains('/')
            || [
                ".py", ".js", ".mjs", ".cjs", ".ts", ".mts", ".cts", ".jsx", ".tsx", ".rb", ".zig",
            ]
            .iter()
            .any(|extension| word.ends_with(extension)))
}

fn parent(path: &str) -> &str {
    path.trim_end_matches('/')
        .rsplit_once('/')
        .map_or("", |(dir, _)| dir)
}

fn contains_word(text: &str, word: &str) -> bool {
    let boundary =
        |c: Option<char>| c.is_none_or(|c| !(c.is_alphanumeric() || c == '_' || c == '-'));
    text.match_indices(word).any(|(start, _)| {
        boundary(text[..start].chars().next_back())
            && boundary(text[start + word.len()..].chars().next())
    })
}

/// Maximum byte length considered for typo matching so huge argv tokens
/// cannot trigger expensive edit-distance work.
const MAX_TYPO_BYTES: usize = 256;

/// A correction of one or two characters between names of at least four.
fn typo(wrong: &str, right: &str) -> bool {
    wrong != right
        && wrong.len() >= 4
        && right.len() >= 4
        && wrong.len() <= MAX_TYPO_BYTES
        && right.len() <= MAX_TYPO_BYTES
        && wrong.chars().count().abs_diff(right.chars().count()) <= 2
        && distance_bounded(wrong, right, 2) <= 2
}

/// Banded optimal string alignment (Damerau–Levenshtein) distance using O(N)
/// rolling rows and O(k·N) time, returning `max_dist + 1` whenever the true
/// distance exceeds `max_dist`.
fn distance_bounded(a: &str, b: &str, max_dist: usize) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let m = a.len();
    let n = b.len();
    let inf = max_dist.saturating_add(1);
    if m.abs_diff(n) > max_dist {
        return inf;
    }
    if m == 0 {
        return n;
    }
    if n == 0 {
        return m;
    }
    let mut prev2 = vec![inf; n + 1];
    let mut prev1 = vec![inf; n + 1];
    let mut curr = vec![inf; n + 1];
    for (j, cell) in prev1.iter_mut().enumerate().take(n.min(max_dist) + 1) {
        *cell = j;
    }
    let mut prev_row_min = 0usize;
    for i in 1..=m {
        let j_start = i.saturating_sub(max_dist).max(1);
        let j_end = i.saturating_add(max_dist).min(n);
        curr[0] = i.min(inf);
        if j_start > 1 {
            curr[j_start - 1] = inf;
        }
        if j_end < n {
            curr[j_end + 1] = inf;
        }
        let mut row_min = curr[0];
        for j in j_start..=j_end {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut best = prev1[j]
                .saturating_add(1)
                .min(curr[j - 1].saturating_add(1))
                .min(prev1[j - 1].saturating_add(cost));
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                best = best.min(prev2[j - 2].saturating_add(1));
            }
            let val = best.min(inf);
            curr[j] = val;
            if val < row_min {
                row_min = val;
            }
        }
        if row_min > max_dist && prev_row_min >= max_dist {
            return inf;
        }
        prev_row_min = row_min;
        std::mem::swap(&mut prev2, &mut prev1);
        std::mem::swap(&mut prev1, &mut curr);
    }
    prev1[n]
}

/// Damerau–Levenshtein distance (optimal string alignment).
#[cfg(test)]
fn distance(a: &str, b: &str) -> usize {
    let max_len = a.chars().count().max(b.chars().count());
    distance_bounded(a, b, max_len)
}

// SCOPES, CHECKS AND TEXT

pub fn scope(class: Class, slots: &BTreeMap<String, String>) -> Scope {
    let get = |name: &str| slots.get(name).map_or("", String::as_str);
    match class {
        Class::MissingProgram if get("kind") == "relative" => Scope::Project,
        Class::MissingProgram | Class::ZshGlob | Class::ZshEquals => Scope::Machine,
        Class::UnknownTarget if get("kind") == "subcommand" => Scope::Machine,
        Class::UnknownOption => {
            if get("stem")
                .split(' ')
                .next()
                .is_some_and(|p| p.contains('/'))
            {
                Scope::Project
            } else {
                Scope::Machine
            }
        }
        Class::MissingOption => {
            const PROJECT_TOOLS: &[&str] = &[
                "terraform",
                "tofu",
                "terragrunt",
                "tflint",
                "kubectl",
                "helm",
                "docker",
                "podman",
                "flutter",
                "dart",
                "uv",
                "bazel",
                "bazelisk",
                "zig",
                "semgrep",
                "bandit",
                "rails",
                "rake",
                "trivy",
                "checkov",
                "detekt",
                "gitleaks",
                "oxlint",
                "pip-audit",
                "bundle-audit",
            ];
            let head = get("stem").split(' ').next().unwrap_or("");
            if head == "kubectl" && get("flag") == "--context" {
                Scope::Machine
            } else if head.contains('/')
                || slots.contains_key("value")
                || PROJECT_TOOLS.contains(&head)
            {
                Scope::Project
            } else {
                Scope::Machine
            }
        }
        Class::PrerequisiteStep if get("kind") == "kubectl_context" => Scope::Machine,
        _ => Scope::Project,
    }
}

const DOCKER_MANIFESTS: &[&str] = &[
    "Dockerfile",
    "compose.yaml",
    "compose.yml",
    "docker-compose.yml",
    "docker-compose.yaml",
];

fn at_dir(root: &Path, dir: &str) -> PathBuf {
    if dir.is_empty() {
        root.to_path_buf()
    } else {
        root.join(dir)
    }
}

/// Find the first `.tf` file directly inside `dir`.
fn find_tf_file(dir: &Path) -> Option<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name.ends_with(".tf"))
        .collect();
    names.sort();
    names.into_iter().next()
}

/// Walk from `start` up to the repository root looking for the first matching file.
fn find_upward(root: &Path, start: &str, names: &[&str]) -> Option<String> {
    let mut dir = start.to_owned();
    loop {
        let base = at_dir(root, &dir);
        if let Some(name) = names.iter().find(|name| base.join(name).is_file()) {
            return Some(joined(&dir, name));
        }
        if dir.is_empty() {
            return None;
        }
        dir = parent(&dir).to_owned();
    }
}

/// Find a Terraform/OpenTofu/Terragrunt manifest in `dir`.
fn find_tf_manifest(root: &Path, dir: &str) -> Option<String> {
    let base = at_dir(root, dir);
    for name in ["terragrunt.hcl", ".terraform.lock.hcl"] {
        if base.join(name).is_file() {
            return Some(joined(dir, name));
        }
    }
    find_tf_file(&base).map(|name| joined(dir, &name))
}

/// Verify that `dir/value` is a regular file (not a symlink) whose canonical path
/// remains inside the canonical workspace `root`.
fn workspace_regular_file(root: &Path, dir: &str, value: &str) -> bool {
    let safe_rel = |p: &Path| {
        p.components()
            .all(|part| matches!(part, Component::Normal(_) | Component::CurDir))
    };
    let rel = Path::new(value);
    if value.is_empty() || !safe_rel(rel) || (!dir.is_empty() && !safe_rel(Path::new(dir))) {
        return false;
    }
    let candidate = at_dir(root, dir).join(rel);
    if !std::fs::symlink_metadata(&candidate).is_ok_and(|meta| meta.is_file()) {
        return false;
    }
    let (Ok(canonical_root), Ok(canonical_file)) = (root.canonicalize(), candidate.canonicalize())
    else {
        return false;
    };
    canonical_file.starts_with(&canonical_root)
}

/// Confirm a rule against the current tree, `PATH` or `$SHELL`, without running anything.
pub fn check(root: &Path, env: &Env, class: Class, slots: &BTreeMap<String, String>) -> Check {
    let get = |name: &str| slots.get(name).map_or("", String::as_str);
    let at = |dir: &str| at_dir(root, dir);
    match class {
        Class::MissingProgram => match get("kind") {
            "relative" => {
                let path = at(get("dir")).join(get("program"));
                if path.exists() {
                    Check::Stale(format!("{} exists", get("program")))
                } else {
                    Check::Verified(format!("{} is missing", get("program")))
                }
            }
            "program" => {
                let program = get("program");
                match env.executable(program) {
                    None => Check::Unverified,
                    Some(true) => Check::Stale(format!("{program} is on PATH")),
                    Some(false) => {
                        let alternative = get("alternative").split(' ').next().unwrap_or("");
                        let usable = alternative.is_empty()
                            || if alternative.contains('/') {
                                is_executable(&at(get("alternative_dir")).join(alternative))
                            } else {
                                env.executable(alternative) == Some(true)
                            };
                        if usable {
                            Check::Verified("not on PATH".into())
                        } else {
                            Check::Stale(format!("{alternative} is not on PATH"))
                        }
                    }
                }
            }
            _ => Check::Unverified,
        },
        Class::ZshGlob | Class::ZshEquals => match env.shell.as_deref().map(basename) {
            Some("zsh") => Check::Verified("SHELL is zsh".into()),
            Some(shell) => Check::Stale(format!("SHELL is {shell}")),
            None if cfg!(windows) => Check::Stale("SHELL is unset".into()),
            None => Check::Unverified,
        },
        Class::WrongDirectory => {
            let manifest = get("manifest");
            if manifest == ".tf" {
                return if let Some(found) = find_tf_manifest(root, get("from")) {
                    Check::Stale(format!("{found} exists"))
                } else if let Some(found) = find_tf_manifest(root, get("to")) {
                    Check::Verified(found)
                } else {
                    Check::Stale(format!("{} has no .tf files", get("to")))
                };
            }
            let names: &[&str] = match manifest {
                "Makefile" => &MAKEFILES,
                "MODULE.bazel" => &BAZEL_WORKSPACES,
                "Rakefile" => &RAKEFILES,
                _ => std::slice::from_ref(&manifest),
            };
            let upward = !matches!(
                manifest,
                "Makefile" | "Dockerfile" | "Chart.yaml" | "build.zig"
            );
            let find = |dir: &str| {
                if upward {
                    find_upward(root, dir, names)
                } else {
                    names
                        .iter()
                        .find(|name| at(dir).join(name).is_file())
                        .map(|name| joined(dir, name))
                }
            };
            if let Some(found) = find(get("from")) {
                Check::Stale(format!("{found} exists"))
            } else if let Some(found) = find(get("to")) {
                Check::Verified(found)
            } else {
                Check::Stale(format!("{} is missing", joined(get("to"), manifest)))
            }
        }
        Class::UnknownTarget => {
            let (x, y, dir) = (get("name"), get("replacement"), get("dir"));
            match get("kind") {
                "script" => {
                    let mut dir = dir.to_owned();
                    loop {
                        let path = joined(&dir, "package.json");
                        if let Some(scripts) = read_json(&root.join(&path))
                            .and_then(|json| json.get("scripts").cloned())
                        {
                            return if scripts.get(x).is_some() {
                                Check::Stale(format!("{path} has a {x} script"))
                            } else if scripts.get(y).is_some() {
                                Check::Verified(format!("{path} scripts"))
                            } else {
                                Check::Unverified
                            };
                        }
                        if dir.is_empty() {
                            return Check::Unverified;
                        }
                        dir = parent(&dir).to_owned();
                    }
                }
                "make" => {
                    let Some((name, text)) = MAKEFILES.iter().find_map(|name| {
                        Some((
                            *name,
                            justless_core::text::read_regular_to_string(&at(dir).join(name))
                                .ok()?,
                        ))
                    }) else {
                        return Check::Unverified;
                    };
                    let defines = |target: &str| {
                        Regex::new(&format!(r"(?m)^{}\s*:(?:[^=]|$)", regex::escape(target)))
                            .is_ok_and(|pattern| pattern.is_match(&text))
                    };
                    if defines(x) {
                        Check::Stale(format!("{} has {x}", joined(dir, name)))
                    } else if defines(y) {
                        Check::Verified(joined(dir, name))
                    } else {
                        Check::Unverified
                    }
                }
                "package" if get("stem").starts_with("cargo") => {
                    let mut names = BTreeMap::new();
                    cargo_packages(root, root, 4, &mut names);
                    if let Some(path) = names.get(x) {
                        Check::Stale(format!("{path} names {x}"))
                    } else if let Some(path) = names.get(y) {
                        Check::Verified(path.clone())
                    } else {
                        Check::Unverified
                    }
                }
                "subcommand" if get("stem") == "cargo" => {
                    match env.executable(&format!("cargo-{x}")) {
                        None => Check::Unverified,
                        Some(true) => Check::Stale(format!("cargo-{x} is on PATH")),
                        Some(false) => Check::Verified(format!("cargo-{x} not on PATH")),
                    }
                }
                "workspace" => {
                    find_tf_manifest(root, dir).map_or(Check::Unverified, Check::Verified)
                }
                "filter" => find_upward(root, dir, &["pnpm-workspace.yaml"])
                    .map_or(Check::Unverified, Check::Verified),
                "bazel" => {
                    let check_target = |target: &str| -> Option<String> {
                        let (pkg, rule) = match target.split_once(':') {
                            Some((p, r)) => (p, Some(r)),
                            None => (
                                target.trim_end_matches("/...").trim_end_matches("..."),
                                None,
                            ),
                        };
                        if !pkg.is_empty()
                            && !Path::new(pkg)
                                .components()
                                .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
                        {
                            return None;
                        }
                        let (build_name, text) = ["BUILD.bazel", "BUILD"].iter().find_map(|n| {
                            Some((
                                *n,
                                justless_core::text::read_regular_to_string(&at(pkg).join(n))
                                    .ok()?,
                            ))
                        })?;
                        let rel = joined(pkg, build_name);
                        match rule {
                            Some(r) if r != "all" => {
                                let pat = format!(r#"name\s*=\s*["']{}["']"#, regex::escape(r));
                                Regex::new(&pat)
                                    .is_ok_and(|re| re.is_match(&text))
                                    .then_some(rel)
                            }
                            _ => Some(rel),
                        }
                    };
                    if let Some(path) = check_target(x) {
                        Check::Stale(format!("{path} defines //{x}"))
                    } else if let Some(path) = check_target(y) {
                        Check::Verified(path)
                    } else {
                        Check::Unverified
                    }
                }
                "zig" => {
                    let Some(rel) = find_upward(root, dir, &["build.zig"]) else {
                        return Check::Unverified;
                    };
                    let Ok(text) = justless_core::text::read_regular_to_string(&root.join(&rel))
                    else {
                        return Check::Unverified;
                    };
                    let defines = |step: &str| {
                        Regex::new(&format!(r#"\.step\(\s*"{}"\s*,"#, regex::escape(step)))
                            .is_ok_and(|re| re.is_match(&text))
                    };
                    if defines(x) {
                        Check::Stale(format!("{rel} defines {x}"))
                    } else if defines(y) {
                        Check::Verified(rel)
                    } else {
                        Check::Unverified
                    }
                }
                "rake" => {
                    let Some(rel) = find_upward(root, dir, &RAKEFILES) else {
                        return Check::Unverified;
                    };
                    let Ok(text) = justless_core::text::read_regular_to_string(&root.join(&rel))
                    else {
                        return Check::Unverified;
                    };
                    let defines = |task: &str| {
                        Regex::new(&format!(
                            r#"(?m)^\s*task\s+[:'"]{}['"]?\b"#,
                            regex::escape(task)
                        ))
                        .is_ok_and(|re| re.is_match(&text))
                    };
                    if defines(x) {
                        Check::Stale(format!("{rel} defines {x}"))
                    } else if defines(y) {
                        Check::Verified(rel)
                    } else {
                        Check::Unverified
                    }
                }
                "docker_target" => {
                    let rel = joined(dir, "Dockerfile");
                    let Ok(text) = justless_core::text::read_regular_to_string(&root.join(&rel))
                    else {
                        return Check::Unverified;
                    };
                    let defines = |stage: &str| {
                        Regex::new(&format!(
                            r"(?im)^\s*FROM\s+.*\bAS\s+{}\b",
                            regex::escape(stage)
                        ))
                        .is_ok_and(|re| re.is_match(&text))
                    };
                    if defines(x) {
                        Check::Stale(format!("{rel} defines stage {x}"))
                    } else if defines(y) {
                        Check::Verified(rel)
                    } else {
                        Check::Unverified
                    }
                }
                _ => Check::Unverified,
            }
        }
        Class::UnknownOption => Check::Unverified,
        Class::MissingOption => {
            let (stem_text, flag, value, dir) =
                (get("stem"), get("flag"), get("value"), get("dir"));
            if matches!(flag, "-f" | "--file" | "--kubeconfig") && !value.is_empty() {
                return if workspace_regular_file(root, dir, value) {
                    Check::Verified(joined(dir, value))
                } else {
                    Check::Stale(format!("{} is missing", joined(dir, value)))
                };
            }
            let found = match stem_text.split(' ').next().unwrap_or("") {
                "terraform" | "tofu" | "terragrunt" => find_tf_manifest(root, dir),
                "tflint" => {
                    find_upward(root, dir, &[".tflint.hcl"]).or_else(|| find_tf_manifest(root, dir))
                }
                "docker" | "podman" => find_upward(root, dir, DOCKER_MANIFESTS),
                "bazel" | "bazelisk" => find_upward(root, dir, &BAZEL_WORKSPACES),
                "zig" => find_upward(root, dir, &["build.zig"]),
                _ => None,
            };
            found.map_or(Check::Unverified, Check::Verified)
        }
        Class::WrongTestPath => {
            let base = at(get("dir"));
            if base.join(get("from")).exists() {
                Check::Stale(format!("{}/ exists", get("from")))
            } else if base.join(get("to")).is_dir() {
                Check::Verified(format!("{}/", joined(get("dir"), get("to"))))
            } else {
                Check::Unverified
            }
        }
        Class::EmptyTests => {
            if get("form") != "dir" {
                Check::Unverified
            } else if at(get("fix")).is_dir() {
                Check::Verified(format!("{}/", get("fix")))
            } else {
                Check::Stale(format!("{}/ is missing", get("fix")))
            }
        }
        Class::WrongPackageManager => {
            let (wrong, right) = (get("from"), get("to"));
            let lockfiles = |manager: &str| -> &'static [&'static str] {
                match manager {
                    "npm" => &["package-lock.json"],
                    "pnpm" => &["pnpm-lock.yaml"],
                    "yarn" => &["yarn.lock"],
                    "bun" => &["bun.lock", "bun.lockb"],
                    _ => &[],
                }
            };
            let mut dir = get("dir").to_owned();
            loop {
                let configured = read_json(&at(&dir).join("package.json"))
                    .and_then(|json| json.get("packageManager")?.as_str().map(str::to_owned))
                    .map(|value| value.split('@').next().unwrap_or("").to_owned());
                if configured.as_deref() == Some(right) {
                    return Check::Verified(format!(
                        "{} packageManager",
                        joined(&dir, "package.json")
                    ));
                }
                if configured.as_deref() == Some(wrong) {
                    return Check::Stale(format!("package.json names {wrong}"));
                }
                if let Some(lock) = lockfiles(wrong)
                    .iter()
                    .find(|lock| at(&dir).join(lock).is_file())
                {
                    return Check::Stale(format!("{} exists", joined(&dir, lock)));
                }
                if let Some(lock) = lockfiles(right)
                    .iter()
                    .find(|lock| at(&dir).join(lock).is_file())
                {
                    return Check::Verified(joined(&dir, lock));
                }
                if dir.is_empty() {
                    return Check::Unverified;
                }
                dir = parent(&dir).to_owned();
            }
        }
        Class::PrerequisiteStep => {
            let dir = get("dir");
            let found = match get("kind") {
                "pub_get" | "build_runner" => find_upward(root, dir, &["pubspec.yaml"]),
                "tf_init" | "tf_upgrade" | "tf_workspace" => find_tf_manifest(root, dir),
                "helm_deps" => {
                    let chart_dir = get("chart_dir");
                    if !chart_dir.is_empty() && at(dir).join(chart_dir).join("Chart.yaml").is_file()
                    {
                        Some(joined(&joined(dir, chart_dir), "Chart.yaml"))
                    } else if at(dir).join("Chart.yaml").is_file() {
                        Some(joined(dir, "Chart.yaml"))
                    } else {
                        None
                    }
                }
                "uv_sync" => find_upward(root, dir, &["uv.lock", "pyproject.toml"]),
                "docker_context" => find_upward(root, dir, &DOCKER_MANIFESTS[..4]),
                "tflint_init" => {
                    find_upward(root, dir, &[".tflint.hcl"]).or_else(|| find_tf_manifest(root, dir))
                }
                "cargo_deny_fetch" => find_upward(root, dir, &["deny.toml", "Cargo.toml"]),
                "bundle_audit_update" => find_upward(root, dir, &["Gemfile.lock", "Gemfile"]),
                "bundle_install" => find_upward(root, dir, &["Gemfile", "Gemfile.lock"]),
                _ => None,
            };
            found.map_or(Check::Unverified, Check::Verified)
        }
        Class::ToolchainWrapper => {
            let dir = get("dir");
            let found = match get("kind") {
                "fvm" => find_upward(root, dir, &[".fvmrc", ".fvm/fvm_config.json"]),
                "uv" => find_upward(root, dir, &["uv.lock", "pyproject.toml"]),
                "buildx" => find_upward(root, dir, &DOCKER_MANIFESTS[..4]),
                "bundler" => find_upward(root, dir, &["Gemfile.lock", "Gemfile"]),
                _ => None,
            };
            found.map_or(Check::Unverified, Check::Verified)
        }
        Class::RecurringFailure => {
            let dir = get("dir");
            let found = match get("kind") {
                "go_data_race" => find_upward(root, dir, &["go.mod"]),
                "nextest_failure" | "pretty_assertions" | "proptest_failure" => {
                    find_upward(root, dir, &["Cargo.toml"])
                }
                "cargo_deny" => find_upward(root, dir, &["deny.toml", "Cargo.toml"]),
                "kubectl_warning" => find_upward(
                    root,
                    dir,
                    &[
                        "Chart.yaml",
                        "kustomization.yaml",
                        "kustomization.yml",
                        "skaffold.yaml",
                        "helmfile.yaml",
                    ],
                ),
                "trivy_finding" => find_upward(
                    root,
                    dir,
                    &[
                        ".trivyignore",
                        "trivy.yaml",
                        "trivy.yml",
                        "Dockerfile",
                        "Cargo.toml",
                        "package.json",
                        "go.mod",
                        "pyproject.toml",
                    ],
                )
                .or_else(|| find_tf_manifest(root, dir)),
                "checkov_finding" => {
                    find_tf_manifest(root, dir).or_else(|| find_upward(root, dir, DOCKER_MANIFESTS))
                }
                "oxlint_rule" => find_upward(
                    root,
                    dir,
                    &[".oxlintrc.json", "oxlint.json", "package.json"],
                ),
                "terraform_validate" => find_tf_manifest(root, dir),
                "audit_vuln" => match get("stem") {
                    "cargo audit" => find_upward(root, dir, &["Cargo.lock", "Cargo.toml"]),
                    "bundle-audit" => find_upward(root, dir, &["Gemfile.lock", "Gemfile"]),
                    _ => find_upward(
                        root,
                        dir,
                        &[
                            "requirements.txt",
                            "pyproject.toml",
                            "uv.lock",
                            "poetry.lock",
                        ],
                    ),
                },
                _ => None,
            };
            found.map_or(Check::Unverified, Check::Verified)
        }
    }
}

fn joined(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    }
}

fn read_json(path: &Path) -> Option<serde_json::Value> {
    serde_json::from_str(&justless_core::text::read_regular_to_string(path).ok()?).ok()
}

/// Package names declared by Cargo.toml files under the root, with their manifest.
fn cargo_packages(root: &Path, dir: &Path, depth: usize, names: &mut BTreeMap<String, String>) {
    if let Ok(text) = justless_core::text::read_regular_to_string(&dir.join("Cargo.toml"))
        && let Ok(document) = text.parse::<toml_edit::DocumentMut>()
        && let Some(name) = document
            .get("package")
            .and_then(|package| package.get("name"))
            .and_then(|name| name.as_str())
    {
        let path = dir.join("Cargo.toml");
        let relative = path.strip_prefix(root).unwrap_or(&path);
        names
            .entry(name.to_owned())
            .or_insert_with(|| relative.to_string_lossy().into_owned());
    }
    if depth == 0 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut children: Vec<PathBuf> = entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    !matches!(name, "target" | "node_modules" | ".git" | ".justless")
                })
        })
        .collect();
    children.sort();
    for child in children {
        cargo_packages(root, &child, depth - 1, names);
    }
}

/// The glob example, from the most frequent operand when its shape is known.
fn glob_example(operand: &str) -> (String, String) {
    if let Some(captures) = EXAMPLE_FLAG.captures(operand) {
        (
            format!("{}*.{}", &captures[1], &captures[2]),
            format!("{}'*.{}'", &captures[1], &captures[2]),
        )
    } else if let Some(captures) = EXAMPLE_EXT.captures(operand) {
        (
            format!("*.{}", &captures[1]),
            format!("'*.{}'", &captures[1]),
        )
    } else {
        ("*.txt".into(), "'*.txt'".into())
    }
}

const PREREQ_META: &[(&str, &str, &str)] = &[
    (
        "pub_get",
        "when dependencies are out of date",
        "flutter: pub get required",
    ),
    (
        "build_runner",
        "when generated files are missing",
        "dart: codegen required",
    ),
    (
        "tf_init",
        "when the working directory is not initialized",
        "terraform: init required",
    ),
    (
        "tf_upgrade",
        "when provider locks are stale",
        "terraform: init -upgrade required",
    ),
    (
        "tf_workspace",
        "when the workspace is not selected",
        "terraform: workspace required",
    ),
    (
        "helm_deps",
        "when chart dependencies are missing",
        "helm: dependency update required",
    ),
    (
        "kubectl_context",
        "when the cluster context is unset",
        "kubectl: context required",
    ),
    (
        "docker_context",
        "when the daemon context is unset",
        "docker: daemon context required",
    ),
    (
        "uv_sync",
        "when the environment or uv.lock is out of date",
        "uv: sync required",
    ),
    (
        "tflint_init",
        "when TFLint plugins are not installed",
        "tflint: init required",
    ),
    (
        "cargo_deny_fetch",
        "when the advisory database is missing",
        "cargo-deny: fetch required",
    ),
    (
        "bundle_audit_update",
        "when the Ruby advisory database is missing",
        "bundle-audit: update required",
    ),
    (
        "bundle_install",
        "when Bundler gems are missing or out of date",
        "bundler: install required",
    ),
];

/// The rule's text from its slots, or `None` when a slot is not safe to show.
pub fn render(class: Class, slots: &BTreeMap<String, String>, check: &Check) -> Option<String> {
    let get = |name: &str| slots.get(name).map_or("", String::as_str);
    // Every substituted value must be an allowlisted token; the root is empty.
    let safe = |values: &[&str]| {
        values
            .iter()
            .all(|value| value.split(' ').all(privacy::safe_token))
    };
    let text = match class {
        Class::MissingProgram => {
            let (program, alternative) = (get("program"), get("alternative"));
            match get("kind") {
                "relative" => {
                    safe(&[program]).then_some(())?;
                    format!("`{program}` does not exist here; check the path before running it.")
                }
                "module" => {
                    let python = if get("python").is_empty() { "python3" } else { get("python") };
                    safe(&[program, python]).then_some(())?;
                    if alternative.is_empty() {
                        format!("`{python}` on this machine has no `{program}` module.")
                    } else {
                        safe(&[alternative]).then_some(())?;
                        format!(
                            "Use `{alternative}`, not `{python} -m {program}`; `{python}` on this machine has no `{program}` module."
                        )
                    }
                }
                _ => {
                    safe(&[program]).then_some(())?;
                    if alternative.is_empty() {
                        format!("`{program}` is not installed on this machine.")
                    } else {
                        safe(&[alternative]).then_some(())?;
                        format!(
                            "Use `{alternative}`, not `{program}`; `{program}` is not installed on this machine."
                        )
                    }
                }
            }
        }
        Class::ZshGlob => format!(
            "Quote glob patterns in shell arguments, as in `{}`; zsh stops a command at an unmatched glob.",
            glob_example(get("example")).1
        ),
        Class::ZshEquals => "Quote shell words that start with `=`, as in `echo '=== done'`; zsh expands them as commands.".to_owned(),
        Class::WrongDirectory => {
            let (program, from, to, manifest) =
                (get("program"), get("from"), get("to"), get("manifest"));
            safe(&[program, manifest]).then_some(())?;
            let manifest_label = match manifest {
                ".tf" => "Terraform files",
                "MODULE.bazel" => "Bazel workspace file",
                _ => manifest,
            };
            if to.is_empty() {
                safe(&[from]).then_some(())?;
                format!("Run `{program}` from the repository root, not `{from}/`.")
            } else if from.is_empty() {
                safe(&[to]).then_some(())?;
                format!("Run `{program}` from `{to}/`; the repository root has no {manifest_label}.")
            } else {
                safe(&[from, to]).then_some(())?;
                format!("Run `{program}` from `{to}/`; `{from}/` has no {manifest_label}.")
            }
        }
        Class::UnknownTarget => {
            let (stem, x, y) = (get("stem"), get("name"), get("replacement"));
            safe(&[stem, x, y]).then_some(())?;
            match get("kind") {
                "package" => {
                    let flag = if get("flag").is_empty() { "-p" } else { get("flag") };
                    safe(&[flag]).then_some(())?;
                    format!("Use `{stem} {flag} {y}`; there is no package `{x}`.")
                }
                "target" => {
                    let (flag, kind) = (get("flag"), get("target_kind"));
                    safe(&[flag, kind]).then_some(())?;
                    format!("Use `{stem} {flag} {y}`; there is no {kind} target `{x}`.")
                }
                "workspace" => format!("Use `{stem} {y}`; there is no workspace `{x}`."),
                "filter" => {
                    let flag = if get("flag").is_empty() {
                        "--filter"
                    } else {
                        get("flag")
                    };
                    safe(&[flag]).then_some(())?;
                    format!("Use `{stem} {flag} {y}`; no workspace matched `{x}`.")
                }
                "script" => format!("Run `{stem} {y}`; there is no `{x}` script."),
                "make" => format!("Run `make {y}`; there is no `{x}` target."),
                "bazel" => format!("Use `{stem} //{y}`; there is no Bazel target `//{x}`."),
                "zig" => format!("Run `zig build {y}`; there is no `{x}` build step."),
                "rake" => format!("Run `rake {y}`; there is no `{x}` task."),
                "docker_target" => {
                    let flag = if get("flag").is_empty() {
                        "--target"
                    } else {
                        get("flag")
                    };
                    safe(&[flag]).then_some(())?;
                    format!("Use `{stem} {flag} {y}`; there is no build stage `{x}`.")
                }
                _ => format!("Use `{stem} {y}`, not `{stem} {x}`; `{stem} {x}` is not available here."),
            }
        }
        Class::UnknownOption => {
            let (stem, flag, replacement) = (get("stem"), get("flag"), get("replacement"));
            safe(&[stem, flag]).then_some(())?;
            if replacement.is_empty() {
                format!("`{stem}` here does not accept `{flag}`.")
            } else {
                safe(&[replacement]).then_some(())?;
                format!("`{stem}` here does not accept `{flag}`; use `{replacement}`.")
            }
        }
        Class::MissingOption => {
            let (stem, flag, value, from) =
                (get("stem"), get("flag"), get("value"), get("from"));
            safe(&[stem, flag]).then_some(())?;
            if flag == "--build-arg" && !value.is_empty() {
                safe(&[value]).then_some(())?;
                format!("Pass `--build-arg {value}=...` to `{stem}`.")
            } else if !from.is_empty() && !value.is_empty() {
                safe(&[from, value]).then_some(())?;
                format!("Use `{flag} {value}`, not `{flag} {from}`, with `{stem}`.")
            } else if !value.is_empty() {
                safe(&[value]).then_some(())?;
                format!("Pass `{flag} {value}` to `{stem}`.")
            } else {
                format!("Pass `{flag}` to `{stem}`.")
            }
        }
        Class::WrongTestPath => {
            let (stem, from, to) = (get("stem"), get("from"), get("to"));
            safe(&[stem, from, to]).then_some(())?;
            format!("`{stem}` tests are under `{to}/`, not `{from}/`.")
        }
        Class::EmptyTests => {
            let (stem, fix, from) = (get("stem"), get("fix"), get("from"));
            safe(&[stem, fix]).then_some(())?;
            let place = if from.is_empty() {
                "at the repository root".to_owned()
            } else {
                safe(&[from]).then_some(())?;
                format!("in `{from}/`")
            };
            if get("form") == "dir" {
                format!("Run `{stem}` from `{fix}/`; {place} it runs no tests.")
            } else if from.is_empty() {
                format!("Run tests with `{stem} {fix}`; plain `{stem}` here runs no tests.")
            } else {
                format!("Run tests with `{stem} {fix}`; plain `{stem}` {place} runs no tests.")
            }
        }
        Class::WrongPackageManager => {
            let (wrong, right) = (get("from"), get("to"));
            safe(&[wrong, right]).then_some(())?;
            match check {
                Check::Verified(detail) if detail.ends_with("packageManager") => format!(
                    "Use `{right}`, not `{wrong}`; package.json names {right} in packageManager."
                ),
                Check::Verified(detail) => {
                    let lockfile = basename(detail);
                    format!("Use `{right}`, not `{wrong}`; this project has {lockfile}.")
                }
                _ => format!("Use `{right}`, not `{wrong}`, in this project."),
            }
        }
        Class::PrerequisiteStep => {
            let (kind, prereq, stem) = (get("kind"), get("prereq"), get("stem"));
            safe(&[prereq, stem]).then_some(())?;
            let reason = PREREQ_META
                .iter()
                .find_map(|&(k, r, _)| (k == kind).then_some(r))
                .unwrap_or("before running it");
            format!("Run `{prereq}` before `{stem}` {reason}.")
        }
        Class::ToolchainWrapper => {
            let (kind, wrong, right) = (get("kind"), get("from"), get("to"));
            safe(&[wrong, right]).then_some(())?;
            match (kind, check) {
                ("fvm", Check::Verified(detail)) => {
                    let file = basename(detail);
                    format!("Use `{right}`, not `{wrong}`; this project pins its SDK in {file}.")
                }
                ("uv", Check::Verified(detail)) => {
                    let file = basename(detail);
                    format!("Use `{right}`, not `{wrong}`; this project has {file}.")
                }
                ("buildx", _) => {
                    format!("Use `{right}`, not `{wrong}`, for BuildKit features here.")
                }
                ("bundler", Check::Verified(detail)) => {
                    let file = basename(detail);
                    format!("Use `{right}`, not `{wrong}`; this project has {file}.")
                }
                _ => format!("Use `{right}`, not `{wrong}`, in this project."),
            }
        }
        Class::RecurringFailure => {
            let kind = get("kind");
            let stem = get("stem");
            safe(&[stem]).then_some(())?;
            match kind {
                "go_data_race" => {
                    let target = get("target");
                    if target.is_empty() {
                        "Recurring `go test` data race (`WARNING: DATA RACE`); guard shared state and verify with `go test -race`.".to_owned()
                    } else {
                        safe(&[target]).then_some(())?;
                        format!(
                            "Recurring `go test` data race in `{target}`; guard shared state and verify with `go test -race`."
                        )
                    }
                }
                "nextest_failure" => {
                    let (status, target) = (get("status"), get("target"));
                    safe(&[status, target]).then_some(())?;
                    match status {
                        "TIMEOUT" => format!(
                            "Recurring `cargo nextest` `TIMEOUT` in `{target}`; check blocking I/O or slow-timeout config."
                        ),
                        "SIGSEGV" => format!(
                            "Recurring `cargo nextest` `SIGSEGV` in `{target}`; inspect unsafe/FFI code under a sanitizer."
                        ),
                        "LEAK-FAIL" => format!(
                            "Recurring `cargo nextest` `LEAK-FAIL` in `{target}`; close child processes and handles on exit."
                        ),
                        _ => return None,
                    }
                }
                "pretty_assertions" => {
                    let target = get("target");
                    if target.is_empty() {
                        format!(
                            "Recurring `pretty_assertions` diff failure in `{stem}`; check the `< left / right >` delta."
                        )
                    } else {
                        safe(&[target]).then_some(())?;
                        format!(
                            "Recurring `pretty_assertions` diff in `{stem}` test `{target}`; check `< left / right >` delta."
                        )
                    }
                }
                "trivy_finding" => {
                    let rule = get("rule");
                    safe(&[rule]).then_some(())?;
                    format!(
                        "Recurring `{stem}` finding `{rule}`; remediate or document a `.trivyignore` entry."
                    )
                }
                "checkov_finding" => {
                    let rule = get("rule");
                    safe(&[rule]).then_some(())?;
                    format!(
                        "Recurring `checkov` policy failure `{rule}`; fix the IaC resource or add a justified skip."
                    )
                }
                "oxlint_rule" => {
                    let rule = get("rule");
                    safe(&[rule]).then_some(())?;
                    format!(
                        "Recurring `oxlint` rule `{rule}`; fix lint violations before rerunning checks."
                    )
                }
                "terraform_validate" => {
                    let error = get("error");
                    safe(&[error]).then_some(())?;
                    format!(
                        "Recurring `{stem}` error `{error}`; check variable declarations and provider schemas."
                    )
                }
                "audit_vuln" => {
                    let advisory = get("advisory");
                    safe(&[advisory]).then_some(())?;
                    format!(
                        "Recurring `{stem}` advisory `{advisory}`; upgrade or pin a patched dependency version."
                    )
                }
                "cargo_deny" => {
                    let code = get("code");
                    if !is_cargo_deny_code(code) {
                        return None;
                    }
                    safe(&[code]).then_some(())?;
                    format!(
                        "Recurring `cargo deny check` finding `{code}`; update dependencies or `deny.toml` policy."
                    )
                }
                "proptest_failure" => {
                    let target = get("target");
                    if target.is_empty() {
                        format!(
                            "Recurring `proptest` failure in `{stem}`; inspect `minimal failing input`."
                        )
                    } else {
                        safe(&[target]).then_some(())?;
                        format!(
                            "Recurring `proptest` failure in `{stem}` (`{target}`); inspect `minimal failing input`."
                        )
                    }
                }
                "kubectl_warning" => {
                    let reason = get("reason");
                    let hint = match reason {
                        "FailedScheduling" => {
                            "check resource requests, taints, and selectors"
                        }
                        "CrashLoopBackOff" => {
                            "inspect previous container logs and startup config"
                        }
                        "OOMKilled" => {
                            "raise container memory limits or profile usage"
                        }
                        "FailedMount" => {
                            "verify volume mounts, PVCs, and referenced ConfigMaps"
                        }
                        "BackOff" => {
                            "inspect container exit status and restart logs"
                        }
                        "Unhealthy" => {
                            "check probe endpoints and startup delays"
                        }
                        _ => return None,
                    };
                    format!("Recurring `{stem}` `Warning` `{reason}`; {hint}.")
                }
                _ => return None,
            }
        }
    };
    (privacy::safe_rule_text(&text) && !justless_core::redact::finds_secret(&text)).then_some(text)
}

/// A short wrong and right pair from the rule's slots, never from raw commands.
pub fn example(
    class: Class,
    slots: &BTreeMap<String, String>,
) -> Option<(String, String, &'static str)> {
    let get = |name: &str| slots.get(name).map_or("", String::as_str);
    let within = |dir: &str| {
        if dir.is_empty() {
            " (in the repository root)".to_owned()
        } else {
            format!(" (in {dir}/)")
        }
    };
    let pair = match class {
        Class::MissingProgram | Class::ZshEquals => return None,
        Class::ZshGlob => {
            let (wrong, right) = glob_example(get("example"));
            (wrong, right, "zsh: no matches found")
        }
        Class::WrongDirectory => {
            let command = if get("command").is_empty() {
                get("program")
            } else {
                get("command")
            };
            if !command.split(' ').all(privacy::safe_token) {
                return None;
            }
            let wrong = if get("from").is_empty() {
                command.to_owned()
            } else {
                format!("{command}{}", within(get("from")))
            };
            let signal = match get("manifest") {
                "Makefile" => "make: no makefile",
                "Cargo.toml" => "cargo: no Cargo.toml",
                "package.json" => "npm: no package.json",
                "go.mod" => "go: no go.mod",
                "pubspec.yaml" => "flutter: no pubspec.yaml",
                ".tf" => "terraform: no configuration files",
                "Dockerfile" => "docker: no Dockerfile",
                "Chart.yaml" => "helm: no Chart.yaml",
                "MODULE.bazel" => "bazel: not in workspace",
                "build.zig" => "zig: no build.zig",
                "Rakefile" => "rake: no Rakefile",
                "Gemfile" => "bundler: no Gemfile",
                _ => "uv: no pyproject.toml",
            };
            (wrong, format!("{command}{}", within(get("to"))), signal)
        }
        Class::UnknownTarget => {
            let (stem, x, y, flag) = (get("stem"), get("name"), get("replacement"), get("flag"));
            match get("kind") {
                "package" | "target" => {
                    let flag = if flag.is_empty() { "-p" } else { flag };
                    let signal = if get("kind") == "package" {
                        if stem.starts_with("uv") {
                            "uv: unknown package"
                        } else {
                            "cargo: unknown package"
                        }
                    } else {
                        "cargo: unknown target"
                    };
                    (
                        format!("{stem} {flag} {x}"),
                        format!("{stem} {flag} {y}"),
                        signal,
                    )
                }
                "workspace" => (
                    format!("{stem} {x}"),
                    format!("{stem} {y}"),
                    "terraform: unknown workspace",
                ),
                "filter" => {
                    let flag = if flag.is_empty() { "--filter" } else { flag };
                    (
                        format!("{stem} {flag} {x}"),
                        format!("{stem} {flag} {y}"),
                        "pnpm: unmatched filter",
                    )
                }
                "script" => {
                    let signal = match stem.split(' ').next().unwrap_or("npm") {
                        "pnpm" => "pnpm: missing script",
                        "yarn" => "yarn: missing script",
                        "bun" => "bun: missing script",
                        _ => "npm: missing script",
                    };
                    (format!("{stem} {x}"), format!("{stem} {y}"), signal)
                }
                "make" => (
                    format!("make {x}"),
                    format!("make {y}"),
                    "make: no rule to make target",
                ),
                "bazel" => (
                    format!("{stem} //{x}"),
                    format!("{stem} //{y}"),
                    "bazel: unknown target",
                ),
                "zig" => (
                    format!("zig build {x}"),
                    format!("zig build {y}"),
                    "zig: unknown build step",
                ),
                "rake" => (
                    format!("rake {x}"),
                    format!("rake {y}"),
                    "rake: unknown task",
                ),
                "docker_target" => {
                    let flag = if flag.is_empty() { "--target" } else { flag };
                    (
                        format!("{stem} {flag} {x}"),
                        format!("{stem} {flag} {y}"),
                        "docker: unknown build stage",
                    )
                }
                _ => (
                    format!("{stem} {x}"),
                    format!("{stem} {y}"),
                    "unknown subcommand",
                ),
            }
        }
        Class::UnknownOption => {
            let (stem, flag, replacement) = (get("stem"), get("flag"), get("replacement"));
            let right = if replacement.is_empty() {
                stem.to_owned()
            } else {
                format!("{stem} {replacement}")
            };
            (format!("{stem} {flag}"), right, "unknown option")
        }
        Class::MissingOption => {
            let (stem, flag, value, from) = (get("stem"), get("flag"), get("value"), get("from"));
            if flag == "--build-arg" && !value.is_empty() {
                (
                    stem.to_owned(),
                    format!("{stem} --build-arg {value}=..."),
                    "docker: missing build-arg",
                )
            } else if !from.is_empty() && !value.is_empty() {
                (
                    format!("{stem} {flag} {from}"),
                    format!("{stem} {flag} {value}"),
                    "wrong option value",
                )
            } else if !value.is_empty() {
                (
                    stem.to_owned(),
                    format!("{stem} {flag} {value}"),
                    "missing option",
                )
            } else {
                (stem.to_owned(), format!("{stem} {flag}"), "missing option")
            }
        }
        Class::WrongTestPath => (
            format!("{} {}/…", get("stem"), get("from")),
            format!("{} {}/…", get("stem"), get("to")),
            "test path not found",
        ),
        Class::EmptyTests => {
            let right = if get("form") == "dir" {
                format!("{}{}", get("stem"), within(get("fix")))
            } else {
                format!("{} {}", get("stem"), get("fix"))
            };
            (get("stem").to_owned(), right, "no tests ran")
        }
        Class::WrongPackageManager => (
            get("from").to_owned(),
            get("to").to_owned(),
            "package manager",
        ),
        Class::PrerequisiteStep => {
            let (kind, prereq, stem) = (get("kind"), get("prereq"), get("stem"));
            let signal = PREREQ_META
                .iter()
                .find_map(|&(k, _, s)| (k == kind).then_some(s))
                .unwrap_or("prerequisite step required");
            (stem.to_owned(), format!("{prereq} && {stem}"), signal)
        }
        Class::ToolchainWrapper => {
            let (kind, wrong, right) = (get("kind"), get("from"), get("to"));
            let signal = match kind {
                "fvm" => "flutter: SDK version mismatch",
                "uv" => "python: module missing outside uv",
                "buildx" => "docker: buildx required",
                "bundler" => "bundler: gem mismatch outside bundle exec",
                _ => "toolchain wrapper",
            };
            (wrong.to_owned(), right.to_owned(), signal)
        }
        Class::RecurringFailure => return None,
    };
    let (wrong, right, signal) = pair;
    (!justless_core::redact::finds_secret(&wrong) && !justless_core::redact::finds_secret(&right))
        .then_some((wrong, right, signal))
}

/// Recency-weighted sessions: each session counts 0.5^(age/14) by its last failure.
pub fn score(candidate: &Candidate, today: u64) -> f64 {
    let score: f64 = candidate
        .sessions
        .values()
        .map(|last| {
            let age = today.saturating_sub(last / 86_400_000);
            0.5f64.powf(age as f64 / 14.0)
        })
        .sum();
    (score * 100.0).round() / 100.0
}

/// Whether one confirmed correction is enough for this rule.
pub fn single_correction(candidate: &Candidate) -> bool {
    candidate.corrections > 0
        && match candidate.class {
            Class::MissingProgram => {
                candidate
                    .slots
                    .get("kind")
                    .is_some_and(|kind| kind == "program")
                    && candidate.slots.contains_key("alternative")
            }
            Class::WrongDirectory
            | Class::WrongPackageManager
            | Class::PrerequisiteStep
            | Class::ToolchainWrapper => true,
            _ => false,
        }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn measures_typos() {
        assert_eq!(distance("ammend", "amend"), 1);
        assert_eq!(distance("tset", "test"), 1);
        assert!(typo("ammend", "amend"));
        assert!(!typo("-n", "--last"));
        assert!(!typo("test", "test:unit"));
    }

    #[test]
    fn names_stems_and_word_changes() {
        let words = |text: &str| -> Vec<String> { text.split(' ').map(str::to_owned).collect() };
        assert_eq!(stem(&words("./tool.py -n 4")), "./tool.py");
        assert_eq!(stem(&words("python3 -m pytest tests")), "pytest");
        assert_eq!(stem(&words("uv run pytest api")), "pytest");
        assert_eq!(stem(&words("cargo test -p core")), "cargo test");
        assert_eq!(
            added_words(&words("cargo test"), &words("cargo test -p core")),
            Some(words("-p core"))
        );
        assert_eq!(
            added_words(&words("cargo test"), &words("cargo test")),
            None
        );
        assert_eq!(canonical(&words("npm test")), words("npm run test"));
        assert!(contains_word("try --set-upstream origin", "--set-upstream"));
        assert!(!contains_word("try --set-upstream-to", "--set-upstream"));
        assert_eq!(
            unquoted_words("echo '===' ===== \"a b\""),
            ["echo", "====="]
        );
    }

    #[test]
    fn reads_every_signature_line() {
        let cases: &[(&str, Hit)] = &[
            (
                "make: *** No targets specified and no makefile found.  Stop.",
                Hit::NoMakefile,
            ),
            (
                "make: *** No rule to make target `lint'.  Stop.",
                Hit::NoRule("lint".into()),
            ),
            (
                "make: *** No rule to make target 'lint'.  Stop.",
                Hit::NoRule("lint".into()),
            ),
            (
                "error: could not find `Cargo.toml` in `/x` or any parent directory",
                Hit::NoCargoToml,
            ),
            (
                "npm error code ENOENT\nnpm error path /x/package.json",
                Hit::NoPackageJson,
            ),
            (
                "error: No `pyproject.toml` found in current directory or any parent directory",
                Hit::NoPyproject,
            ),
            (
                "go: go.mod file not found in current directory or any parent directory; see 'go help modules'",
                Hit::NoGoMod,
            ),
            (
                "pattern ./...: directory prefix . does not contain main module or its selected dependencies",
                Hit::NoGoMod,
            ),
            (
                "error: package ID specification `core` did not match any packages",
                Hit::CargoPackage("core".into()),
            ),
            (
                "error: no test target named `api`.",
                Hit::CargoTarget("test", "api".into()),
            ),
            (
                "error: no such command: `nextest`",
                Hit::NoSuchCommand("nextest".into()),
            ),
            (
                "git: 'stauts' is not a git command. See 'git --help'.",
                Hit::NoSuchCommand("stauts".into()),
            ),
            (
                "npm error Missing script: \"test\"",
                Hit::MissingScript("test".into()),
            ),
            (
                "\u{2009}ERR_PNPM_NO_SCRIPT\u{2009} Missing script: lint",
                Hit::MissingScript("lint".into()),
            ),
            (
                "\u{2009}ERR_PNPM_RECURSIVE_EXEC_FIRST_FAIL\u{2009} Command \"lint\" not found",
                Hit::MissingScript("lint".into()),
            ),
            (
                "error Command \"lint\" not found.",
                Hit::MissingScript("lint".into()),
            ),
            (
                "Usage Error: Couldn't find a script named \"lint\".",
                Hit::MissingScript("lint".into()),
            ),
            (
                "error: Script not found \"lint\"",
                Hit::MissingScript("lint".into()),
            ),
            (
                "error: unexpected argument '--nope' found",
                Hit::UnknownOption("--nope".into()),
            ),
            (
                "error: Found argument '--nope' which wasn't expected, or isn't valid in this context",
                Hit::UnknownOption("--nope".into()),
            ),
            (
                "error: unknown option `ammend'",
                Hit::UnknownOption("--ammend".into()),
            ),
            ("error: unknown switch `x'", Hit::UnknownOption("-x".into())),
            (
                "fatal: unrecognized argument: --nope",
                Hit::UnknownOption("--nope".into()),
            ),
            (
                "ls: unrecognized option `--include=*.zz'",
                Hit::UnknownOption("--include".into()),
            ),
            (
                "head: invalid option -- 'z'",
                Hit::UnknownOption("-z".into()),
            ),
            ("cut: illegal option -- z", Hit::UnknownOption("-z".into())),
            (
                "tool.py: error: unrecognized arguments: -n",
                Hit::UnknownOption("-n".into()),
            ),
            (
                "tool.py: error: the following arguments are required: --x",
                Hit::RequiredOption("--x".into()),
            ),
            (
                "ERROR: file or directory not found: tests/test_api.py",
                Hit::TestPath("tests/test_api.py".into()),
            ),
            (
                "ERROR: not found: tests/test_api.py::test_x",
                Hit::TestPath("tests/test_api.py::test_x".into()),
            ),
            (
                "Could not find 'tests/x.test.js'",
                Hit::TestPath("tests/x.test.js".into()),
            ),
            (
                "npm error Unsupported URL Type \"workspace:\": workspace:*",
                Hit::WorkspaceProtocol,
            ),
            (
                "Usage Error: This project is configured to use pnpm because /x/package.json has a \"packageManager\" field",
                Hit::Corepack("pnpm".into()),
            ),
            (
                "Usage Error: This project is configured to use bun because /x/package.json has a \"packageManager\" field",
                Hit::Corepack("bun".into()),
            ),
            ("Error: No pubspec.yaml file found.", Hit::NoPubspecYaml),
            ("Error: No configuration files", Hit::NoTerraformConfig),
            (
                "ERROR: failed to solve: failed to read dockerfile: open Dockerfile: no such file or directory",
                Hit::NoDockerfile,
            ),
            ("Error: Chart.yaml file is missing", Hit::NoChartYaml),
            (
                "error - Target of URI doesn't exist: 'package:app/main.dart'.",
                Hit::FlutterPubGet,
            ),
            (
                "error - Target of URI hasn't been generated: 'package:app/user.g.dart'.",
                Hit::DartCodegen,
            ),
            (
                "Because app requires SDK version >=3.5.0 <4.0.0, version solving failed.",
                Hit::FlutterSdkMismatch,
            ),
            (
                "Error: Inconsistent dependency lock file",
                Hit::TerraformUpgrade,
            ),
            ("Error: Initialization required.", Hit::TerraformInit),
            (
                "Error: Error acquiring the state lock",
                Hit::TerraformStateLock,
            ),
            (
                "Error: Workspace \"prd\" doesn't exist.",
                Hit::TerraformWorkspace("prd".into()),
            ),
            (
                "Error: Resource cannot be used with the \"default\" workspace",
                Hit::TerraformWorkspaceError,
            ),
            (
                "Error: found in Chart.yaml, but missing in charts/ directory: redis",
                Hit::HelmDeps,
            ),
            (
                "Error from server (NotFound): pods \"api-0\" not found",
                Hit::KubectlNotFound,
            ),
            (
                "No resources found in default namespace.",
                Hit::KubectlEmptyNamespace("default".into()),
            ),
            ("error: current-context is not set", Hit::KubectlContext),
            (
                "Cannot connect to the Docker daemon at unix:///var/run/docker.sock. Is the docker daemon running?",
                Hit::DockerDaemon,
            ),
            (
                "ERROR: Multi-platform build is not supported for the docker driver.",
                Hit::DockerBuildx,
            ),
            (
                "ERROR: failed to solve: failed to compute cache key: not found",
                Hit::DockerBuildFailed,
            ),
            (
                "error: The lockfile at `uv.lock` needs to be updated, but `--locked` was provided.",
                Hit::UvSync,
            ),
            (
                "ModuleNotFoundError: No module named 'fastapi'",
                Hit::ModuleNotFound,
            ),
            (
                "error: Package `api` not found in workspace",
                Hit::UvPackage("api".into()),
            ),
            (
                "ERR_PNPM_NO_MATCHING_WORKSPACE  No projects matched the filters in /repo",
                Hit::PnpmFilter,
            ),
        ];
        for (line, expected) in cases {
            assert!(hits(line).contains(expected), "{line}: {:?}", hits(line));
            assert!(may_signal(line), "{line}");
        }
        assert!(!may_signal(
            "   Compiling x v0.1.0\n    Finished `dev` profile\ntest result: ok."
        ));
        assert!(hits("head: invalid option -- '-'").is_empty());
    }

    #[test]
    fn reads_every_self_evident_line() {
        let missing = |line: &str| -> Vec<(&'static str, String)> {
            MISSING
                .iter()
                .flat_map(|(pattern, kind)| {
                    pattern
                        .captures_iter(line)
                        .map(|captures| (kind.name(), captures[1].to_owned()))
                        .collect::<Vec<_>>()
                })
                .collect()
        };
        for (line, kind, operand) in [
            ("zsh:1: command not found: gh", "program", "gh"),
            ("zsh: command not found: gh", "program", "gh"),
            ("(eval):1: command not found: gh", "program", "gh"),
            ("/bin/sh: gh: command not found", "program", "gh"),
            ("bash: line 3: gh: command not found", "program", "gh"),
            ("/bin/dash: 1: gh: not found", "program", "gh"),
            ("sh: 1: gh: not found", "program", "gh"),
            (
                "zsh:1: no such file or directory: ./gradlew",
                "relative",
                "./gradlew",
            ),
            (
                "justless: run gh: No such file or directory (os error 2)",
                "program",
                "gh",
            ),
            (
                "/Library/Developer/CommandLineTools/usr/bin/python3: No module named pytest",
                "module",
                "pytest",
            ),
        ] {
            assert_eq!(missing(line), [(kind, operand.to_owned())], "{line}");
            assert!(may_signal(line), "{line}");
        }
        for line in [
            "zsh:1: no matches found: --include=*.zz",
            "zsh:1: ==== not found",
        ] {
            assert!(may_signal(line), "{line}");
        }
        assert!(missing("ModuleNotFoundError: No module named 'requests'").is_empty());
        let glob = GLOB
            .captures("zsh:1: no matches found: --include=*.zz")
            .unwrap();
        assert_eq!(&glob[1], "--include=*.zz");
        let equals = EQUALS.captures("zsh:1: ==== not found").unwrap();
        assert_eq!(&equals[1], "====");
        assert_eq!(glob_example("--include=*.zz").1, "--include='*.zz'");
        assert_eq!(glob_example("*.py").1, "'*.py'");
        assert_eq!(glob_example("src/**/x").1, "'*.txt'");
    }

    #[test]
    fn learns_pnpm_yarn_bun_missing_scripts_bun_manager_and_go_mod_directory() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("package.json"),
            r#"{"scripts":{"check":"echo ok"}}"#,
        )
        .unwrap();
        std::fs::create_dir_all(root.join("backend")).unwrap();
        std::fs::write(root.join("backend/go.mod"), "module example.com/backend\n").unwrap();
        std::fs::write(root.join("bun.lock"), "{}\n").unwrap();

        let make_event =
            |thread: &str, time_ms: u64, dir_rel: &str, argv: &[&str], code: i32, body: &str| {
                let raw = argv.join(" ");
                let cmd = Cmd {
                    checkout: String::new(),
                    dir: dir_rel.to_owned(),
                    argv: argv.iter().map(|s| (*s).to_owned()).collect(),
                    masked: false,
                };
                Event {
                    thread: thread.to_owned(),
                    session: thread.to_owned(),
                    transcript: false,
                    codex: false,
                    time_ms,
                    raw,
                    env: Vec::new(),
                    shape: events::Shape::Simple(cmd),
                    status: Status::Code(code),
                    texts: vec![events::Text {
                        run: Some(format!("run-{time_ms}")),
                        stream: "stderr",
                        body: body.to_owned(),
                    }],
                    tests: events::Tests::default(),
                    failure_bytes: body.len() as u64,
                    pointer: Pointer::Run {
                        id: format!("run-{time_ms}"),
                        stream: "stderr",
                    },
                }
            };

        let events = vec![
            // pnpm missing script (without `run`, paired with `pnpm run check`)
            make_event(
                "s1",
                1_000,
                "",
                &["pnpm", "lint"],
                1,
                "\u{2009}ERR_PNPM_NO_SCRIPT\u{2009} Missing script: lint\n\nCommand \"lint\" not found.\n",
            ),
            make_event("s1", 2_000, "", &["pnpm", "run", "check"], 0, "ok\n"),
            // yarn v1 missing script
            make_event(
                "s2",
                3_000,
                "",
                &["yarn", "lint"],
                1,
                "error Command \"lint\" not found.\n",
            ),
            make_event("s2", 4_000, "", &["yarn", "check"], 0, "ok\n"),
            // yarn berry missing script (different script name to keep distinct candidate)
            make_event(
                "s3",
                5_000,
                "",
                &["yarn", "run", "format"],
                1,
                "Usage Error: Couldn't find a script named \"format\".\n",
            ),
            make_event("s3", 6_000, "", &["yarn", "run", "check"], 0, "ok\n"),
            // bun missing script
            make_event(
                "s4",
                7_000,
                "",
                &["bun", "run", "lint"],
                1,
                "error: Script not found \"lint\"\n",
            ),
            make_event("s4", 8_000, "", &["bun", "run", "check"], 0, "ok\n"),
            // WrongPackageManager: npm -> bun via workspace protocol
            make_event(
                "s5",
                9_000,
                "",
                &["npm", "install"],
                1,
                "npm error Unsupported URL Type \"workspace:\": workspace:*\n",
            ),
            make_event("s5", 10_000, "", &["bun", "install"], 0, "done\n"),
            // WrongDirectory: go.mod missing at root, succeeds in backend/
            make_event(
                "s6",
                11_000,
                "",
                &["go", "test", "./..."],
                1,
                "go: go.mod file not found in current directory or any parent directory; see 'go help modules'\n",
            ),
            make_event("s6", 12_000, "backend", &["go", "test", "./..."], 0, "ok\n"),
        ];

        let analysis = analyze(root, &events);
        let env = Env {
            path: None,
            shell: None,
        };
        let rendered: Vec<_> = analysis
            .candidates
            .iter()
            .map(|c| {
                let chk = check(root, &env, c.class, &c.slots);
                let text = render(c.class, &c.slots, &chk).expect("renderable");
                let ex = example(c.class, &c.slots);
                (c.class, chk, text, ex)
            })
            .collect();

        assert!(
            rendered.iter().any(|(class, chk, text, ex)| {
                *class == Class::UnknownTarget
                    && *chk == Check::Verified("package.json scripts".into())
                    && text == "Run `pnpm run check`; there is no `lint` script."
                    && ex.as_ref().map(|e| e.2) == Some("pnpm: missing script")
            }),
            "missing pnpm script rule: {rendered:#?}"
        );
        assert!(
            rendered.iter().any(|(class, chk, text, ex)| {
                *class == Class::UnknownTarget
                    && *chk == Check::Verified("package.json scripts".into())
                    && text == "Run `yarn run check`; there is no `lint` script."
                    && ex.as_ref().map(|e| e.2) == Some("yarn: missing script")
            }),
            "missing yarn v1 script rule: {rendered:#?}"
        );
        assert!(
            rendered.iter().any(|(class, chk, text, ex)| {
                *class == Class::UnknownTarget
                    && *chk == Check::Verified("package.json scripts".into())
                    && text == "Run `yarn run check`; there is no `format` script."
                    && ex.as_ref().map(|e| e.2) == Some("yarn: missing script")
            }),
            "missing yarn berry script rule: {rendered:#?}"
        );
        assert!(
            rendered.iter().any(|(class, chk, text, ex)| {
                *class == Class::UnknownTarget
                    && *chk == Check::Verified("package.json scripts".into())
                    && text == "Run `bun run check`; there is no `lint` script."
                    && ex.as_ref().map(|e| e.2) == Some("bun: missing script")
            }),
            "missing bun script rule: {rendered:#?}"
        );
        assert!(
            rendered.iter().any(|(class, chk, text, _)| {
                *class == Class::WrongPackageManager
                    && *chk == Check::Verified("bun.lock".into())
                    && text == "Use `bun`, not `npm`; this project has bun.lock."
            }),
            "missing bun package manager rule: {rendered:#?}"
        );
        assert!(
            rendered.iter().any(|(class, chk, text, ex)| {
                *class == Class::WrongDirectory
                    && *chk == Check::Verified("backend/go.mod".into())
                    && text == "Run `go` from `backend/`; the repository root has no go.mod."
                    && ex.as_ref().map(|e| e.2) == Some("go: no go.mod")
            }),
            "missing go.mod wrong directory rule: {rendered:#?}"
        );

        // bun.lockb also verifies WrongPackageManager for bun, and a root go.mod
        // makes the WrongDirectory rule stale.
        std::fs::remove_file(root.join("bun.lock")).unwrap();
        std::fs::write(root.join("bun.lockb"), b"bin").unwrap();
        let bun_candidate = analysis
            .candidates
            .iter()
            .find(|c| c.class == Class::WrongPackageManager)
            .unwrap();
        assert_eq!(
            check(root, &env, bun_candidate.class, &bun_candidate.slots),
            Check::Verified("bun.lockb".into())
        );

        std::fs::write(root.join("go.mod"), "module example.com/root\n").unwrap();
        let go_candidate = analysis
            .candidates
            .iter()
            .find(|c| c.class == Class::WrongDirectory)
            .unwrap();
        assert_eq!(
            check(root, &env, go_candidate.class, &go_candidate.slots),
            Check::Stale("go.mod exists".into())
        );
    }

    #[test]
    fn learns_modern_toolchain_recovery_patterns() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("pubspec.yaml"), "name: app\n").unwrap();
        std::fs::write(root.join(".fvmrc"), "{\"flutter\":\"3.24.0\"}\n").unwrap();
        std::fs::create_dir_all(root.join("infra")).unwrap();
        std::fs::write(root.join("infra/main.tf"), "terraform {}\n").unwrap();
        std::fs::create_dir_all(root.join("live")).unwrap();
        std::fs::write(root.join("live/terragrunt.hcl"), "terraform {}\n").unwrap();
        std::fs::create_dir_all(root.join("charts/app")).unwrap();
        std::fs::write(root.join("charts/app/Chart.yaml"), "name: app\n").unwrap();
        std::fs::create_dir_all(root.join("docker")).unwrap();
        std::fs::write(root.join("docker/Dockerfile"), "FROM scratch\n").unwrap();
        std::fs::write(root.join("Dockerfile"), "FROM scratch\n").unwrap();
        std::fs::write(root.join("uv.lock"), "version = 1\n").unwrap();
        std::fs::write(root.join("pnpm-workspace.yaml"), "packages:\n  - apps/*\n").unwrap();

        let mk =
            |thread: &str, time_ms: u64, dir_rel: &str, argv: &[&str], code: i32, body: &str| {
                let cmd = Cmd {
                    checkout: String::new(),
                    dir: dir_rel.to_owned(),
                    argv: argv.iter().map(|s| (*s).to_owned()).collect(),
                    masked: false,
                };
                Event {
                    thread: thread.to_owned(),
                    session: thread.to_owned(),
                    transcript: false,
                    codex: false,
                    time_ms,
                    raw: argv.join(" "),
                    env: Vec::new(),
                    shape: events::Shape::Simple(cmd),
                    status: Status::Code(code),
                    texts: vec![events::Text {
                        run: Some(format!("run-{time_ms}")),
                        stream: "stderr",
                        body: body.to_owned(),
                    }],
                    tests: events::Tests::default(),
                    failure_bytes: body.len() as u64,
                    pointer: Pointer::Run {
                        id: format!("run-{time_ms}"),
                        stream: "stderr",
                    },
                }
            };

        let events = vec![
            // Flutter pub get prerequisite
            mk(
                "f1",
                1_000,
                "",
                &["flutter", "analyze"],
                1,
                "error - Target of URI doesn't exist: 'package:flutter/material.dart'.\n",
            ),
            mk(
                "f1",
                2_000,
                "",
                &["flutter", "pub", "get"],
                0,
                "Got dependencies!\n",
            ),
            mk(
                "f1",
                3_000,
                "",
                &["flutter", "analyze"],
                0,
                "No issues found!\n",
            ),
            // Dart build_runner codegen prerequisite
            mk(
                "f2",
                4_000,
                "",
                &["flutter", "test"],
                1,
                "error - Target of URI hasn't been generated: 'package:app/model.g.dart'.\n",
            ),
            mk(
                "f2",
                5_000,
                "",
                &[
                    "dart",
                    "run",
                    "build_runner",
                    "build",
                    "--delete-conflicting-outputs",
                ],
                0,
                "Succeeded\n",
            ),
            // Flutter FVM SDK mismatch wrapper
            mk(
                "f3",
                6_000,
                "",
                &["flutter", "test"],
                1,
                "Because app requires SDK version >=3.5.0 <4.0.0, version solving failed.\n",
            ),
            mk(
                "f3",
                7_000,
                "",
                &["fvm", "flutter", "test"],
                0,
                "All tests passed!\n",
            ),
            // Terraform init before plan (follow-up plan success must NOT contradict!)
            mk(
                "t1",
                10_000,
                "infra",
                &["terraform", "plan"],
                1,
                "Error: Initialization required. Please run \"terraform init\"\n",
            ),
            mk(
                "t1",
                11_000,
                "infra",
                &["terraform", "init"],
                0,
                "Terraform has been successfully initialized!\n",
            ),
            mk(
                "t1",
                12_000,
                "infra",
                &["terraform", "plan"],
                0,
                "No changes.\n",
            ),
            // OpenTofu init -upgrade
            mk(
                "t2",
                13_000,
                "infra",
                &["tofu", "init"],
                1,
                "Error: Inconsistent dependency lock file\nRun tofu init -upgrade\n",
            ),
            mk(
                "t2",
                14_000,
                "infra",
                &["tofu", "init", "-upgrade"],
                0,
                "OpenTofu initialized!\n",
            ),
            // Terragrunt init before validate
            mk(
                "t3",
                15_000,
                "live",
                &["terragrunt", "validate"],
                1,
                "Error: Module not installed\n",
            ),
            mk("t3", 16_000, "live", &["terragrunt", "init"], 0, "ok\n"),
            // Terraform state lock -> -lock=false
            mk(
                "t4",
                17_000,
                "infra",
                &["terraform", "plan"],
                1,
                "Error: Error acquiring the state lock\n",
            ),
            mk(
                "t4",
                18_000,
                "infra",
                &["terraform", "plan", "-lock=false"],
                0,
                "No changes.\n",
            ),
            // Terraform workspace mismatch (unknown workspace)
            mk(
                "t5",
                19_000,
                "infra",
                &["terraform", "workspace", "select", "stage"],
                1,
                "Error: Workspace \"stage\" doesn't exist.\n",
            ),
            mk(
                "t5",
                20_000,
                "infra",
                &["terraform", "workspace", "select", "production"],
                0,
                "Switched to workspace \"production\".\n",
            ),
            // Helm dependency update
            mk(
                "k1",
                21_000,
                "",
                &["helm", "template", "app", "charts/app"],
                1,
                "Error: found in Chart.yaml, but missing in charts/ directory: redis\n",
            ),
            mk(
                "k1",
                22_000,
                "",
                &["helm", "dependency", "update", "charts/app"],
                0,
                "Saving 1 charts\n",
            ),
            // kubectl exit-0 empty namespace + exit-1 NotFound -> -n staging (aggregated!)
            mk(
                "k2",
                23_000,
                "",
                &["kubectl", "get", "pods"],
                0,
                "No resources found in default namespace.\n",
            ),
            mk(
                "k2",
                24_000,
                "",
                &["kubectl", "-n", "staging", "get", "pods"],
                0,
                "NAME   READY   STATUS\napi-0  1/1     Running\n",
            ),
            mk(
                "k3",
                25_000,
                "",
                &["kubectl", "describe", "pod", "api-0"],
                1,
                "Error from server (NotFound): pods \"api-0\" not found\n",
            ),
            mk(
                "k3",
                26_000,
                "",
                &["kubectl", "describe", "pod", "api-0", "-n", "staging"],
                0,
                "Name: api-0\n",
            ),
            // Privacy guard: kubectl secrets must be dropped as credentials!
            mk(
                "k4",
                27_000,
                "",
                &["kubectl", "get", "secrets"],
                0,
                "No resources found in default namespace.\n",
            ),
            mk(
                "k4",
                28_000,
                "",
                &["kubectl", "-n", "prod", "get", "secrets"],
                0,
                "NAME TYPE\n",
            ),
            // Docker BuildKit: --build-arg (arg name only, never value!), --no-cache, buildx, -f
            mk(
                "d1",
                30_000,
                "",
                &["docker", "build", "."],
                1,
                "ERROR: failed to solve: invalid reference format\n",
            ),
            mk(
                "d1",
                31_000,
                "",
                &["docker", "build", "--build-arg", "APP_ENV=staging", "."],
                0,
                "DONE\n",
            ),
            // Privacy guard: secret build-arg must be dropped!
            mk(
                "d2",
                32_000,
                "",
                &["docker", "build", "."],
                1,
                "ERROR: failed to solve: missing build-arg\n",
            ),
            mk(
                "d2",
                33_000,
                "",
                &["docker", "build", "--build-arg=API_TOKEN=secret123", "."],
                0,
                "DONE\n",
            ),
            mk(
                "d3",
                34_000,
                "",
                &["docker", "build", "."],
                1,
                "ERROR: failed to solve: failed to compute cache key: not found\n",
            ),
            mk(
                "d3",
                35_000,
                "",
                &["docker", "build", "--no-cache", "."],
                0,
                "DONE\n",
            ),
            mk(
                "d4",
                36_000,
                "",
                &[
                    "docker",
                    "build",
                    "--platform",
                    "linux/amd64,linux/arm64",
                    ".",
                ],
                1,
                "ERROR: Multi-platform build is not supported for the docker driver.\n",
            ),
            mk(
                "d4",
                37_000,
                "",
                &[
                    "docker",
                    "buildx",
                    "build",
                    "--platform",
                    "linux/amd64,linux/arm64",
                    ".",
                ],
                0,
                "DONE\n",
            ),
            mk(
                "d5",
                38_000,
                "",
                &["docker", "build", "."],
                1,
                "ERROR: failed to solve: failed to read dockerfile: open Dockerfile: no such file or directory\n",
            ),
            mk(
                "d5",
                39_000,
                "",
                &["docker", "build", "-f", "docker/Dockerfile", "."],
                0,
                "DONE\n",
            ),
            // uv workflow + pnpm monorepo filter
            mk(
                "u1",
                40_000,
                "",
                &["pytest", "tests/"],
                1,
                "ModuleNotFoundError: No module named 'fastapi'\n",
            ),
            mk(
                "u1",
                41_000,
                "",
                &["uv", "run", "pytest", "tests/"],
                0,
                "1 passed\n",
            ),
            mk(
                "u2",
                42_000,
                "",
                &["uv", "run", "--locked", "pytest"],
                1,
                "error: The lockfile at `uv.lock` needs to be updated, but `--locked` was provided.\n",
            ),
            mk(
                "u2",
                43_000,
                "",
                &["uv", "sync"],
                0,
                "Resolved 5 packages\n",
            ),
            mk(
                "u3",
                44_000,
                "",
                &["pnpm", "--filter", "web", "build"],
                1,
                "ERR_PNPM_NO_MATCHING_WORKSPACE  No projects matched the filters\n",
            ),
            mk(
                "u3",
                45_000,
                "",
                &["pnpm", "--filter", "@app/web", "build"],
                0,
                "done\n",
            ),
        ];

        let analysis = analyze(root, &events);
        assert!(
            analysis.credentials >= 1,
            "expected credential drops for kubectl secrets / secret build-arg: {}",
            analysis.credentials
        );
        let env = Env {
            path: None,
            shell: None,
        };
        let rendered: Vec<_> = analysis
            .candidates
            .iter()
            .map(|c| {
                assert!(!c.contradicted, "unexpected contradiction on {:?}", c.slots);
                let chk = check(root, &env, c.class, &c.slots);
                let text = render(c.class, &c.slots, &chk).expect("renderable");
                (c.class, chk, text, c.sessions.len())
            })
            .collect();

        for (expected_class, expected_text, expected_check) in [
            (
                Class::PrerequisiteStep,
                "Run `flutter pub get` before `flutter analyze` when dependencies are out of date.",
                Some(Check::Verified("pubspec.yaml".into())),
            ),
            (
                Class::PrerequisiteStep,
                "Run `dart run build_runner build --delete-conflicting-outputs` before `flutter test` when generated files are missing.",
                Some(Check::Verified("pubspec.yaml".into())),
            ),
            (
                Class::ToolchainWrapper,
                "Use `fvm flutter`, not `flutter`; this project pins its SDK in .fvmrc.",
                Some(Check::Verified(".fvmrc".into())),
            ),
            (
                Class::PrerequisiteStep,
                "Run `terraform init` before `terraform plan` when the working directory is not initialized.",
                Some(Check::Verified("infra/main.tf".into())),
            ),
            (
                Class::MissingOption,
                "Pass `-upgrade` to `tofu init`.",
                Some(Check::Verified("infra/main.tf".into())),
            ),
            (
                Class::PrerequisiteStep,
                "Run `terragrunt init` before `terragrunt validate` when the working directory is not initialized.",
                Some(Check::Verified("live/terragrunt.hcl".into())),
            ),
            (
                Class::MissingOption,
                "Pass `-lock=false` to `terraform plan`.",
                Some(Check::Verified("infra/main.tf".into())),
            ),
            (
                Class::UnknownTarget,
                "Use `terraform workspace select production`; there is no workspace `stage`.",
                Some(Check::Verified("infra/main.tf".into())),
            ),
            (
                Class::PrerequisiteStep,
                "Run `helm dependency update` before `helm template` when chart dependencies are missing.",
                Some(Check::Verified("charts/app/Chart.yaml".into())),
            ),
            (
                Class::MissingOption,
                "Pass `-n staging` to `kubectl`.",
                Some(Check::Unverified),
            ),
            (
                Class::MissingOption,
                "Pass `--build-arg APP_ENV=...` to `docker build`.",
                Some(Check::Verified("Dockerfile".into())),
            ),
            (
                Class::MissingOption,
                "Pass `--no-cache` to `docker build`.",
                Some(Check::Verified("Dockerfile".into())),
            ),
            (
                Class::ToolchainWrapper,
                "Use `docker buildx build`, not `docker build`, for BuildKit features here.",
                Some(Check::Verified("Dockerfile".into())),
            ),
            (
                Class::MissingOption,
                "Pass `-f docker/Dockerfile` to `docker build`.",
                Some(Check::Verified("docker/Dockerfile".into())),
            ),
            (
                Class::ToolchainWrapper,
                "Use `uv run pytest`, not `pytest`; this project has uv.lock.",
                Some(Check::Verified("uv.lock".into())),
            ),
            (
                Class::PrerequisiteStep,
                "Run `uv sync` before `uv run` when the environment or uv.lock is out of date.",
                Some(Check::Verified("uv.lock".into())),
            ),
            (
                Class::UnknownTarget,
                "Use `pnpm --filter @app/web`; no workspace matched `web`.",
                Some(Check::Verified("pnpm-workspace.yaml".into())),
            ),
        ] {
            assert!(
                rendered.iter().any(|(c, chk, text, _)| {
                    *c == expected_class
                        && text == expected_text
                        && expected_check.as_ref().is_none_or(|want| chk == want)
                }),
                "missing expected rule {expected_text:?} ({expected_class:?}) in:\n{rendered:#?}"
            );
        }

        // kubectl `-n staging` aggregated across both k2 (exit 0 empty ns) and k3 (exit 1 NotFound)!
        let k_sessions = rendered
            .iter()
            .find(|(_, _, text, _)| text == "Pass `-n staging` to `kubectl`.")
            .unwrap()
            .3;
        assert_eq!(k_sessions, 2);

        // No secret or build-arg value ever leaked into any rendered rule.
        for (_, _, text, _) in &rendered {
            assert!(!text.contains("API_TOKEN"), "{text}");
            assert!(!text.contains("secret123"), "{text}");
            assert!(!text.contains("APP_ENV=staging"), "{text}");
            assert!(!text.contains("-n prod"), "{text}");
        }
    }

    #[test]
    fn rejects_eks_arn_contexts_and_scopes_kubectl_contexts_to_machine() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        let mk = |thread: &str, time_ms: u64, argv: &[&str], code: i32, body: &str| {
            let cmd = Cmd {
                checkout: String::new(),
                dir: String::new(),
                argv: argv.iter().map(|s| (*s).to_owned()).collect(),
                masked: false,
            };
            Event {
                thread: thread.to_owned(),
                session: thread.to_owned(),
                transcript: false,
                codex: false,
                time_ms,
                raw: argv.join(" "),
                env: Vec::new(),
                shape: events::Shape::Simple(cmd),
                status: Status::Code(code),
                texts: vec![events::Text {
                    run: Some(format!("run-{time_ms}")),
                    stream: "stderr",
                    body: body.to_owned(),
                }],
                tests: events::Tests::default(),
                failure_bytes: body.len() as u64,
                pointer: Pointer::Run {
                    id: format!("run-{time_ms}"),
                    stream: "stderr",
                },
            }
        };
        let arn = "arn:aws:eks:us-east-1:123456789012:cluster/prod";
        let unset = "The connection to the server localhost:8080 was refused - did you specify the right host or port?\n";
        let events = vec![
            // ARN via `--context`
            mk("a1", 1_000, &["kubectl", "get", "pods"], 1, unset),
            mk(
                "a1",
                2_000,
                &["kubectl", "--context", arn, "get", "pods"],
                0,
                "NAME\napi-0\n",
            ),
            // ARN via `kubectl config use-context`
            mk("a2", 3_000, &["kubectl", "get", "pods"], 1, unset),
            mk(
                "a2",
                4_000,
                &["kubectl", "config", "use-context", arn],
                0,
                "Switched to context\n",
            ),
            // Plain local context via `--context`
            mk("b1", 5_000, &["kubectl", "get", "pods"], 1, unset),
            mk(
                "b1",
                6_000,
                &["kubectl", "--context", "dev-cluster", "get", "pods"],
                0,
                "NAME\napi-0\n",
            ),
            // Plain local context via `kubectl config use-context`
            mk("b2", 7_000, &["kubectl", "get", "pods"], 1, unset),
            mk(
                "b2",
                8_000,
                &["kubectl", "config", "use-context", "dev-cluster"],
                0,
                "Switched to context\n",
            ),
        ];
        let analysis = analyze(root, &events);
        let env = Env {
            path: None,
            shell: None,
        };
        assert_eq!(analysis.candidates.len(), 2);
        for c in &analysis.candidates {
            assert_eq!(
                scope(c.class, &c.slots),
                Scope::Machine,
                "kubectl context rule must be machine-scoped: {:?}",
                c.slots
            );
            let chk = check(root, &env, c.class, &c.slots);
            let text = render(c.class, &c.slots, &chk).unwrap();
            assert!(!text.contains("123456789012"), "{text}");
            assert!(!text.contains("arn:"), "{text}");
            assert!(text.contains("dev-cluster"), "{text}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn check_rejects_symlinked_file_and_kubeconfig_outside_workspace() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        let outside = tempfile::TempDir::new().unwrap();
        let outside_kube = outside.path().join("config");
        std::fs::write(&outside_kube, "apiVersion: v1\n").unwrap();

        std::fs::write(root.join("local-kube.yaml"), "apiVersion: v1\n").unwrap();
        std::os::unix::fs::symlink(&outside_kube, root.join("link-kube.yaml")).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("symdir")).unwrap();

        let env = Env {
            path: None,
            shell: None,
        };
        let slots_for = |flag: &str, value: &str| {
            BTreeMap::from([
                ("stem".to_owned(), "kubectl".to_owned()),
                ("flag".to_owned(), flag.to_owned()),
                ("value".to_owned(), value.to_owned()),
                ("dir".to_owned(), String::new()),
            ])
        };

        assert_eq!(
            check(
                root,
                &env,
                Class::MissingOption,
                &slots_for("--kubeconfig", "local-kube.yaml")
            ),
            Check::Verified("local-kube.yaml".into())
        );
        for (flag, value) in [
            ("--kubeconfig", "link-kube.yaml"),
            ("--kubeconfig", "symdir/config"),
            ("-f", "link-kube.yaml"),
            ("--file", "symdir/config"),
            ("--kubeconfig", "../config"),
        ] {
            assert!(
                matches!(
                    check(root, &env, Class::MissingOption, &slots_for(flag, value)),
                    Check::Stale(_)
                ),
                "expected stale for {flag} {value}"
            );
        }
    }

    #[test]
    fn normalizes_volatile_noise_and_clusters_wave_10_to_25_toolchains_without_leaks() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();

        // Workspace manifests for check() verification.
        std::fs::create_dir_all(root.join("pkg")).unwrap();
        std::fs::write(root.join("MODULE.bazel"), "module(name = \"app\")\n").unwrap();
        std::fs::write(
            root.join("pkg/BUILD.bazel"),
            "cc_test(name = \"integration_tests\")\n",
        )
        .unwrap();
        std::fs::write(
            root.join("build.zig"),
            "const run_step = b.step(\"run-server\", \"Run server\");\n",
        )
        .unwrap();
        std::fs::write(root.join("Rakefile"), "task :integration_suite do\nend\n").unwrap();
        std::fs::write(root.join("Gemfile"), "source 'https://rubygems.org'\n").unwrap();
        std::fs::write(root.join("Gemfile.lock"), "GEM\n").unwrap();
        std::fs::write(root.join(".tflint.hcl"), "plugin \"aws\" {}\n").unwrap();
        std::fs::write(root.join("deny.toml"), "[advisories]\n").unwrap();
        std::fs::write(root.join("uv.lock"), "version = 1\n").unwrap();
        std::fs::write(
            root.join("Dockerfile"),
            "FROM rust:1.91 AS release-builder\nRUN echo ok\n",
        )
        .unwrap();
        std::fs::create_dir_all(root.join("e2e_spec")).unwrap();
        std::fs::create_dir_all(root.join("spec_tests")).unwrap();
        std::fs::create_dir_all(root.join("zig_tests")).unwrap();

        let mk = |thread: &str, time_ms: u64, dir: &str, argv: &[&str], code: i32, body: &str| {
            let cmd = Cmd {
                checkout: String::new(),
                dir: dir.to_owned(),
                argv: argv.iter().map(|s| (*s).to_owned()).collect(),
                masked: false,
            };
            Event {
                thread: thread.to_owned(),
                session: thread.to_owned(),
                transcript: false,
                codex: false,
                time_ms,
                raw: argv.join(" "),
                env: Vec::new(),
                shape: events::Shape::Simple(cmd),
                status: Status::Code(code),
                texts: vec![events::Text {
                    run: Some(format!("run-{thread}-{time_ms}")),
                    stream: "stderr",
                    body: body.to_owned(),
                }],
                tests: events::Tests::default(),
                failure_bytes: body.len() as u64,
                pointer: Pointer::Run {
                    id: format!("run-{thread}-{time_ms}"),
                    stream: "stderr",
                },
            }
        };

        let do_token = concat!(
            "dop_v1_",
            "a1b2c3d4e5f6789012345678901234567890abcdef0123456789abcdef012345"
        );
        let shopify_token = concat!("shpat_", "0123456789abcdef0123456789abcdef");

        let events = vec![
            // 1. Bazel target failure across 2 sessions with different clock stamps & execroot hashes -> clusters into ONE candidate!
            mk(
                "bz1",
                1_000,
                "",
                &["bazel", "test", "//pkg:old_unit"],
                1,
                "(09:12:01) ERROR: /var/tmp/_bazel_dev/0123456789abcdef0123456789abcdef/execroot/_main/pkg/BUILD.bazel:12:1: no such target '//pkg:old_unit': target 'old_unit' not declared in package 'pkg'\n",
            ),
            mk(
                "bz1",
                2_000,
                "",
                &["bazel", "test", "//pkg:integration_tests"],
                0,
                "PASSED\n",
            ),
            mk(
                "bz2",
                3_000,
                "",
                &["bazel", "test", "//pkg:old_unit"],
                1,
                "(14:55:42) ERROR: /var/tmp/_bazel_dev/fedcba9876543210fedcba9876543210/execroot/_main/pkg/BUILD.bazel:99:4: no such target '@//pkg:old_unit': target 'old_unit' not declared in package 'pkg'\n",
            ),
            mk(
                "bz2",
                4_000,
                "",
                &["bazel", "test", "//pkg:integration_tests"],
                0,
                "PASSED\n",
            ),
            // 2. BuildKit stage failure across 2 sessions with different #N step numbers and elapsed times -> clusters into ONE candidate!
            mk(
                "dk1",
                10_000,
                "",
                &["docker", "build", "--target", "legacy-builder", "."],
                1,
                "#7 0.42 ERROR: target stage \"legacy-builder\" could not be found\n",
            ),
            mk(
                "dk1",
                11_000,
                "",
                &["docker", "build", "--target", "release-builder", "."],
                0,
                "DONE\n",
            ),
            mk(
                "dk2",
                12_000,
                "",
                &["docker", "build", "--target", "legacy-builder", "."],
                1,
                "#19 [internal] ERROR: target stage \"legacy-builder\" could not be found\n",
            ),
            mk(
                "dk2",
                13_000,
                "",
                &["docker", "build", "--target", "release-builder", "."],
                0,
                "DONE\n",
            ),
            // 3. Zig build step + Zig test path with different temp/line decorations -> clusters cleanly!
            mk(
                "zg1",
                20_000,
                "",
                &["zig", "build", "old-step"],
                1,
                "error: no step named 'old-step'\n",
            ),
            mk(
                "zg1",
                21_000,
                "",
                &["zig", "build", "run-server"],
                0,
                "ok\n",
            ),
            mk(
                "zg2",
                22_000,
                "",
                &["zig", "test", "old_zig/tax.zig"],
                1,
                "error: unable to open '/var/folders/aa/bb/T/tmp111/old_zig/tax.zig:42:5': FileNotFound\n",
            ),
            mk(
                "zg2",
                23_000,
                "",
                &["zig", "test", "zig_tests/tax.zig"],
                0,
                "All 1 tests passed.\n",
            ),
            mk(
                "zg3",
                24_000,
                "",
                &["zig", "test", "old_zig/tax.zig"],
                1,
                "error: unable to open '/tmp/run999/old_zig/tax.zig:108:1': FileNotFound\n",
            ),
            mk(
                "zg3",
                25_000,
                "",
                &["zig", "test", "zig_tests/tax.zig"],
                0,
                "All 1 tests passed.\n",
            ),
            // 4. Rails/Rake/Bundler: Rake task, Bundler exec wrapper, bundle install, Minitest path.
            mk(
                "rb1",
                30_000,
                "",
                &["rake", "old_task"],
                1,
                "rake aborted!\nDon't know how to build task 'old_task'\n",
            ),
            mk("rb1", 31_000, "", &["rake", "integration_suite"], 0, "ok\n"),
            mk(
                "rb2",
                32_000,
                "",
                &["rails", "test"],
                1,
                "You have already activated rack 3.0.0, but your Gemfile requires rack 2.2.8. Prepending `bundle exec` to your command may solve this.\n",
            ),
            mk(
                "rb2",
                33_000,
                "",
                &["bundle", "exec", "rails", "test"],
                0,
                "1 runs, 1 assertions\n",
            ),
            mk(
                "rb3",
                34_000,
                "",
                &["rails", "test"],
                1,
                "Could not find gem 'pg-1.5.6' in locally installed gems.\nRun `bundle install` to install missing gems.\n",
            ),
            mk(
                "rb3",
                35_000,
                "",
                &["bundle", "install"],
                0,
                "Bundle complete!\n",
            ),
            mk(
                "rb4",
                36_000,
                "",
                &["rails", "test", "old_tests/user_test.rb"],
                1,
                "cannot load such file -- old_tests/user_test.rb\n",
            ),
            mk(
                "rb4",
                37_000,
                "",
                &["rails", "test", "spec_tests/user_test.rb"],
                0,
                "1 runs, 1 assertions\n",
            ),
            // 5. Mocha: unknown option (verifies fixed Sig::GitOption without `----` bug) + wrong test path.
            mk(
                "mc1",
                40_000,
                "",
                &["mocha", "--bad-reporter", "test/"],
                1,
                "error: unknown option '--bad-reporter'\n",
            ),
            mk(
                "mc1",
                41_000,
                "",
                &["mocha", "--reporter", "test/"],
                0,
                "1 passing\n",
            ),
            mk(
                "mc2",
                42_000,
                "",
                &["mocha", "old_spec/api.spec.js"],
                1,
                "Error: No test files found: \"old_spec/api.spec.js\"\n",
            ),
            mk(
                "mc2",
                43_000,
                "",
                &["mocha", "e2e_spec/api.spec.js"],
                0,
                "1 passing\n",
            ),
            // 6. TFLint (with Terraform box-drawing gutter), Helm (Cobra flag), Semgrep (Click required option + uv wrapper), Cargo-deny fetch.
            mk(
                "tf1",
                50_000,
                "",
                &["tflint"],
                1,
                "2026-05-01T10:00:01Z │ Plugin \"aws\" not found. Did you run \"tflint --init\"?\n",
            ),
            mk(
                "tf1",
                51_000,
                "",
                &["tflint", "--init"],
                0,
                "Installed aws\n",
            ),
            mk(
                "hm1",
                52_000,
                "",
                &["helm", "lint", "--bad-helm", "."],
                1,
                "Error: unknown flag: --bad-helm\n",
            ),
            mk(
                "hm1",
                53_000,
                "",
                &["helm", "lint", "--strict", "."],
                0,
                "1 chart(s) linted\n",
            ),
            mk(
                "sg1",
                54_000,
                "",
                &["semgrep", "scan", "src"],
                2,
                "Error: Missing option '--config'.\n",
            ),
            mk(
                "sg1",
                55_000,
                "",
                &["semgrep", "scan", "--config", "auto", "src"],
                0,
                "0 findings\n",
            ),
            mk(
                "bd1",
                56_000,
                "",
                &["bandit", "-r", "src"],
                1,
                "ModuleNotFoundError: No module named 'stevedore'\n",
            ),
            mk(
                "bd1",
                57_000,
                "",
                &["uv", "run", "bandit", "-r", "src"],
                0,
                "No issues identified.\n",
            ),
            mk(
                "cd1",
                58_000,
                "",
                &["cargo", "deny", "check"],
                1,
                "error: unable to find advisory database; run `cargo deny fetch`\n",
            ),
            mk(
                "cd1",
                59_000,
                "",
                &["cargo", "deny", "fetch"],
                0,
                "fetched advisories\n",
            ),
            // 7. Modern secret tokens must be dropped as credentials and NEVER emitted.
            mk(
                "sec1",
                60_000,
                "",
                &[
                    "docker",
                    "build",
                    "--target",
                    "legacy-builder",
                    "--label",
                    do_token,
                    ".",
                ],
                1,
                "ERROR: target stage \"legacy-builder\" could not be found\n",
            ),
            mk(
                "sec1",
                61_000,
                "",
                &[
                    "docker",
                    "build",
                    "--target",
                    "release-builder",
                    "--label",
                    do_token,
                    ".",
                ],
                0,
                "DONE\n",
            ),
            mk(
                "sec2",
                62_000,
                "",
                &[
                    "bazel",
                    "test",
                    "--test_env",
                    shopify_token,
                    "//pkg:old_unit",
                ],
                1,
                "ERROR: no such target '//pkg:old_unit'\n",
            ),
            mk(
                "sec2",
                63_000,
                "",
                &[
                    "bazel",
                    "test",
                    "--test_env",
                    shopify_token,
                    "//pkg:integration_tests",
                ],
                0,
                "PASSED\n",
            ),
        ];

        let analysis = analyze(root, &events);
        assert!(
            analysis.credentials >= 2,
            "expected modern secret tokens to be dropped as credentials, got {}",
            analysis.credentials
        );

        let env = Env {
            path: None,
            shell: None,
        };
        let rendered: Vec<_> = analysis
            .candidates
            .iter()
            .map(|c| {
                let chk = check(root, &env, c.class, &c.slots);
                let text = render(c.class, &c.slots, &chk).expect("renderable");
                (c.class, chk, text, c.failures, c.sessions.len())
            })
            .collect();

        for (expected_class, expected_text, expected_check, min_failures) in [
            (
                Class::UnknownTarget,
                "Use `bazel test //pkg:integration_tests`; there is no Bazel target `//pkg:old_unit`.",
                Some(Check::Verified("pkg/BUILD.bazel".into())),
                2,
            ),
            (
                Class::UnknownTarget,
                "Use `docker build --target release-builder`; there is no build stage `legacy-builder`.",
                Some(Check::Verified("Dockerfile".into())),
                2,
            ),
            (
                Class::UnknownTarget,
                "Run `zig build run-server`; there is no `old-step` build step.",
                Some(Check::Verified("build.zig".into())),
                1,
            ),
            (
                Class::WrongTestPath,
                "`zig test` tests are under `zig_tests/`, not `old_zig/`.",
                Some(Check::Verified("zig_tests/".into())),
                2,
            ),
            (
                Class::UnknownTarget,
                "Run `rake integration_suite`; there is no `old_task` task.",
                Some(Check::Verified("Rakefile".into())),
                1,
            ),
            (
                Class::ToolchainWrapper,
                "Use `bundle exec rails`, not `rails`; this project has Gemfile.lock.",
                Some(Check::Verified("Gemfile.lock".into())),
                1,
            ),
            (
                Class::PrerequisiteStep,
                "Run `bundle install` before `rails test` when Bundler gems are missing or out of date.",
                Some(Check::Verified("Gemfile".into())),
                1,
            ),
            (
                Class::WrongTestPath,
                "`rails test` tests are under `spec_tests/`, not `old_tests/`.",
                Some(Check::Verified("spec_tests/".into())),
                1,
            ),
            (
                Class::UnknownOption,
                "`mocha` here does not accept `--bad-reporter`; use `--reporter`.",
                None,
                1,
            ),
            (
                Class::WrongTestPath,
                "`mocha` tests are under `e2e_spec/`, not `old_spec/`.",
                Some(Check::Verified("e2e_spec/".into())),
                1,
            ),
            (
                Class::PrerequisiteStep,
                "Run `tflint --init` before `tflint` when TFLint plugins are not installed.",
                Some(Check::Verified(".tflint.hcl".into())),
                1,
            ),
            (
                Class::UnknownOption,
                "`helm lint` here does not accept `--bad-helm`; use `--strict`.",
                None,
                1,
            ),
            (
                Class::MissingOption,
                "Pass `--config` to `semgrep scan`.",
                None,
                1,
            ),
            (
                Class::ToolchainWrapper,
                "Use `uv run bandit`, not `bandit`; this project has uv.lock.",
                Some(Check::Verified("uv.lock".into())),
                1,
            ),
            (
                Class::PrerequisiteStep,
                "Run `cargo deny fetch` before `cargo deny check` when the advisory database is missing.",
                Some(Check::Verified("deny.toml".into())),
                1,
            ),
        ] {
            let found = rendered
                .iter()
                .find(|(c, _, text, _, _)| *c == expected_class && text == expected_text);
            let Some((_, chk, _, failures, sessions)) = found else {
                panic!(
                    "missing expected rule {expected_text:?} ({expected_class:?}) in:\n{rendered:#?}"
                );
            };
            assert!(
                *failures >= min_failures && *sessions >= min_failures as usize,
                "expected clustering (>= {min_failures}) for {expected_text:?}, got failures={failures} sessions={sessions}"
            );
            if let Some(want) = expected_check {
                assert_eq!(chk, &want, "check mismatch for {expected_text:?}");
            }
        }

        for (_, _, text, _, _) in &rendered {
            assert!(!text.contains(do_token), "{text}");
            assert!(!text.contains(shopify_token), "{text}");
        }
    }

    #[test]
    fn wave_27_to_29_error_normalization_and_recurring_failure_mining_cluster_and_redact() {
        // 1. Go data race normalization strips volatile goroutine IDs, addresses, and PC offsets.
        let race_a = normalize_error_text(
            "==================\nWARNING: DATA RACE\nWrite at 0x00c00012a010 by goroutine 7:\n  /repo/cache/store.go:42 +0x88\n",
        );
        let race_b = normalize_error_text(
            "==================\nWARNING: DATA RACE\nWrite at 0x00c00099ff20 by goroutine 42:\n  /repo/cache/store.go:42 +0x1a4\n",
        );
        assert_eq!(race_a, race_b);
        assert!(race_a.contains("0x<ADDR>"), "{race_a}");
        assert!(race_a.contains("goroutine <N>"), "{race_a}");
        assert!(race_a.contains("+0x<OFF>"), "{race_a}");

        // 2. End-to-end clustering across 2 sessions for all Wave 27-29 recurring formats,
        //    plus contradiction on clean pass and zero secret leakage.
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::write(root.join("go.mod"), "module example.com/app\n").unwrap();
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        std::fs::write(
            root.join("main.tf"),
            "resource \"null_resource\" \"x\" {}\n",
        )
        .unwrap();
        std::fs::write(root.join("package.json"), "{}\n").unwrap();
        std::fs::write(root.join("requirements.txt"), "requests==2.28.0\n").unwrap();
        std::fs::write(root.join("Gemfile.lock"), "GEM\n").unwrap();

        let mk = |thread: &str, time_ms: u64, argv: &[&str], code: i32, body: &str| {
            let cmd = Cmd {
                checkout: String::new(),
                dir: String::new(),
                argv: argv.iter().map(|s| (*s).to_owned()).collect(),
                masked: false,
            };
            Event {
                thread: thread.to_owned(),
                session: thread.to_owned(),
                transcript: false,
                codex: false,
                time_ms,
                raw: argv.join(" "),
                env: Vec::new(),
                shape: events::Shape::Simple(cmd),
                status: Status::Code(code),
                texts: vec![events::Text {
                    run: Some(format!("run-{thread}-{time_ms}")),
                    stream: "stderr",
                    body: body.to_owned(),
                }],
                tests: events::Tests::default(),
                failure_bytes: body.len() as u64,
                pointer: Pointer::Run {
                    id: format!("run-{thread}-{time_ms}"),
                    stream: "stderr",
                },
            }
        };

        let gh_token = concat!("ghp_", "0123456789abcdefghijklmnopqrstuvwxyz");
        let events = vec![
            // Go DATA RACE across 2 sessions with different addresses & goroutines -> 1 cluster!
            mk(
                "s1",
                1_000,
                &["go", "test", "-race", "./..."],
                1,
                "==================\nWARNING: DATA RACE\nWrite at 0x00c00012a010 by goroutine 7:\n  /repo/cache/store.go:42 +0x88\nPrevious read at 0x00c00012a010 by goroutine 6:\n  /repo/cache/store.go:28 +0x64\n==================\n--- FAIL: TestCacheStore (0.02s)\n",
            ),
            mk(
                "s2",
                2_000,
                &["go", "test", "-race", "./..."],
                1,
                "==================\nWARNING: DATA RACE\nWrite at 0x00c00088fe00 by goroutine 91:\n  /repo/cache/store.go:42 +0x90\nPrevious read at 0x00c00088fe00 by goroutine 14:\n  /repo/cache/store.go:28 +0x70\n==================\n--- FAIL: TestCacheStore (0.05s)\n",
            ),
            // cargo nextest TIMEOUT / SIGSEGV / LEAK-FAIL across 2 sessions with different timings -> 3 clusters!
            mk(
                "s1",
                3_000,
                &["cargo", "nextest", "run"],
                100,
                "     SIGSEGV [   0.009s] (2/2) demo tests::escalates_to_segv\n     TIMEOUT [  60.001s] demo tests::hung_rpc\n   LEAK-FAIL [   0.104s] demo tests::leaked_child\n",
            ),
            mk(
                "s2",
                4_000,
                &["cargo", "nextest", "run"],
                100,
                "     SIGSEGV [   0.015s] (1/2) demo tests::escalates_to_segv\n     TIMEOUT [  60.214s] demo tests::hung_rpc\n   LEAK-FAIL [   0.250s] demo tests::leaked_child\n",
            ),
            // pretty_assertions diff with ANSI + secret inside assertion diff body -> clusters cleanly, zero secret leak!
            mk(
                "s1",
                5_000,
                &["cargo", "test", "config::tests::loads_defaults"],
                101,
                &format!(
                    "thread 'config::tests::loads_defaults' panicked at src/config.rs:42:5:\nassertion failed: `(left == right)`\n\n\x1b[1mDiff < left / right > :\x1b[0m\n< token: \"{gh_token}\"\n> token: \"expected\"\n"
                ),
            ),
            mk(
                "s2",
                6_000,
                &["cargo", "test", "config::tests::loads_defaults"],
                101,
                "thread 'config::tests::loads_defaults' panicked at src/config.rs:88:5:\nassertion failed: `(left == right)`\n\nDiff < left / right > :\n< port: 8080\n> port: 9090\n",
            ),
            // Trivy CVE & AVD rule findings
            mk(
                "s1",
                7_000,
                &["trivy", "fs", "."],
                1,
                "2026-05-01T10:00:01Z INFO Scanning\n│ openssl │ CVE-2024-3094 │ CRITICAL │\nAVD-AWS-0086 (HIGH): Public access block missing\n",
            ),
            mk(
                "s2",
                8_000,
                &["trivy", "fs", "."],
                1,
                "2026-05-02T11:00:01Z INFO Scanning\n│ openssl │ CVE-2024-3094 │ CRITICAL │\nAVD-AWS-0086 (HIGH): Public access block missing\n",
            ),
            // Checkov CKV_* findings
            mk(
                "s1",
                9_000,
                &["checkov", "-d", "."],
                1,
                "Check: CKV_AWS_18: \"Ensure the S3 bucket has access logging enabled\"\n\tFAILED for resource: aws_s3_bucket.logs\n",
            ),
            mk(
                "s2",
                10_000,
                &["checkov", "-d", "."],
                1,
                "Check: CKV_AWS_18: \"Ensure the S3 bucket has access logging enabled\"\n\tFAILED for resource: aws_s3_bucket.logs\n",
            ),
            // Oxlint rules (plugin(rule) normalized to plugin/rule for safe_token)
            mk(
                "s1",
                11_000,
                &["oxlint", "src/"],
                1,
                "  × eslint(no-unused-vars): Variable 'x' is declared but never used.\n  ! @next/next(no-img-element): Do not use <img>.\n",
            ),
            mk(
                "s2",
                12_000,
                &["oxlint", "src/"],
                1,
                "  × eslint(no-unused-vars): Variable 'y' is declared but never used.\n  ! @next/next(no-img-element): Do not use <img>.\n",
            ),
            // Terraform validate error with box-drawing gutters and different line numbers
            mk(
                "s1",
                13_000,
                &["terraform", "validate"],
                1,
                "╷\n│ Error: Reference to undeclared input variable\n│ \n│   on main.tf line 14, in resource \"aws_s3_bucket\" \"logs\":\n╵\n",
            ),
            mk(
                "s2",
                14_000,
                &["terraform", "validate"],
                1,
                "╷\n│ Error: Reference to undeclared input variable\n│ \n│   on main.tf line 29, in resource \"aws_s3_bucket\" \"logs\":\n╵\n",
            ),
            // pip-audit & bundle-audit vulnerability findings
            mk(
                "s1",
                15_000,
                &["pip-audit", "-r", "requirements.txt"],
                1,
                "Name      Version ID             Fix Versions\nrequests  2.28.0  PYSEC-2023-74  2.31.0\n",
            ),
            mk(
                "s2",
                16_000,
                &["pip-audit", "-r", "requirements.txt"],
                1,
                "Name      Version ID             Fix Versions\nrequests  2.28.0  PYSEC-2023-74  2.31.0\n",
            ),
            mk(
                "s1",
                17_000,
                &["bundle", "audit", "check"],
                1,
                "Name: actionpack\nVersion: 6.1.7\nAdvisory: CVE-2023-22795\nCriticality: High\n",
            ),
            mk(
                "s2",
                18_000,
                &["bundle", "audit", "check"],
                1,
                "Name: actionpack\nVersion: 6.1.7\nAdvisory: CVE-2023-22795\nCriticality: High\n",
            ),
            // Secret in command line MUST drop the event as a credential!
            mk(
                "sec1",
                19_000,
                &["trivy", "fs", "--token", gh_token, "."],
                1,
                "│ curl │ CVE-2024-9999 │ HIGH │\n",
            ),
            // Later clean pass of `checkov -d .` contradicts the Checkov candidate!
            mk(
                "s3",
                20_000,
                &["checkov", "-d", "."],
                0,
                "Passed checks: 5, Failed checks: 0\n",
            ),
        ];

        let analysis = analyze(root, &events);
        assert!(
            analysis.credentials >= 1,
            "secret-bearing trivy command must be dropped as credential"
        );
        let env = Env {
            path: None,
            shell: None,
        };
        let mut active = Vec::new();
        let mut contradicted = Vec::new();
        for c in &analysis.candidates {
            let chk = check(root, &env, c.class, &c.slots);
            let text = render(c.class, &c.slots, &chk).expect("renderable recurring rule");
            assert!(
                !text.contains(gh_token) && !justless_core::redact::finds_secret(&text),
                "leaked secret in rule text: {text}"
            );
            assert!(!text.contains("CVE-2024-9999"), "dropped secret run leaked");
            if c.contradicted {
                contradicted.push(text);
            } else {
                active.push((c.class, chk, text, c.sessions.len()));
            }
        }

        // Checkov finding was contradicted by the later clean pass!
        assert!(
            contradicted.iter().any(|t| t.contains("CKV_AWS_18")),
            "expected CKV_AWS_18 to be contradicted, got contradicted={contradicted:#?} active={active:#?}"
        );

        for (expected_text, expected_check) in [
            (
                "Recurring `go test` data race in `TestCacheStore`; guard shared state and verify with `go test -race`.",
                Check::Verified("go.mod".into()),
            ),
            (
                "Recurring `cargo nextest` `SIGSEGV` in `tests::escalates_to_segv`; inspect unsafe/FFI code under a sanitizer.",
                Check::Verified("Cargo.toml".into()),
            ),
            (
                "Recurring `cargo nextest` `TIMEOUT` in `tests::hung_rpc`; check blocking I/O or slow-timeout config.",
                Check::Verified("Cargo.toml".into()),
            ),
            (
                "Recurring `cargo nextest` `LEAK-FAIL` in `tests::leaked_child`; close child processes and handles on exit.",
                Check::Verified("Cargo.toml".into()),
            ),
            (
                "Recurring `pretty_assertions` diff in `cargo test` test `config::tests::loads_defaults`; check `< left / right >` delta.",
                Check::Verified("Cargo.toml".into()),
            ),
            (
                "Recurring `trivy fs` finding `CVE-2024-3094`; remediate or document a `.trivyignore` entry.",
                Check::Verified("Cargo.toml".into()),
            ),
            (
                "Recurring `trivy fs` finding `AVD-AWS-0086`; remediate or document a `.trivyignore` entry.",
                Check::Verified("Cargo.toml".into()),
            ),
            (
                "Recurring `oxlint` rule `eslint/no-unused-vars`; fix lint violations before rerunning checks.",
                Check::Verified("package.json".into()),
            ),
            (
                "Recurring `oxlint` rule `next/next/no-img-element`; fix lint violations before rerunning checks.",
                Check::Verified("package.json".into()),
            ),
            (
                "Recurring `terraform validate` error `undeclared-input-variable`; check variable declarations and provider schemas.",
                Check::Verified("main.tf".into()),
            ),
            (
                "Recurring `pip-audit` advisory `PYSEC-2023-74`; upgrade or pin a patched dependency version.",
                Check::Verified("requirements.txt".into()),
            ),
            (
                "Recurring `bundle-audit` advisory `CVE-2023-22795`; upgrade or pin a patched dependency version.",
                Check::Verified("Gemfile.lock".into()),
            ),
        ] {
            let found = active
                .iter()
                .find(|(cls, _, text, _)| *cls == Class::RecurringFailure && text == expected_text);
            let Some((_, chk, _, sessions)) = found else {
                panic!("missing expected recurring rule {expected_text:?} in:\n{active:#?}");
            };
            assert_eq!(
                *sessions, 2,
                "expected 2 clustered sessions for {expected_text:?}"
            );
            assert_eq!(chk, &expected_check, "check mismatch for {expected_text:?}");
        }
    }

    #[test]
    fn wave_34_recurring_failure_mining_covers_audit_deny_proptest_and_kubectl_events_safely() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        std::fs::write(root.join("Cargo.lock"), "version = 3\n").unwrap();
        std::fs::write(root.join("deny.toml"), "[advisories]\n").unwrap();
        std::fs::write(root.join("Chart.yaml"), "apiVersion: v2\nname: demo\n").unwrap();

        let mk = |thread: &str, time_ms: u64, argv: &[&str], code: i32, body: &str| {
            let cmd = Cmd {
                checkout: String::new(),
                dir: String::new(),
                argv: argv.iter().map(|s| (*s).to_owned()).collect(),
                masked: false,
            };
            Event {
                thread: thread.to_owned(),
                session: thread.to_owned(),
                transcript: false,
                codex: false,
                time_ms,
                raw: argv.join(" "),
                env: Vec::new(),
                shape: events::Shape::Simple(cmd),
                status: Status::Code(code),
                texts: vec![events::Text {
                    run: Some(format!("run-{thread}-{time_ms}")),
                    stream: "stdout",
                    body: body.to_owned(),
                }],
                tests: events::Tests::default(),
                failure_bytes: body.len() as u64,
                pointer: Pointer::Run {
                    id: format!("run-{thread}-{time_ms}"),
                    stream: "stdout",
                },
            }
        };

        let gh_token = ["ghp", "_7kQ9mN2pR5tV8wX1yZ4bC6dF0hJ3lM9nP2qS"].concat();
        let events = vec![
            // 1. cargo audit RUSTSEC-YYYY-NNNN (including +nightly and behind mise exec --)
            mk(
                "s1",
                1_000,
                &["mise", "exec", "--", "cargo", "audit"],
                1,
                "Crate:     openssl\nVersion:   0.10.45\nID:        RUSTSEC-2024-0357\nerror: 1 vulnerability found!\n",
            ),
            mk(
                "s2",
                2_000,
                &["cargo", "+nightly", "audit"],
                1,
                "[high] openssl 0.10.45 (RUSTSEC-2024-0357)\nerror: 1 vulnerability found!\n",
            ),
            // 2. cargo deny check + standalone cargo-deny check across all 4 check categories,
            //    ignoring non-allowlisted / secret-shaped bracket codes.
            mk(
                "s1",
                3_000,
                &["cargo", "deny", "check"],
                1,
                &format!(
                    "error[unlicensed]: failed to satisfy license requirements\n\
                     error[RUSTSEC-2023-0071]: Marvin Attack\n\
                     error[source-not-allowed]: git source disallowed\n\
                     error[banned]: crate is banned\n\
                     error[{gh_token}]: bogus secret code\n\
                     advisories FAILED, bans FAILED, licenses FAILED, sources FAILED\n"
                ),
            ),
            mk(
                "s2",
                4_000,
                &["cargo-deny", "-L", "warn", "check"],
                1,
                "error unlicensed ×2\n\
                 error RUSTSEC-2023-0071 ×1\n\
                 error source-not-allowed ×1\n\
                 error banned ×1\n\
                 advisories FAILED, bans FAILED, licenses FAILED, sources FAILED\n",
            ),
            // 3. cargo test proptest shrunk failure with secret inside minimal failing input
            //    (must attribute the right test after an unrelated test and NEVER leak input!).
            mk(
                "s1",
                5_000,
                &["cargo", "test"],
                101,
                &format!(
                    "---- other::unrelated_test stdout ----\n\
                     thread 'other::unrelated_test' panicked at src/other.rs:10:5:\n\
                     assertion failed\n\n\
                     ---- pricing::tests::discount_bounds stdout ----\n\
                     thread 'pricing::tests::discount_bounds' panicked at src/pricing.rs:88:5:\n\
                     Test failed: discount exceeded subtotal.\n\
                     minimal failing input: key = \"{gh_token}\", cents = 100\n"
                ),
            ),
            mk(
                "s2",
                6_000,
                &["cargo", "test"],
                101,
                "---- pricing::tests::discount_bounds stdout ----\n\
                 thread 'pricing::tests::discount_bounds' panicked at src/pricing.rs:94:5:\n\
                 Test failed: discount exceeded subtotal.\n\
                 minimal failing input: key = \"other\", cents = 250\n",
            ),
            // 4. kubectl events (exit 0!) closed canonical Warning reasons, ignoring Normal rows,
            //    unknown custom reasons, pod names, namespaces, and message secrets.
            mk(
                "s1",
                7_000,
                &["kubectl", "-n", "prod", "events"],
                0,
                &format!(
                    "NAMESPACE   LAST SEEN        TYPE      REASON             OBJECT                    MESSAGE\n\
                     prod        12m              Normal    Scheduled          Pod/api-secret-pod-0      Warning OOMKilled mentioned in normal msg\n\
                     prod        6m               Warning   FailedScheduling   Pod/ml-secret-pod-0       0/5 nodes available token={gh_token}\n\
                     prod        4m (x3 over 8m)  Warning   CrashLoopBackOff   Pod/pay-secret-pod-1      back-off restarting container\n\
                     prod        2m               Warning   CustomSecretReason Pod/secret-pod-2          custom non-allowlisted reason\n"
                ),
            ),
            mk(
                "s2",
                8_000,
                &["kubectl", "events", "-A"],
                0,
                "prod 1m Warning FailedScheduling Pod/other-pod-9 Insufficient cpu\n\
                 prod 30s Warning CrashLoopBackOff Pod/other-pod-8 Back-off\n",
            ),
            // 5. kubectl events clean exit 0 contradicts an earlier recurring warning (Unhealthy).
            mk(
                "s1",
                9_000,
                &["oc", "events"],
                0,
                "prod 20s Warning Unhealthy Pod/ingress-0 Readiness probe failed\n",
            ),
            mk(
                "s2",
                10_000,
                &["oc", "events"],
                0,
                "prod 15s Warning Unhealthy Pod/ingress-0 Readiness probe failed\n",
            ),
            mk(
                "s3",
                11_000,
                &["oc", "events"],
                0,
                "prod 5s Normal Started Pod/ingress-0 Started container ingress\n",
            ),
            // 6. Unsafe dev-env wrapper MUST NOT unwrap or mine!
            mk(
                "s1",
                12_000,
                &["mise", "exec", "python@3.12", "--", "cargo", "audit"],
                1,
                "ID:        RUSTSEC-2026-9999\n",
            ),
            mk(
                "s2",
                13_000,
                &["mise", "exec", "python@3.12", "--", "cargo", "audit"],
                1,
                "ID:        RUSTSEC-2026-9999\n",
            ),
        ];

        let analysis = analyze(root, &events);
        let env = Env {
            path: None,
            shell: None,
        };
        let mut active = Vec::new();
        let mut contradicted = Vec::new();
        for c in &analysis.candidates {
            let chk = check(root, &env, c.class, &c.slots);
            let text = render(c.class, &c.slots, &chk).expect("renderable Wave 34 rule");
            for forbidden in [
                gh_token.as_str(),
                "ml-secret-pod",
                "pay-secret-pod",
                "CustomSecretReason",
                "RUSTSEC-2026-9999",
                "OOMKilled",
                "other::unrelated_test",
                "cents = 100",
            ] {
                assert!(
                    !text.contains(forbidden),
                    "leaked `{forbidden}` in mined rule: {text}"
                );
            }
            if c.contradicted {
                contradicted.push(text);
            } else {
                active.push((c.class, chk, text, c.sessions.len()));
            }
        }

        assert!(
            contradicted
                .iter()
                .any(|t| t.contains("`oc events` `Warning` `Unhealthy`")),
            "expected oc events Unhealthy to be contradicted, got contradicted={contradicted:#?} active={active:#?}"
        );

        for (expected_text, expected_check) in [
            (
                "Recurring `cargo audit` advisory `RUSTSEC-2024-0357`; upgrade or pin a patched dependency version.",
                Check::Verified("Cargo.lock".into()),
            ),
            (
                "Recurring `cargo deny check` finding `unlicensed`; update dependencies or `deny.toml` policy.",
                Check::Verified("deny.toml".into()),
            ),
            (
                "Recurring `cargo deny check` finding `RUSTSEC-2023-0071`; update dependencies or `deny.toml` policy.",
                Check::Verified("deny.toml".into()),
            ),
            (
                "Recurring `cargo deny check` finding `source-not-allowed`; update dependencies or `deny.toml` policy.",
                Check::Verified("deny.toml".into()),
            ),
            (
                "Recurring `cargo deny check` finding `banned`; update dependencies or `deny.toml` policy.",
                Check::Verified("deny.toml".into()),
            ),
            (
                "Recurring `proptest` failure in `cargo test` (`pricing::tests::discount_bounds`); inspect `minimal failing input`.",
                Check::Verified("Cargo.toml".into()),
            ),
            (
                "Recurring `kubectl events` `Warning` `FailedScheduling`; check resource requests, taints, and selectors.",
                Check::Verified("Chart.yaml".into()),
            ),
            (
                "Recurring `kubectl events` `Warning` `CrashLoopBackOff`; inspect previous container logs and startup config.",
                Check::Verified("Chart.yaml".into()),
            ),
        ] {
            let found = active
                .iter()
                .find(|(cls, _, text, _)| *cls == Class::RecurringFailure && text == expected_text);
            let Some((_, chk, _, sessions)) = found else {
                panic!("missing expected Wave 34 rule {expected_text:?} in:\n{active:#?}");
            };
            assert_eq!(*sessions, 2, "expected 2 sessions for {expected_text:?}");
            assert_eq!(chk, &expected_check, "check mismatch for {expected_text:?}");
        }
    }

    #[test]
    fn typo_rejects_huge_tokens_instantly_and_banded_distance_matches_osa() {
        // 1. 30,000-byte tokens must return `false` immediately without O(N*M) allocation.
        let huge_a = "a".repeat(30_000);
        let huge_b = format!("{}b", "a".repeat(29_999));
        let start = std::time::Instant::now();
        assert!(!typo(&huge_a, &huge_b));
        assert!(!typo(&huge_a, "test"));
        assert!(
            start.elapsed() < std::time::Duration::from_millis(50),
            "huge typo() check took too long: {:?}",
            start.elapsed()
        );

        // 2. Banded `distance_bounded(..., 2)` matches full OSA Damerau-Levenshtein
        //    on transpositions, edits, Unicode, and >2 distances.
        fn naive_osa(a: &str, b: &str) -> usize {
            let a: Vec<char> = a.chars().collect();
            let b: Vec<char> = b.chars().collect();
            let mut rows = vec![vec![0usize; b.len() + 1]; a.len() + 1];
            for (i, row) in rows.iter_mut().enumerate() {
                row[0] = i;
            }
            for (j, cell) in rows[0].iter_mut().enumerate() {
                *cell = j;
            }
            for i in 1..=a.len() {
                for j in 1..=b.len() {
                    let cost = usize::from(a[i - 1] != b[j - 1]);
                    let mut best = (rows[i - 1][j] + 1)
                        .min(rows[i][j - 1] + 1)
                        .min(rows[i - 1][j - 1] + cost);
                    if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                        best = best.min(rows[i - 2][j - 2] + 1);
                    }
                    rows[i][j] = best;
                }
            }
            rows[a.len()][b.len()]
        }

        let cases = [
            ("amend", "amend"),
            ("ammend", "amend"),
            ("tset", "test"),
            ("buidl", "build"),
            ("chekc", "check"),
            ("xba", "yab"),
            ("abcedf", "abcdef"),
            ("ba", "ab"),
            ("ca", "abc"),
            ("test", "test:unit"),
            ("café", "caef"),
            ("rustc", "cargo"),
            ("abcdefg", "badcfeg"),
            ("abcdefg", "badcfeh"),
            ("alpha", "alpha12"),
            ("alpha", "alpha123"),
        ];
        for (a, b) in cases {
            let exact = naive_osa(a, b);
            assert_eq!(distance(a, b), exact, "distance({a:?}, {b:?})");
            let bounded = distance_bounded(a, b, 2);
            if exact <= 2 {
                assert_eq!(bounded, exact, "bounded({a:?}, {b:?})");
            } else {
                assert!(bounded > 2, "bounded({a:?}, {b:?}) = {bounded} vs {exact}");
            }
        }
    }
}
